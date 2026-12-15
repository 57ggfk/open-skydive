//! UI Automation snapshot and control resolution.
//!
//! Snapshots cover the foreground window only. Elements are cached per thread and per
//! snapshot epoch, so a stale `ElementRef` cannot be replayed against a later
//! snapshot. Mutations are only reachable through the lease-validated injection path;
//! the public trait methods fail closed.
use crate::platform::{A11yNode, A11ySnapshot, AccessibilityTree};
use crate::types::{
    Coord, CoordSpace, ElementRef, ErrorCode, OpaqueToken, Result, SkydiveError, WindowRef,
};
use ::windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use ::windows::Win32::Security::{
    GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
};
use ::windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
};
use ::windows::Win32::System::Threading::{
    OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use ::windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern,
    IUIAutomationValuePattern, UIA_PATTERN_ID,
};
use ::windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
use ::windows::core::BSTR;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};

/// UIA control type ids are stable public constants, mirrored here so the mapping is
/// explicit and independent of generated symbol names.
const CT_BUTTON: i32 = 50000;
const CT_CHECKBOX: i32 = 50002;
const CT_COMBOBOX: i32 = 50003;
const CT_EDIT: i32 = 50004;
const CT_HYPERLINK: i32 = 50005;
const CT_IMAGE: i32 = 50006;
const CT_LISTITEM: i32 = 50007;
const CT_MENUITEM: i32 = 50011;
const CT_RADIOBUTTON: i32 = 50013;
const CT_SLIDER: i32 = 50015;
const CT_TABITEM: i32 = 50019;
const CT_TEXT: i32 = 50020;
const CT_TREEITEM: i32 = 50024;
const CT_DATAITEM: i32 = 50029;
const CT_WINDOW: i32 = 50032;
const CT_PANE: i32 = 50033;

const PATTERN_INVOKE: i32 = 10000;
const PATTERN_VALUE: i32 = 10002;

const MAX_DEPTH: usize = 48;
/// An element reference older than this is refused even if the epoch is unchanged.
const MAX_ELEMENT_AGE_MS: u64 = 2_000;

static EPOCH: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static AUTOMATION: RefCell<Option<IUIAutomation>> = const { RefCell::new(None) };
    static NODES: RefCell<HashMap<(u64, String), CachedElement>> = RefCell::new(HashMap::new());
    static WINDOWS: RefCell<HashMap<String, HWND>> = RefCell::new(HashMap::new());
}

/// The properties an element must still match at resolution time.
#[derive(Clone)]
struct CachedElement {
    element: IUIAutomationElement,
    role: Option<String>,
    name: Option<String>,
    rect: Option<(i32, i32, i32, i32)>,
    taken_at_mono_ms: u64,
}

/// UIA tree reader. Holds no COM state of its own.
#[derive(Clone, Copy, Debug, Default)]
pub struct UiaTree;

impl UiaTree {
    pub fn new() -> Self {
        Self
    }

    /// Capability probe for the fixed permission state.
    pub fn is_available() -> bool {
        automation().is_ok()
    }

    /// Register a window handle under an opaque token so snapshots can address it.
    /// Window enumeration is owned by the caller; this is the handoff point.
    #[allow(dead_code)]
    pub(crate) fn register_window(token: &OpaqueToken, hwnd: HWND) {
        WINDOWS.with(|w| w.borrow_mut().insert(token.0.clone(), hwnd));
    }

    fn hwnd_for(token: &OpaqueToken) -> Result<HWND> {
        WINDOWS
            .with(|w| w.borrow().get(&token.0).copied())
            .ok_or_else(|| {
                SkydiveError::new(
                    ErrorCode::TargetNotFound,
                    "window token is not registered in this session",
                )
            })
    }

    /// Re-resolve an element and confirm it still is what the snapshot described.
    ///
    /// Fails closed when the reference is stale, the element moved, its semantics
    /// changed, or its owning process is elevated.
    fn resolve(&self, element: &ElementRef) -> Result<IUIAutomationElement> {
        if element.snapshot_epoch != EPOCH.load(Ordering::SeqCst) {
            return Err(SkydiveError::new(
                ErrorCode::ElementStale,
                "element reference is from an older snapshot",
            ));
        }
        let now = super::mono_ms();
        if now.saturating_sub(element.taken_at_mono_ms) > MAX_ELEMENT_AGE_MS {
            return Err(SkydiveError::new(
                ErrorCode::ElementStale,
                "element reference is older than the freshness bound",
            ));
        }
        let cached = NODES
            .with(|n| {
                n.borrow()
                    .get(&(element.snapshot_epoch, element.node_id.0.clone()))
                    .cloned()
            })
            .ok_or_else(|| {
                SkydiveError::new(
                    ErrorCode::ElementStale,
                    "element reference is no longer resolvable",
                )
            })?;
        if now.saturating_sub(cached.taken_at_mono_ms) > MAX_ELEMENT_AGE_MS {
            return Err(SkydiveError::new(
                ErrorCode::ElementStale,
                "cached element expired",
            ));
        }
        let live = describe_raw(&cached.element);
        if live.role != cached.role || live.name != cached.name {
            return Err(SkydiveError::new(
                ErrorCode::ElementStale,
                "element semantics changed since the snapshot",
            ));
        }
        if live.rect != cached.rect {
            return Err(SkydiveError::new(
                ErrorCode::ElementStale,
                "element moved since the snapshot",
            ));
        }
        if is_elevated(&cached.element) {
            return Err(SkydiveError::new(
                ErrorCode::ElevatedTarget,
                "target belongs to an elevated process",
            ));
        }
        Ok(cached.element)
    }

    /// Invoke a control. Only the lease-validated injection path calls this.
    pub(crate) fn invoke_resolved(&self, element: &ElementRef) -> Result<()> {
        let target = self.resolve(element)?;
        // SAFETY: querying a pattern on a live element this call owns.
        let pattern: IUIAutomationInvokePattern =
            unsafe { target.GetCurrentPatternAs(UIA_PATTERN_ID(PATTERN_INVOKE)) }.map_err(
                |_| SkydiveError::new(ErrorCode::InvalidRequest, "element does not support invoke"),
            )?;
        // SAFETY: the pattern is owned by this call and outlives Invoke.
        unsafe { pattern.Invoke() }
            .map_err(|e| SkydiveError::new(ErrorCode::InjectFailed, format!("invoke failed: {e}")))
    }

    /// Set a control value. Only the lease-validated injection path calls this.
    pub(crate) fn set_value_resolved(&self, element: &ElementRef, value: &str) -> Result<()> {
        let target = self.resolve(element)?;
        // SAFETY: reading a property from a live element this call owns.
        if unsafe { target.CurrentIsPassword() }
            .map(|b| b.as_bool())
            .unwrap_or(false)
        {
            return Err(SkydiveError::new(
                ErrorCode::SensitiveTarget,
                "password fields are never driven",
            ));
        }
        // SAFETY: querying a pattern on a live element this call owns.
        let pattern: IUIAutomationValuePattern =
            unsafe { target.GetCurrentPatternAs(UIA_PATTERN_ID(PATTERN_VALUE)) }.map_err(|_| {
                SkydiveError::new(
                    ErrorCode::InvalidRequest,
                    "element does not support value assignment",
                )
            })?;
        // SAFETY: the pattern is owned by this call and outlives SetValue.
        unsafe { pattern.SetValue(&BSTR::from(value)) }.map_err(|e| {
            SkydiveError::new(
                ErrorCode::InjectFailed,
                format!("value assignment failed: {e}"),
            )
        })
    }
}

impl AccessibilityTree for UiaTree {
    fn snapshot(&self, window: Option<&WindowRef>, max_nodes: usize) -> Result<A11ySnapshot> {
        let automation = automation()?;
        // SAFETY: the automation client is owned by this thread and live for the call.
        let walker = unsafe { automation.ControlViewWalker() }.map_err(|e| {
            SkydiveError::new(
                ErrorCode::PathUnavailable,
                format!("control view walker is unavailable: {e}"),
            )
        })?;

        // Only the foreground window is read; the desktop root is never walked.
        let root = match window {
            Some(w) => {
                let hwnd = Self::hwnd_for(&w.token)?;
                // SAFETY: the handle came from this session's window registry.
                unsafe { automation.ElementFromHandle(hwnd) }.map_err(|e| {
                    SkydiveError::new(
                        ErrorCode::TargetNotFound,
                        format!("window is not accessible: {e}"),
                    )
                })?
            }
            None => {
                // SAFETY: reading the foreground window has no out parameters.
                let hwnd = unsafe { GetForegroundWindow() };
                if hwnd.0.is_null() {
                    return Err(SkydiveError::new(
                        ErrorCode::TargetNotFound,
                        "no foreground window is available",
                    ));
                }
                // SAFETY: the handle was just read from the OS and is live.
                unsafe { automation.ElementFromHandle(hwnd) }.map_err(|e| {
                    SkydiveError::new(
                        ErrorCode::TargetNotFound,
                        format!("foreground window is not accessible: {e}"),
                    )
                })?
            }
        };

        let epoch = EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
        let taken_at = super::mono_ms();
        let limit = max_nodes.max(1);
        let mut nodes = Vec::new();
        let mut cache: HashMap<(u64, String), CachedElement> = HashMap::new();
        let mut queue: VecDeque<(IUIAutomationElement, usize)> = VecDeque::new();
        let mut truncated = false;
        queue.push_back((root, 0));

        while let Some((element, depth)) = queue.pop_front() {
            if nodes.len() >= limit {
                truncated = true;
                break;
            }
            let node_id = format!("{epoch}:{}", nodes.len());
            let raw = describe_raw(&element);
            let sensitive = unsafe { element.CurrentIsPassword() }
                .map(|b| b.as_bool())
                .unwrap_or(false);

            let mut actions = Vec::new();
            // SAFETY: pattern probes on a live element; each result is dropped at once.
            if unsafe {
                element.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_PATTERN_ID(
                    PATTERN_INVOKE,
                ))
            }
            .is_ok()
            {
                actions.push("invoke".to_string());
            }
            if unsafe {
                element
                    .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_PATTERN_ID(PATTERN_VALUE))
            }
            .is_ok()
            {
                actions.push("set_value".to_string());
            }

            // A sensitive field never exposes its name or value to the upper layer.
            let (name, value) = if sensitive {
                (None, None)
            } else {
                (raw.name.clone(), raw.value.clone())
            };
            let rect = raw.rect.and_then(|(l, t, r, b)| logical_rect(l, t, r, b));

            cache.insert(
                (epoch, node_id.clone()),
                CachedElement {
                    element: element.clone(),
                    role: raw.role.clone(),
                    name: raw.name.clone(),
                    rect: raw.rect,
                    taken_at_mono_ms: taken_at,
                },
            );
            nodes.push(A11yNode {
                element_ref: ElementRef {
                    snapshot_epoch: epoch,
                    node_id: OpaqueToken(node_id),
                    taken_at_mono_ms: taken_at,
                },
                role: raw.role,
                name,
                value,
                rect,
                actions,
                sensitive,
            });
            if depth >= MAX_DEPTH {
                continue;
            }
            // SAFETY: the walker and element are live; references stay owned by the queue.
            let mut child = unsafe { walker.GetFirstChildElement(&element) }.ok();
            while let Some(current) = child {
                queue.push_back((current.clone(), depth + 1));
                child = unsafe { walker.GetNextSiblingElement(&current) }.ok();
                if queue.len() > limit * 4 {
                    truncated = true;
                    break;
                }
            }
            if truncated {
                break;
            }
        }

        let described = nodes
            .iter()
            .filter(|n| n.role.is_some() && n.name.is_some())
            .count();
        let coverage = if nodes.is_empty() {
            0.0
        } else {
            described as f32 / nodes.len() as f32
        };
        NODES.with(|n| *n.borrow_mut() = cache);
        Ok(A11ySnapshot {
            epoch,
            taken_at_mono_ms: taken_at,
            nodes,
            coverage,
            truncated,
        })
    }

    fn invoke(&self, _element: &ElementRef) -> Result<()> {
        Err(SkydiveError::new(
            ErrorCode::Unauthorized,
            "semantic mutation requires a signed lease; call the injector with a validated action",
        ))
    }

    fn set_value(&self, _element: &ElementRef, _value: &str) -> Result<()> {
        Err(SkydiveError::new(
            ErrorCode::Unauthorized,
            "semantic mutation requires a signed lease; call the injector with a validated action",
        ))
    }
}

/// Raw element properties, before redaction and coordinate conversion.
struct RawElement {
    role: Option<String>,
    name: Option<String>,
    value: Option<String>,
    rect: Option<(i32, i32, i32, i32)>,
}

fn describe_raw(element: &IUIAutomationElement) -> RawElement {
    // SAFETY: each call reads a property from an element live for this function; no
    // reference escapes.
    unsafe {
        let control_type = element.CurrentControlType().map(|c| c.0).unwrap_or(-1);
        RawElement {
            role: role_name(control_type).map(str::to_string),
            name: element
                .CurrentName()
                .ok()
                .map(|b| b.to_string())
                .filter(|s| !s.is_empty()),
            value: element
                .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_PATTERN_ID(PATTERN_VALUE))
                .ok()
                .and_then(|p| p.CurrentValue().ok())
                .map(|b| b.to_string()),
            rect: element.CurrentBoundingRectangle().ok().and_then(|r| {
                let (w, h) = (r.right - r.left, r.bottom - r.top);
                if w <= 0 || h <= 0 {
                    None
                } else {
                    Some((r.left, r.top, r.right, r.bottom))
                }
            }),
        }
    }
}

/// Convert a physical UIA rectangle to a logical-point centre on its own display.
fn logical_rect(left: i32, top: i32, right: i32, bottom: i32) -> Option<Coord> {
    let cx = left + (right - left) / 2;
    let cy = top + (bottom - top) / 2;
    let entry = super::display::entry_at_physical(cx, cy).ok()?;
    Some(Coord {
        space: CoordSpace::LogicalPt,
        x: cx as f64 / entry.dpi_scale,
        y: cy as f64 / entry.dpi_scale,
        display_id: entry.id(),
        dpi_scale: entry.dpi_scale,
    })
}

/// Fail closed when the owning process is elevated and cannot be inspected.
fn is_elevated(element: &IUIAutomationElement) -> bool {
    // SAFETY: property read on a live element; the pid is a plain integer.
    let pid = match unsafe { element.CurrentProcessId() } {
        Ok(p) if p > 0 => p as u32,
        _ => return true,
    };
    // SAFETY: handles opened here are closed before returning.
    unsafe {
        let process: HANDLE = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => h,
            // Cannot inspect: treat as elevated.
            Err(_) => return true,
        };
        let mut token = HANDLE::default();
        if OpenProcessToken(process, TOKEN_QUERY, &mut token).is_err() {
            let _ = CloseHandle(process);
            return true;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut returned = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut core::ffi::c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
        .is_ok();
        let _ = CloseHandle(token);
        let _ = CloseHandle(process);
        // Unknown means elevated: fail closed.
        !ok || elevation.TokenIsElevated != 0
    }
}

fn role_name(control_type: i32) -> Option<&'static str> {
    Some(match control_type {
        CT_BUTTON => "button",
        CT_CHECKBOX => "checkbox",
        CT_COMBOBOX => "combobox",
        CT_EDIT => "textbox",
        CT_HYPERLINK => "link",
        CT_IMAGE => "image",
        CT_LISTITEM => "listitem",
        CT_MENUITEM => "menuitem",
        CT_RADIOBUTTON => "radio",
        CT_SLIDER => "slider",
        CT_TABITEM => "tab",
        CT_TEXT => "static",
        CT_TREEITEM => "treeitem",
        CT_DATAITEM => "tablecell",
        CT_WINDOW => "window",
        CT_PANE => "window",
        _ => return None,
    })
}

/// Automation client for the calling (owner) thread. Snapshots and injection must run
/// on the same thread because the element cache is thread-local.
pub(crate) fn automation() -> Result<IUIAutomation> {
    if let Some(existing) = AUTOMATION.with(|a| a.borrow().clone()) {
        return Ok(existing);
    }
    // SAFETY: initializing COM on the calling thread; a repeated call is a no-op.
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok();
    // SAFETY: CUIAutomation is the documented in-proc class for the automation client.
    let automation: IUIAutomation =
        unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.map_err(|e| {
            SkydiveError::new(
                ErrorCode::PlatformUnsupported,
                format!("UI Automation is unavailable: {e}"),
            )
        })?;
    AUTOMATION.with(|a| *a.borrow_mut() = Some(automation.clone()));
    Ok(automation)
}
