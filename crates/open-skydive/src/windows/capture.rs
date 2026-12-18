//! Single-frame Windows Graphics Capture. Pixels stay in memory: nothing is written to disk.
use super::display;
use crate::frame::RawFrame;
use crate::platform::{DisplayInfo, ScreenSource};
use crate::types::{ErrorCode, Result, SkydiveError};
use ::windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use ::windows::Graphics::DirectX::DirectXPixelFormat;
use ::windows::Graphics::SizeInt32;
use ::windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL};
use ::windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use ::windows::Win32::Graphics::Dxgi::IDXGIDevice;
use ::windows::Win32::Graphics::Gdi::HMONITOR;
use ::windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use ::windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use ::windows::Win32::System::WinRT::{
    RO_INIT_SINGLETHREADED, RoGetActivationFactory, RoInitialize,
};
use ::windows::core::{HSTRING, Interface};
use std::cell::RefCell;
use std::time::{Duration, Instant};

const FRAME_WAIT_MS: u64 = 1_500;
const POLL_INTERVAL_MS: u64 = 5;

thread_local! {
    static DEVICE: RefCell<Option<(ID3D11Device, ID3D11DeviceContext)>> = const { RefCell::new(None) };
    static APARTMENT: RefCell<bool> = const { RefCell::new(false) };
}

/// Initialize the WinRT apartment on the calling thread exactly once per thread.
///
/// Capture, snapshots and injection all cache thread-local state, so they must run
/// on the same owner thread; this makes that requirement explicit instead of relying
/// on an implicit apartment.
pub(crate) fn ensure_apartment() -> Result<()> {
    if APARTMENT.with(|a| *a.borrow()) {
        return Ok(());
    }
    // SAFETY: initializing the WinRT apartment for the calling thread. A repeated
    // call returns S_FALSE, which is not an error.
    unsafe { RoInitialize(RO_INIT_SINGLETHREADED) }.map_err(|e| {
        SkydiveError::new(
            ErrorCode::PlatformUnsupported,
            format!("WinRT apartment initialization failed: {e}"),
        )
    })?;
    APARTMENT.with(|a| *a.borrow_mut() = true);
    Ok(())
}

/// WGC screen source. Holds no COM state: the D3D11 device is cached per thread.
#[derive(Clone, Copy, Debug, Default)]
pub struct WgcCapture;

impl WgcCapture {
    pub fn new() -> Self {
        Self
    }

    /// Capability probe for the fixed permission state.
    pub fn is_supported() -> bool {
        GraphicsCaptureSession::IsSupported().unwrap_or(false)
    }
}

impl ScreenSource for WgcCapture {
    fn displays(&self) -> Result<Vec<DisplayInfo>> {
        display::list_displays()
    }

    fn grab(&self, display_id: &str) -> Result<RawFrame> {
        ensure_apartment()?;
        if !Self::is_supported() {
            return Err(SkydiveError::new(
                ErrorCode::PlatformUnsupported,
                "Windows Graphics Capture is unavailable on this system",
            ));
        }
        let entry = display::entry_for(display_id)?;
        let (device, context) = d3d11_device()?;
        let winrt_device = winrt_device(&device)?;
        // SAFETY: the interop factory is activated for the documented runtime class.
        let item: GraphicsCaptureItem = item_for_monitor(entry.hmonitor)?;
        let size = item.Size().map_err(|e| {
            SkydiveError::new(
                ErrorCode::PathUnavailable,
                format!("capture item size is unavailable: {e}"),
            )
        })?;
        if size.Width <= 0 || size.Height <= 0 {
            return Err(SkydiveError::new(
                ErrorCode::PathUnavailable,
                "capture item has no area",
            ));
        }
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            SizeInt32 {
                Width: size.Width,
                Height: size.Height,
            },
        )
        .map_err(|e| {
            SkydiveError::new(
                ErrorCode::PathUnavailable,
                format!("capture frame pool creation failed: {e}"),
            )
        })?;
        let session = pool.CreateCaptureSession(&item).map_err(|e| {
            SkydiveError::new(
                ErrorCode::PathUnavailable,
                format!("capture session creation failed: {e}"),
            )
        })?;
        // The cursor is a user-visible affordance, not screen content; keep it out of frames.
        let _ = session.SetIsCursorCaptureEnabled(false);
        session.StartCapture().map_err(|e| {
            SkydiveError::new(
                ErrorCode::PathUnavailable,
                format!("capture session start failed: {e}"),
            )
        })?;

        let frame = next_frame(&pool);
        let copied = frame.and_then(|f| {
            let out = copy_to_rgba(&f, &device, &context, &entry);
            let _ = f.Close();
            out
        });
        let _ = session.Close();
        let _ = pool.Close();
        copied
    }
}

fn next_frame(pool: &Direct3D11CaptureFramePool) -> Result<Direct3D11CaptureFrame> {
    let deadline = Instant::now() + Duration::from_millis(FRAME_WAIT_MS);
    loop {
        if let Ok(frame) = pool.TryGetNextFrame() {
            return Ok(frame);
        }
        if Instant::now() >= deadline {
            return Err(SkydiveError::new(
                ErrorCode::Timeout,
                "no capture frame arrived before the deadline",
            ));
        }
        std::thread::sleep(Duration::from_millis(POLL_INTERVAL_MS));
    }
}

fn d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    if let Some(pair) = DEVICE.with(|d| d.borrow().clone()) {
        return Ok(pair);
    }
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    // SAFETY: all out parameters are valid Option slots owned by this frame.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            None,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None::<&[D3D_FEATURE_LEVEL]>,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .map_err(|e| {
        SkydiveError::new(
            ErrorCode::PlatformUnsupported,
            format!("D3D11 device creation failed: {e}"),
        )
    })?;
    let pair = (
        device.ok_or_else(|| {
            SkydiveError::new(
                ErrorCode::PlatformUnsupported,
                "D3D11 device was not returned",
            )
        })?,
        context.ok_or_else(|| {
            SkydiveError::new(
                ErrorCode::PlatformUnsupported,
                "D3D11 context was not returned",
            )
        })?,
    );
    DEVICE.with(|d| *d.borrow_mut() = Some(pair.clone()));
    Ok(pair)
}

fn winrt_device(
    device: &ID3D11Device,
) -> Result<::windows::Graphics::DirectX::Direct3D11::IDirect3DDevice> {
    let dxgi: IDXGIDevice = device.cast().map_err(|e| {
        SkydiveError::new(
            ErrorCode::PlatformUnsupported,
            format!("D3D11 device is not a DXGI device: {e}"),
        )
    })?;
    // SAFETY: the DXGI device is alive for the duration of the call.
    let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }.map_err(|e| {
        SkydiveError::new(
            ErrorCode::PlatformUnsupported,
            format!("WinRT device interop failed: {e}"),
        )
    })?;
    inspectable.cast().map_err(|e| {
        SkydiveError::new(
            ErrorCode::PlatformUnsupported,
            format!("WinRT device cast failed: {e}"),
        )
    })
}

fn item_for_monitor(hmonitor: HMONITOR) -> Result<GraphicsCaptureItem> {
    // SAFETY: activating the documented capture item factory and creating an item for
    // a monitor handle that is live for the duration of the call.
    let interop: IGraphicsCaptureItemInterop = unsafe {
        RoGetActivationFactory(&HSTRING::from(
            "Windows.Graphics.Capture.GraphicsCaptureItem",
        ))
    }
    .map_err(|e| {
        SkydiveError::new(
            ErrorCode::PlatformUnsupported,
            format!("capture item factory is unavailable: {e}"),
        )
    })?;
    // SAFETY: the monitor handle was enumerated in this process and is still valid.
    unsafe { interop.CreateForMonitor(hmonitor) }.map_err(|e| {
        SkydiveError::new(
            ErrorCode::PathUnavailable,
            format!("monitor capture item creation failed: {e}"),
        )
    })
}

fn copy_to_rgba(
    frame: &Direct3D11CaptureFrame,
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    entry: &display::MonitorEntry,
) -> Result<RawFrame> {
    let surface = frame.Surface().map_err(|e| {
        SkydiveError::new(
            ErrorCode::PathUnavailable,
            format!("capture frame surface is unavailable: {e}"),
        )
    })?;
    let access: IDirect3DDxgiInterfaceAccess = surface.cast().map_err(|e| {
        SkydiveError::new(
            ErrorCode::PathUnavailable,
            format!("surface interop is unavailable: {e}"),
        )
    })?;
    // SAFETY: the surface is alive for this call and implements the DXGI interop interface.
    let texture: ID3D11Texture2D = unsafe { access.GetInterface() }.map_err(|e| {
        SkydiveError::new(
            ErrorCode::PathUnavailable,
            format!("surface texture is unavailable: {e}"),
        )
    })?;

    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `desc` is a valid output buffer for GetDesc.
    unsafe { texture.GetDesc(&mut desc) };
    let width = desc.Width as usize;
    let height = desc.Height as usize;
    if width == 0 || height == 0 {
        return Err(SkydiveError::new(
            ErrorCode::PathUnavailable,
            "captured texture is empty",
        ));
    }

    let staging_desc = D3D11_TEXTURE2D_DESC {
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
        ..desc
    };
    let mut staging: Option<ID3D11Texture2D> = None;
    // SAFETY: `staging` is a valid out slot and `staging_desc` is fully initialized.
    unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }.map_err(|e| {
        SkydiveError::new(
            ErrorCode::PathUnavailable,
            format!("staging texture creation failed: {e}"),
        )
    })?;
    let staging = staging.ok_or_else(|| {
        SkydiveError::new(
            ErrorCode::PathUnavailable,
            "staging texture was not returned",
        )
    })?;
    // SAFETY: both textures have identical dimensions and format.
    unsafe { context.CopyResource(&staging, &texture) };

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: the staging texture is CPU readable and `mapped` is a valid out buffer.
    unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }.map_err(|e| {
        SkydiveError::new(
            ErrorCode::PathUnavailable,
            format!("staging texture map failed: {e}"),
        )
    })?;

    let row_pitch = mapped.RowPitch as usize;
    let rgba = if row_pitch < width * 4 {
        Vec::new()
    } else {
        // SAFETY: Map guarantees `RowPitch * height` readable bytes for the mapped subresource.
        let src =
            unsafe { std::slice::from_raw_parts(mapped.pData as *const u8, row_pitch * height) };
        let mut out = vec![0u8; width * height * 4];
        for y in 0..height {
            let row = &src[y * row_pitch..y * row_pitch + width * 4];
            let dst = &mut out[y * width * 4..(y + 1) * width * 4];
            for x in 0..width {
                let s = x * 4;
                let d = x * 4;
                dst[d] = row[s + 2];
                dst[d + 1] = row[s + 1];
                dst[d + 2] = row[s];
                dst[d + 3] = row[s + 3];
            }
        }
        out
    };
    // SAFETY: unmapping the subresource that this function mapped.
    unsafe { context.Unmap(&staging, 0) };

    if rgba.len() != width * height * 4 {
        return Err(SkydiveError::new(
            ErrorCode::PathUnavailable,
            "mapped capture surface had an unusable row pitch",
        ));
    }
    Ok(RawFrame {
        width: width as u32,
        height: height as u32,
        rgba,
        display_id: entry.id(),
        dpi_scale: entry.dpi_scale,
        origin_x: entry.physical.left as f64 / entry.dpi_scale,
        origin_y: entry.physical.top as f64 / entry.dpi_scale,
    })
}
