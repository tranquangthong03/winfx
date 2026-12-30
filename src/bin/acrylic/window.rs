//! The one window the material is applied to, and its swap chain.
use std::path::Path;

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{Interface, Result};

use crate::gpu::Gpu;

pub struct Surface {
    swap: IDXGISwapChain1,
    size: (i32, i32),
    // Composition stays on screen only while these are alive.
    _composition: (IDCompositionDevice, IDCompositionTarget, IDCompositionVisual),
}

impl Surface {
    pub fn new(gpu: &Gpu, window: HWND, size: (i32, i32)) -> Result<Self> {
        unsafe {
            let dxgi: IDXGIDevice = gpu.device.cast()?;
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: size.0 as u32,
                Height: size.1 as u32,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                ..Default::default()
            };
            let swap = factory.CreateSwapChainForComposition(&gpu.device, &desc, None)?;
            let composition: IDCompositionDevice = DCompositionCreateDevice(&dxgi)?;
            let target = composition.CreateTargetForHwnd(window, true)?;
            let visual = composition.CreateVisual()?;
            visual.SetContent(&swap)?;
            target.SetRoot(&visual)?;
            composition.Commit()?;
            Ok(Surface { swap, size, _composition: (composition, target, visual) })
        }
    }

    /// Draws with `paint` and shows the result. `dump` also saves it, to check the output.
    pub fn frame(&self, gpu: &Gpu, dump: Option<&Path>, paint: impl FnOnce(&ID3D11RenderTargetView)) -> Result<()> {
        unsafe {
            let back: ID3D11Texture2D = self.swap.GetBuffer(0)?;
            let mut target = None;
            gpu.device.CreateRenderTargetView(&back, None, Some(&mut target))?;
            paint(&target.unwrap());
            if let Some(path) = dump {
                save(gpu, &back, self.size, path)?;
            }
            self.swap.Present(1, DXGI_PRESENT(0)).ok()
        }
    }
}

/// Writes a texture as a 32-bit BMP.
unsafe fn save(gpu: &Gpu, texture: &ID3D11Texture2D, size: (i32, i32), path: &Path) -> Result<()> {
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        desc.MiscFlags = 0;
        let mut copy = None;
        gpu.device.CreateTexture2D(&desc, None, Some(&mut copy))?;
        let copy = copy.unwrap();
        gpu.context.CopyResource(&copy, texture);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        gpu.context.Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let (width, height) = size;
        let image = width as u32 * height as u32 * 4;
        let mut out = b"BM".to_vec();
        for v in [54 + image, 0, 54, 40, width as u32, (-height) as u32, 0x0020_0001, 0, image, 0, 0, 0, 0] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for y in 0..height as usize {
            let row = mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize);
            out.extend_from_slice(std::slice::from_raw_parts(row, width as usize * 4));
        }
        gpu.context.Unmap(&copy, 0);
        if let Err(e) = std::fs::write(path, out) {
            eprintln!("cannot save {}: {e}", path.display());
        }
        Ok(())
    }
}
