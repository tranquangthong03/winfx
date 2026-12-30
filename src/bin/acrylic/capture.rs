//! Backdrop capture. The newest frame is kept and read in place; it is never copied.
use windows::Graphics::Capture::*;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{Interface, Result, factory};

pub struct Capture {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    winrt: IDirect3DDevice,
    size: windows::Graphics::SizeInt32,
    reports_dirty: bool,
    // Held so its texture stays valid until the next one arrives.
    frame: Option<Direct3D11CaptureFrame>,
    pub view: Option<ID3D11ShaderResourceView>,
    pub texture_size: (i32, i32),
}

impl Capture {
    pub fn new(device: &ID3D11Device, monitor: HMONITOR) -> Result<Self> {
        unsafe {
            let winrt: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&device.cast::<IDXGIDevice>()?)?.cast()?;
            let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            let item: GraphicsCaptureItem = interop.CreateForMonitor(monitor)?;
            let size = item.Size()?;
            // Three buffers: one held here, two for the compositor to fill.
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&winrt, DirectXPixelFormat::B8G8R8A8UIntNormalized, 3, size)?;
            let session = pool.CreateCaptureSession(&item)?;
            // Both are newer than capture itself; older Windows keeps the cursor and yellow border.
            let _ = session.SetIsCursorCaptureEnabled(false);
            let _ = session.SetIsBorderRequired(false);
            let reports_dirty = session.SetDirtyRegionMode(GraphicsCaptureDirtyRegionMode::ReportOnly).is_ok();
            session.StartCapture()?;
            Ok(Capture { pool, session, winrt, size, reports_dirty, frame: None, view: None, texture_size: (0, 0) })
        }
    }

    /// Takes whatever has arrived. True if something inside `area` (monitor pixels) changed.
    pub fn poll(&mut self, device: &ID3D11Device, area: RECT) -> Result<bool> {
        let mut changed = false;
        while let Ok(frame) = self.pool.TryGetNextFrame() {
            let size = frame.ContentSize()?;
            if size != self.size {
                self.size = size;
                self.pool.Recreate(&self.winrt, DirectXPixelFormat::B8G8R8A8UIntNormalized, 3, size)?;
                continue;
            }
            changed |= self.frame.is_none() || !self.reports_dirty || touches(&frame, area);
            let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
            unsafe {
                let texture: ID3D11Texture2D = access.GetInterface()?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                texture.GetDesc(&mut desc);
                let mut view = None;
                device.CreateShaderResourceView(&texture, None, Some(&mut view))?;
                self.view = view;
                self.texture_size = (desc.Width as i32, desc.Height as i32);
            }
            if let Some(old) = self.frame.replace(frame) {
                old.Close()?;
            }
        }
        Ok(changed)
    }
}

fn touches(frame: &Direct3D11CaptureFrame, area: RECT) -> bool {
    let Ok(regions) = frame.DirtyRegions() else { return true };
    let count = regions.Size().unwrap_or(0);
    (0..count).any(|i| {
        regions.GetAt(i).map_or(true, |r| {
            // Our own excluded window leaves a one pixel sliver at its edge every time it is shown.
            // Counting it would redraw forever, and nothing that thin survives the blur.
            r.Width > 1 && r.Height > 1
                && r.X < area.right && r.X + r.Width > area.left && r.Y < area.bottom && r.Y + r.Height > area.top
        })
    })
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
