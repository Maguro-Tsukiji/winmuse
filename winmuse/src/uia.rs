//! UI Automation (UIA) access: a second control path next to the
//! coordinate/SendInput tools. Elements are addressed by refs issued
//! from `list_elements`; actions run against the element itself, so
//! the target window does NOT need to be in the foreground and the
//! user's cursor and focus are left alone.
//!
//! All COM work happens on one dedicated STA thread that owns the
//! `IUIAutomation` instance and the element cache. The server side
//! talks to it over an mpsc channel; refs look like `uia:{hwnd}:{seq}`
//! so the owning window (and its process, for the guided profile
//! check) can be recovered from the ref string alone.
//!
//! Password elements never yield their value, here or anywhere else.

use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

#[cfg(windows)]
use windows::core::Interface;
#[cfg(windows)]
use windows::Win32::Foundation::{HWND, RECT};
#[cfg(windows)]
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
#[cfg(windows)]
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationExpandCollapsePattern,
    IUIAutomationInvokePattern, IUIAutomationSelectionItemPattern, IUIAutomationTextPattern,
    IUIAutomationTogglePattern, IUIAutomationTreeWalker, IUIAutomationValuePattern,
    UIA_ExpandCollapsePatternId, UIA_InvokePatternId, UIA_SelectionItemPatternId,
    UIA_TextPatternId, UIA_TogglePatternId, UIA_ValuePatternId, UIA_CONTROLTYPE_ID,
};

/// How long an issued ref stays valid.
const REF_TTL: Duration = Duration::from_secs(120);
/// Reply wait bounds: a wedged UIA target must not hang the server.
const LIST_TIMEOUT: Duration = Duration::from_secs(20);
const CALL_TIMEOUT: Duration = Duration::from_secs(10);

enum Req {
    List {
        hwnd: isize,
        max_depth: usize,
        max_items: usize,
        prune: bool,
        reply: Sender<Result<String, String>>,
    },
    GetText {
        r: String,
        reply: Sender<Result<String, String>>,
    },
    Invoke {
        r: String,
        pattern: String,
        reply: Sender<Result<String, String>>,
    },
    SetValue {
        r: String,
        value: String,
        reply: Sender<Result<String, String>>,
    },
    ClearCache,
}

static WORKER: OnceLock<Sender<Req>> = OnceLock::new();

fn worker() -> Sender<Req> {
    WORKER
        .get_or_init(|| {
            let (tx, rx) = channel::<Req>();
            std::thread::Builder::new()
                .name("winmuse-uia".to_string())
                .spawn(move || run_worker(rx))
                .expect("spawn UIA worker thread");
            tx
        })
        .clone()
}

fn roundtrip<T>(make: impl FnOnce(Sender<Result<T, String>>) -> Req, timeout: Duration) -> Result<T, String>
where
    T: Send + 'static,
{
    let (tx, rx) = channel::<Result<T, String>>();
    worker()
        .send(make(tx))
        .map_err(|_| "UIA worker is not running".to_string())?;
    match rx.recv_timeout(timeout) {
        Ok(r) => r,
        Err(_) => Err("UIA call timed out (the target app may be busy or hung)".to_string()),
    }
}

/// The window a ref belongs to, recovered from the ref string.
pub fn hwnd_of_ref(r: &str) -> Option<isize> {
    let mut parts = r.split(':');
    if parts.next()? != "uia" {
        return None;
    }
    parts.next()?.parse::<isize>().ok()
}

pub fn list_elements(hwnd: isize, max_depth: usize, max_items: usize, prune: bool) -> Result<String, String> {
    roundtrip(
        |reply| Req::List { hwnd, max_depth, max_items, prune, reply },
        LIST_TIMEOUT,
    )
}

pub fn get_element_text(r: &str) -> Result<String, String> {
    let r = r.to_string();
    roundtrip(|reply| Req::GetText { r, reply }, CALL_TIMEOUT)
}

pub fn invoke_element(r: &str, pattern: &str) -> Result<String, String> {
    let (r, pattern) = (r.to_string(), pattern.to_string());
    roundtrip(|reply| Req::Invoke { r, pattern, reply }, CALL_TIMEOUT)
}

pub fn set_element_value(r: &str, value: &str) -> Result<String, String> {
    let (r, value) = (r.to_string(), value.to_string());
    roundtrip(|reply| Req::SetValue { r, value, reply }, CALL_TIMEOUT)
}

pub fn clear_cache() {
    let _ = worker().send(Req::ClearCache);
}

// ---------------------------------------------------------------------------
// Worker thread (Windows only; the whole module is inert elsewhere)
// ---------------------------------------------------------------------------

#[cfg(not(windows))]
fn run_worker(_rx: Receiver<Req>) {}

#[cfg(windows)]
struct CacheEntry {
    el: IUIAutomationElement,
    issued: Instant,
}

#[cfg(windows)]
struct Worker {
    automation: IUIAutomation,
    walker: IUIAutomationTreeWalker,
    cache: HashMap<String, CacheEntry>,
    seq: u64,
}

#[cfg(windows)]
fn run_worker(rx: Receiver<Req>) {
    let init = unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
            .and_then(|automation: IUIAutomation| {
                let walker = automation.ControlViewWalker()?;
                Ok((automation, walker))
            })
    };
    let mut w = match init {
        Ok((automation, walker)) => Worker { automation, walker, cache: HashMap::new(), seq: 0 },
        Err(e) => {
            // Answer every request with the init error, forever.
            let msg = format!("UI Automation is unavailable on this PC: {e}");
            for req in rx {
                match req {
                    Req::List { reply, .. } => {
                        let _ = reply.send(Err(msg.clone()));
                    }
                    Req::GetText { reply, .. }
                    | Req::Invoke { reply, .. }
                    | Req::SetValue { reply, .. } => {
                        let _ = reply.send(Err(msg.clone()));
                    }
                    Req::ClearCache => {}
                }
            }
            return;
        }
    };
    for req in rx {
        match req {
            Req::List { hwnd, max_depth, max_items, prune, reply } => {
                let _ = reply.send(w.list(hwnd, max_depth, max_items, prune));
            }
            Req::GetText { r, reply } => {
                let _ = reply.send(w.get_text(&r));
            }
            Req::Invoke { r, pattern, reply } => {
                let _ = reply.send(w.invoke(&r, &pattern));
            }
            Req::SetValue { r, value, reply } => {
                let _ = reply.send(w.set_value(&r, &value));
            }
            Req::ClearCache => w.cache.clear(),
        }
    }
}

#[cfg(windows)]
impl Worker {
    fn prune_expired(&mut self) {
        let now = Instant::now();
        self.cache.retain(|_, e| now.duration_since(e.issued) < REF_TTL);
    }

    fn lookup(&mut self, r: &str) -> Result<IUIAutomationElement, String> {
        self.prune_expired();
        match self.cache.get(r) {
            Some(e) => Ok(e.el.clone()),
            None => Err(format!(
                "STALE: ref '{r}' is unknown or expired; call list_elements again"
            )),
        }
    }

    fn list(&mut self, hwnd: isize, max_depth: usize, max_items: usize, prune: bool) -> Result<String, String> {
        self.prune_expired();
        let root = unsafe {
            self.automation
                .ElementFromHandle(HWND(hwnd as *mut _))
                .map_err(|e| format!("UIA could not read window {hwnd}: {e}"))?
        };
        let mut budget = max_items.max(1);
        let node = self.walk(hwnd, &root, 0, max_depth.max(1), &mut budget, prune);
        let out = json!({
            "hwnd": hwnd,
            "count_returned_capped": budget == 0,
            "tree": node,
        });
        Ok(serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string()))
    }

    /// Recursive control-view walk. Every visited element is cached
    /// under a fresh ref so later calls can act on it.
    fn walk(
        &mut self,
        hwnd: isize,
        el: &IUIAutomationElement,
        depth: usize,
        max_depth: usize,
        budget: &mut usize,
        prune: bool,
    ) -> Value {
        *budget = budget.saturating_sub(1);
        self.seq += 1;
        let r = format!("uia:{hwnd}:{}", self.seq);
        self.cache.insert(r.clone(), CacheEntry { el: el.clone(), issued: Instant::now() });

        let (name, automation_id, control_type, rect, enabled, offscreen) = unsafe {
            (
                el.CurrentName().map(|b| b.to_string()).unwrap_or_default(),
                el.CurrentAutomationId().map(|b| b.to_string()).unwrap_or_default(),
                el.CurrentControlType().unwrap_or(UIA_CONTROLTYPE_ID(0)),
                el.CurrentBoundingRectangle().unwrap_or(RECT::default()),
                el.CurrentIsEnabled().map(|b| b.as_bool()).unwrap_or(false),
                el.CurrentIsOffscreen().map(|b| b.as_bool()).unwrap_or(false),
            )
        };
        let patterns = pattern_names(el);

        let mut children = Vec::new();
        let mut truncated = false;
        if depth < max_depth {
            let mut child = unsafe { self.walker.GetFirstChildElement(el) };
            while let Ok(c) = child {
                if *budget == 0 {
                    truncated = true;
                    break;
                }
                let node = self.walk(hwnd, &c, depth + 1, max_depth, budget, prune);
                let empty_leaf = node["children"].as_array().map(|a| a.is_empty()).unwrap_or(true)
                    && node["name"].as_str().unwrap_or("").is_empty()
                    && node["automation_id"].as_str().unwrap_or("").is_empty()
                    && node["patterns"].as_array().map(|a| a.is_empty()).unwrap_or(true);
                if !(prune && empty_leaf) {
                    children.push(node);
                }
                child = unsafe { self.walker.GetNextSiblingElement(&c) };
            }
        } else if unsafe { self.walker.GetFirstChildElement(el) }.is_ok() {
            truncated = true;
        }

        json!({
            "ref": r,
            "name": name,
            "automation_id": automation_id,
            "control_type": control_type_name(control_type),
            "rect": [rect.left, rect.top, rect.right, rect.bottom],
            "enabled": enabled,
            "offscreen": offscreen,
            "patterns": patterns,
            "children": children,
            "truncated": truncated,
        })
    }

    fn get_text(&mut self, r: &str) -> Result<String, String> {
        let el = self.lookup(r)?;
        unsafe {
            if el.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(false) {
                return Ok("This element is a password field; its value is never returned.".to_string());
            }
            if let Some(vp) = pattern::<IUIAutomationValuePattern>(&el, UIA_ValuePatternId) {
                let v = vp.CurrentValue().map(|b| b.to_string()).unwrap_or_default();
                return Ok(truncate_text(&v));
            }
            if let Some(tp) = pattern::<IUIAutomationTextPattern>(&el, UIA_TextPatternId) {
                if let Ok(range) = tp.DocumentRange() {
                    let v = range.GetText(8192).map(|b| b.to_string()).unwrap_or_default();
                    return Ok(truncate_text(&v));
                }
            }
        }
        Err("element exposes neither a Value nor a Text pattern; read its Name via list_elements instead".to_string())
    }

    fn invoke(&mut self, r: &str, pattern: &str) -> Result<String, String> {
        let el = self.lookup(r)?;
        let (name, ct) = unsafe {
            (
                el.CurrentName().map(|b| b.to_string()).unwrap_or_default(),
                el.CurrentControlType().map(control_type_name).unwrap_or_default(),
            )
        };
        let desc = if name.is_empty() { ct.clone() } else { format!("{ct} '{name}'") };
        unsafe {
            match pattern {
                "invoke" => {
                    let p = pattern_as::<IUIAutomationInvokePattern>(&el, UIA_InvokePatternId, "Invoke")?;
                    p.Invoke().map_err(|e| format!("Invoke failed on {desc}: {e}"))?;
                }
                "toggle" => {
                    let p = pattern_as::<IUIAutomationTogglePattern>(&el, UIA_TogglePatternId, "Toggle")?;
                    p.Toggle().map_err(|e| format!("Toggle failed on {desc}: {e}"))?;
                }
                "select" => {
                    let p = pattern_as::<IUIAutomationSelectionItemPattern>(&el, UIA_SelectionItemPatternId, "SelectionItem")?;
                    p.Select().map_err(|e| format!("Select failed on {desc}: {e}"))?;
                }
                "expand" => {
                    let p = pattern_as::<IUIAutomationExpandCollapsePattern>(&el, UIA_ExpandCollapsePatternId, "ExpandCollapse")?;
                    p.Expand().map_err(|e| format!("Expand failed on {desc}: {e}"))?;
                }
                "collapse" => {
                    let p = pattern_as::<IUIAutomationExpandCollapsePattern>(&el, UIA_ExpandCollapsePatternId, "ExpandCollapse")?;
                    p.Collapse().map_err(|e| format!("Collapse failed on {desc}: {e}"))?;
                }
                other => return Err(format!("unknown pattern '{other}' (use invoke, toggle, select, expand or collapse)")),
            }
        }
        Ok(format!("{pattern} applied to {desc}"))
    }

    fn set_value(&mut self, r: &str, value: &str) -> Result<String, String> {
        let el = self.lookup(r)?;
        unsafe {
            if el.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(false) {
                return Err("refusing to set a value on a password field via UIA".to_string());
            }
            let p = pattern_as::<IUIAutomationValuePattern>(&el, UIA_ValuePatternId, "Value")?;
            if p.CurrentIsReadOnly().map(|b| b.as_bool()).unwrap_or(false) {
                return Err("element is read-only".to_string());
            }
            p.SetValue(&windows::core::BSTR::from(value))
                .map_err(|e| format!("SetValue failed: {e}"))?;
        }
        Ok(format!("value set ({} chars)", value.chars().count()))
    }
}

#[cfg(windows)]
fn pattern<T: Interface>(
    el: &IUIAutomationElement,
    id: windows::Win32::UI::Accessibility::UIA_PATTERN_ID,
) -> Option<T> {
    // GetCurrentPattern can succeed with a null interface for
    // unsupported patterns; never cast a null pointer.
    let unk = unsafe { el.GetCurrentPattern(id) }.ok()?;
    if unk.as_raw().is_null() {
        return None;
    }
    unk.cast::<T>().ok()
}

#[cfg(windows)]
fn pattern_as<T: Interface>(
    el: &IUIAutomationElement,
    id: windows::Win32::UI::Accessibility::UIA_PATTERN_ID,
    name: &str,
) -> Result<T, String> {
    pattern::<T>(el, id).ok_or_else(|| format!("element does not expose the {name} pattern"))
}

#[cfg(windows)]
fn pattern_names(el: &IUIAutomationElement) -> Vec<&'static str> {
    let mut out = Vec::new();
    let checks: [(windows::Win32::UI::Accessibility::UIA_PATTERN_ID, &str); 6] = [
        (UIA_InvokePatternId, "invoke"),
        (UIA_ValuePatternId, "value"),
        (UIA_TextPatternId, "text"),
        (UIA_TogglePatternId, "toggle"),
        (UIA_SelectionItemPatternId, "select"),
        (UIA_ExpandCollapsePatternId, "expandcollapse"),
    ];
    for (id, name) in checks {
        let present = match unsafe { el.GetCurrentPattern(id) } {
            Ok(u) => !u.as_raw().is_null(),
            Err(_) => false,
        };
        if present {
            out.push(name);
        }
    }
    out
}

fn truncate_text(v: &str) -> String {
    const MAX: usize = 2000;
    if v.chars().count() > MAX {
        let cut: String = v.chars().take(MAX).collect();
        format!("{cut}\n[text truncated at {MAX} chars]")
    } else {
        v.to_string()
    }
}

#[cfg(windows)]
fn control_type_name(ct: UIA_CONTROLTYPE_ID) -> String {
    let name = match ct.0 {
        50000 => "Button",
        50001 => "Calendar",
        50002 => "CheckBox",
        50003 => "ComboBox",
        50004 => "Edit",
        50005 => "Hyperlink",
        50006 => "Image",
        50007 => "ListItem",
        50008 => "List",
        50009 => "Menu",
        50010 => "MenuBar",
        50011 => "MenuItem",
        50012 => "ProgressBar",
        50013 => "RadioButton",
        50014 => "ScrollBar",
        50015 => "Slider",
        50016 => "Spinner",
        50017 => "StatusBar",
        50018 => "Tab",
        50019 => "TabItem",
        50020 => "Text",
        50021 => "ToolBar",
        50022 => "ToolTip",
        50023 => "Tree",
        50024 => "TreeItem",
        50025 => "Custom",
        50026 => "Group",
        50027 => "Thumb",
        50028 => "DataGrid",
        50029 => "DataItem",
        50030 => "Document",
        50031 => "SplitButton",
        50032 => "Window",
        50033 => "Pane",
        50034 => "Header",
        50035 => "HeaderItem",
        50036 => "Table",
        50037 => "TitleBar",
        50038 => "Separator",
        50039 => "SemanticZoom",
        50040 => "AppBar",
        _ => "",
    };
    if name.is_empty() {
        format!("ControlType({})", ct.0)
    } else {
        name.to_string()
    }
}
