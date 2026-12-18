//! Display enumeration and PerMonitorV2 DPI awareness for the Windows adapter.
//!
//! With PerMonitorV2 set, `GetMonitorInfoW` reports monitor rectangles in physical
//! pixels. Logical coordinates are derived by dividing by the monitor DPI scale.
use crate::platform::DisplayInfo;
use crate::types::{ErrorCode, Result, SkydiveError};
use ::windows::Win32::Foundation::{BOOL, LPARAM, RECT, TRUE};
use ::windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
};
use ::windows::Win32::UI::HiDpi::{
    AreDpiAwarenessContextsEqual, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor,
    GetDpiForSystem, GetThreadDpiAwarenessContext, MDT_EFFECTIVE_DPI,
    SetProcessDpiAwarenessContext,
};
use ::windows::core::PCWSTR;

/// `MONITORINFO::dwFlags` bit for the primary monitor.
const PRIMARY_FLAG: u32 = 1;
const BASE_DPI: f64 = 96.0;

#[derive(Clone, Copy, Debug)]
pub(crate) struct MonitorEntry {
    pub display_id: [u16; 32],
    pub id_len: usize,
    pub hmonitor: HMONITOR,
    pub physical: RECT,
    pub dpi_scale: f64,
    pub primary: bool,
}

impl MonitorEntry {
    pub(crate) fn id(&self) -> String {
        String::from_utf16_lossy(&self.display_id[..self.id_len])
    }
    pub(crate) fn physical_width(&self) -> u32 {
        (self.physical.right - self.physical.left).max(0) as u32
    }
    pub(crate) fn physical_height(&self) -> u32 {
        (self.physical.bottom - self.physical.top).max(0) as u32
    }
    pub(crate) fn logical_width(&self) -> u32 {
        ((self.physical_width() as f64) / self.dpi_scale)
            .round()
            .max(1.0) as u32
    }
    pub(crate) fn logical_height(&self) -> u32 {
        ((self.physical_height() as f64) / self.dpi_scale)
            .round()
            .max(1.0) as u32
    }
    pub(crate) fn contains_physical(&self, x: i32, y: i32) -> bool {
        x >= self.physical.left
            && x < self.physical.right
            && y >= self.physical.top
            && y < self.physical.bottom
    }
    pub(crate) fn info(&self) -> DisplayInfo {
        DisplayInfo {
            display_id: self.id(),
            logical_width: self.logical_width(),
            logical_height: self.logical_height(),
            physical_width: self.physical_width().max(1),
            physical_height: self.physical_height().max(1),
            dpi_scale: self.dpi_scale,
            primary: self.primary,
            physical_x: self.physical.left,
            physical_y: self.physical.top,
        }
    }
}

unsafe extern "system" fn collect(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _rc: *mut RECT,
    data: LPARAM,
) -> BOOL {
    // SAFETY: `data` is the Vec pointer handed to EnumDisplayMonitors; it outlives the enumeration.
    unsafe {
        let out = &mut *(data.0 as *mut Vec<MonitorEntry>);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmonitor, &mut info.monitorInfo).as_bool() {
            let len = info
                .szDevice
                .iter()
                .position(|c| *c == 0)
                .unwrap_or(info.szDevice.len());
            let (mut dx, mut dy) = (0u32, 0u32);
            let scale = if GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok()
                && dx > 0
            {
                dx as f64 / BASE_DPI
            } else {
                // SAFETY: GetDpiForSystem takes no parameters and cannot fail destructively.
                let dpi = GetDpiForSystem();
                if dpi > 0 { dpi as f64 / BASE_DPI } else { 1.0 }
            };
            out.push(MonitorEntry {
                display_id: info.szDevice,
                id_len: len,
                hmonitor,
                physical: info.monitorInfo.rcMonitor,
                dpi_scale: scale,
                primary: info.monitorInfo.dwFlags & PRIMARY_FLAG != 0,
            });
        }
        TRUE
    }
}

/// Enumerate attached monitors. Fails closed when nothing can be enumerated.
pub(crate) fn enumerate() -> Result<Vec<MonitorEntry>> {
    let mut entries: Vec<MonitorEntry> = Vec::new();
    // SAFETY: `collect` only writes into `entries`, which outlives the enumeration.
    let ok = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut entries as *mut _ as isize),
        )
    }
    .as_bool();
    if !ok || entries.is_empty() {
        return Err(SkydiveError::new(
            ErrorCode::PathUnavailable,
            "no display could be enumerated",
        ));
    }
    Ok(entries)
}

pub fn list_displays() -> Result<Vec<DisplayInfo>> {
    Ok(enumerate()?.iter().map(MonitorEntry::info).collect())
}

pub fn find_display(display_id: &str) -> Result<DisplayInfo> {
    Ok(entry_for(display_id)?.info())
}

pub(crate) fn entry_for(display_id: &str) -> Result<MonitorEntry> {
    enumerate()?
        .into_iter()
        .find(|e| e.id() == display_id)
        .ok_or_else(|| SkydiveError::new(ErrorCode::TargetNotFound, "display id is not attached"))
}

pub(crate) fn entry_at_physical(x: i32, y: i32) -> Result<MonitorEntry> {
    enumerate()?
        .into_iter()
        .find(|e| e.contains_physical(x, y))
        .ok_or_else(|| {
            SkydiveError::new(
                ErrorCode::TargetNotFound,
                "point is not on any attached display",
            )
        })
}

/// Apply PerMonitorV2 to this process. Must run before any native window is created.
pub fn set_per_monitor_v2() -> Result<()> {
    if is_per_monitor_v2() {
        return Ok(());
    }
    // SAFETY: setting process DPI awareness has no out parameters and is idempotent.
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }.map_err(
        |e| {
            SkydiveError::new(
                ErrorCode::PlatformUnsupported,
                format!("PerMonitorV2 DPI awareness is unavailable: {e}"),
            )
        },
    )
}

/// True when the calling thread is already PerMonitorV2 aware.
pub fn is_per_monitor_v2() -> bool {
    // SAFETY: both calls take no parameters and only read thread state.
    unsafe {
        AreDpiAwarenessContextsEqual(
            GetThreadDpiAwarenessContext(),
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        )
    }
    .as_bool()
}

/// Wide-string helper shared by the native modules.
pub(crate) fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[allow(dead_code)]
fn _pcwstr_probe() -> PCWSTR {
    PCWSTR(std::ptr::null())
}
