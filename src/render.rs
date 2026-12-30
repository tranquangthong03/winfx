//! Draws a window picture as one continuous Direct3D mesh: smooth edges, rounded corners, filtered scaling.
use std::cell::OnceCell;
use std::rc::Rc;

use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::core::{Interface, PCSTR, Result, s};

/// One horizontal line of the mesh, in screen pixels. `v` is the matching height in the picture, 0..=1.
#[derive(Clone, Copy, Debug)]
pub struct Row {
    pub left: f32,
    pub right: f32,
    pub y: f32,
    pub v: f32,
}

const MAX_ROWS: usize = 129;

const SHADER: &str = r"
cbuffer Frame : register(b0) { float2 size; float radius; float opacity; };
Texture2D picture : register(t0);
SamplerState smooth_sampler : register(s0);
struct V { float4 pos : SV_Position; float2 uv : TEXCOORD0; };

V vs(float2 pos : POSITION, float2 uv : TEXCOORD0) {
    V o;
    o.pos = float4(pos, 0, 1);
    o.uv = uv;
    return o;
}

float4 ps(V i) : SV_Target {
    // Signed distance to the rounded window outline, in picture pixels (negative inside).
    float2 q = abs(i.uv * size - size / 2) - (size / 2 - radius);
    float d = length(max(q, 0)) + min(max(q.x, q.y), 0) - radius;
    float pixel = max(fwidth(d), 0.0001);
    float coverage = saturate(-d / pixel);
    float3 color = picture.Sample(smooth_sampler, i.uv).rgb;
    // The hairline Windows draws around a window is not part of its picture.
    float border = saturate(2 + d / pixel);
    color = lerp(color, float3(0.5, 0.5, 0.5), border * 0.45);
    float a = coverage * opacity;
    return float4(color * a, a);
}
";

/// Device and shaders, built once because creating them takes tens of milliseconds.
struct Gpu {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    layout: ID3D11InputLayout,
    sampler: ID3D11SamplerState,
}

thread_local! {
    static GPU: OnceCell<Option<Rc<Gpu>>> = const { OnceCell::new() };
}

fn gpu() -> Option<Rc<Gpu>> {
    GPU.with(|cell| cell.get_or_init(|| Gpu::new().map(Rc::new).ok()).clone())
}

/// Creates the device ahead of the first animation. False if this machine cannot.
pub fn warm_up() -> bool {
    gpu().is_some()
}

pub(crate) unsafe fn compile(source: &str, entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    let mut code = None;
    unsafe {
        D3DCompile(source.as_ptr().cast(), source.len(), None, None, None, entry, target, 0, 0, &mut code, None)?;
    }
    Ok(code.expect("D3DCompile succeeded without output"))
}

pub(crate) fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let (mut device, mut context) = (None, None);
    unsafe {
        D3D11CreateDevice(
            None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None, D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut context),
        )?;
    }
    Ok((device.unwrap(), context.unwrap()))
}

pub(crate) unsafe fn bytes(blob: &ID3DBlob) -> &[u8] {
    unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()) }
}

impl Gpu {
    fn new() -> Result<Self> {
        unsafe {
            let (device, context) = create_device()?;
            let vs_code = compile(SHADER, s!("vs"), s!("vs_4_0"))?;
            let ps_code = compile(SHADER, s!("ps"), s!("ps_4_0"))?;
            let mut vs = None;
            device.CreateVertexShader(bytes(&vs_code), None, Some(&mut vs))?;
            let mut ps = None;
            device.CreatePixelShader(bytes(&ps_code), None, Some(&mut ps))?;
            let element = |name, offset| D3D11_INPUT_ELEMENT_DESC {
                SemanticName: name,
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: offset,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                InstanceDataStepRate: 0,
            };
            let mut layout = None;
            device.CreateInputLayout(&[element(s!("POSITION"), 0), element(s!("TEXCOORD"), 8)], bytes(&vs_code), Some(&mut layout))?;
            let mut sampler = None;
            device.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_ANISOTROPIC,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    MaxAnisotropy: 8,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                },
                Some(&mut sampler),
            )?;
            Ok(Gpu { device, context, vs: vs.unwrap(), ps: ps.unwrap(), layout: layout.unwrap(), sampler: sampler.unwrap() })
        }
    }

    fn buffer(&self, size: usize, bind: D3D11_BIND_FLAG) -> Result<ID3D11Buffer> {
        let desc = D3D11_BUFFER_DESC { ByteWidth: size as u32, BindFlags: bind.0 as u32, ..Default::default() };
        let mut buffer = None;
        unsafe { self.device.CreateBuffer(&desc, None, Some(&mut buffer))? };
        Ok(buffer.unwrap())
    }

    /// The bitmap as a mipmapped texture, so shrinking it does not break thin lines.
    unsafe fn texture(&self, bitmap: HBITMAP, width: i32, height: i32) -> Result<ID3D11ShaderResourceView> {
        let mut pixels = vec![0u32; (width * height) as usize];
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let screen = GetDC(None);
            let lines = GetDIBits(screen, bitmap, 0, height as u32, Some(pixels.as_mut_ptr().cast()), &mut info, DIB_RGB_COLORS);
            ReleaseDC(None, screen);
            if lines != height {
                return Err(windows::core::Error::from_thread());
            }
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width as u32,
                Height: height as u32,
                MipLevels: 0,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                MiscFlags: D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32,
                ..Default::default()
            };
            let mut texture = None;
            self.device.CreateTexture2D(&desc, None, Some(&mut texture))?;
            let texture = texture.unwrap();
            self.context.UpdateSubresource(&texture, 0, None, pixels.as_ptr().cast(), width as u32 * 4, 0);
            let mut view = None;
            self.device.CreateShaderResourceView(&texture, None, Some(&mut view))?;
            let view = view.unwrap();
            self.context.GenerateMips(&view);
            Ok(view)
        }
    }
}

/// A picture being animated on one of our windows.
pub struct Scene {
    gpu: Rc<Gpu>,
    swap: IDXGISwapChain1,
    view: ID3D11ShaderResourceView,
    vertices: ID3D11Buffer,
    constants: ID3D11Buffer,
    area: RECT,
    size: (i32, i32),
    radius: f32,
    // Composition stays on screen only while these are alive.
    _composition: (IDCompositionDevice, IDCompositionTarget, IDCompositionVisual),
}

impl Scene {
    /// `window` covers `area` of the screen and has no redirection surface.
    pub unsafe fn new(window: HWND, area: RECT, bitmap: HBITMAP, size: (i32, i32), radius: f32) -> Result<Self> {
        let gpu = gpu().ok_or_else(windows::core::Error::from_thread)?;
        unsafe {
            let view = gpu.texture(bitmap, size.0, size.1)?;
            let dxgi: IDXGIDevice = gpu.device.cast()?;
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: (area.right - area.left) as u32,
                Height: (area.bottom - area.top) as u32,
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
            let vertices = gpu.buffer(MAX_ROWS * 2 * size_of::<[f32; 4]>(), D3D11_BIND_VERTEX_BUFFER)?;
            let constants = gpu.buffer(size_of::<[f32; 4]>(), D3D11_BIND_CONSTANT_BUFFER)?;
            Ok(Scene { gpu, swap, view, vertices, constants, area, size, radius, _composition: (composition, target, visual) })
        }
    }

    /// Swaps in a newer picture of the same size.
    pub unsafe fn update(&mut self, bitmap: HBITMAP) -> Result<()> {
        self.view = unsafe { self.gpu.texture(bitmap, self.size.0, self.size.1)? };
        Ok(())
    }

    /// Draws one frame and waits for the compositor to take it.
    pub unsafe fn draw(&self, rows: &[Row], opacity: f32) -> Result<()> {
        let (width, height) = ((self.area.right - self.area.left) as f32, (self.area.bottom - self.area.top) as f32);
        let mut mesh = [[0.0f32; 4]; MAX_ROWS * 2];
        let rows = &rows[..rows.len().min(MAX_ROWS)];
        for (row, pair) in rows.iter().zip(mesh.as_chunks_mut::<2>().0) {
            let x = |screen: f32| (screen - self.area.left as f32) / width * 2.0 - 1.0;
            let y = 1.0 - (row.y - self.area.top as f32) / height * 2.0;
            pair[0] = [x(row.left), y, 0.0, row.v];
            pair[1] = [x(row.right), y, 1.0, row.v];
        }
        let constants = [self.size.0 as f32, self.size.1 as f32, self.radius, opacity];
        let gpu = &self.gpu;
        let context = &gpu.context;
        unsafe {
            context.UpdateSubresource(&self.vertices, 0, None, mesh.as_ptr().cast(), 0, 0);
            context.UpdateSubresource(&self.constants, 0, None, constants.as_ptr().cast(), 0, 0);
            let back: ID3D11Texture2D = self.swap.GetBuffer(0)?;
            let mut target = None;
            gpu.device.CreateRenderTargetView(&back, None, Some(&mut target))?;
            let target = target.unwrap();
            context.ClearRenderTargetView(&target, &[0.0; 4]);
            context.OMSetRenderTargets(Some(&[Some(target)]), None);
            context.RSSetViewports(Some(&[D3D11_VIEWPORT { Width: width, Height: height, MaxDepth: 1.0, ..Default::default() }]));
            context.IASetInputLayout(&gpu.layout);
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            let stride = size_of::<[f32; 4]>() as u32;
            let offset = 0;
            context.IASetVertexBuffers(0, 1, Some(&Some(self.vertices.clone())), Some(&stride), Some(&offset));
            context.VSSetShader(&gpu.vs, None);
            context.PSSetShader(&gpu.ps, None);
            context.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            context.PSSetShaderResources(0, Some(&[Some(self.view.clone())]));
            context.PSSetSamplers(0, Some(&[Some(gpu.sampler.clone())]));
            context.Draw(rows.len() as u32 * 2, 0);
            self.swap.Present(1, DXGI_PRESENT(0)).ok()
        }
    }
}
