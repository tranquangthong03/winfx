//! Acrylic composition: tint, noise, edges, shadow and the foreground text.
use windows::Win32::Graphics::Direct3D11::*;
use windows::core::{Result, s};
use windows_sys::Win32::Graphics::Gdi::*;

use crate::blur::Blurred;
use crate::gpu::Gpu;
use crate::wide;

/// What the user can change. Every number is eased toward its new value.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Look {
    pub opacity: f32,
    /// Blur radius in logical pixels.
    pub blur: f32,
    pub noise: f32,
    pub tint: [f32; 3],
    pub text: [f32; 3],
    pub dark: f32,
}

pub const TINTS: [&str; 4] = ["neutral", "blue", "violet", "amber"];

impl Look {
    pub fn new(dark: bool, tint: usize, opacity: f32, blur: f32, noise: f32) -> Self {
        const DARK: [[f32; 3]; 4] = [[0.13, 0.13, 0.13], [0.07, 0.12, 0.25], [0.18, 0.10, 0.25], [0.24, 0.16, 0.06]];
        const LIGHT: [[f32; 3]; 4] = [[0.95, 0.95, 0.95], [0.86, 0.92, 1.00], [0.94, 0.89, 1.00], [1.00, 0.94, 0.83]];
        Look {
            opacity,
            blur,
            noise,
            tint: if dark { DARK[tint] } else { LIGHT[tint] },
            text: if dark { [0.97; 3] } else { [0.08; 3] },
            dark: f32::from(u8::from(dark)),
        }
    }

    /// Moves toward `goal`; true while still moving.
    pub fn ease(&mut self, goal: &Look, amount: f32) -> bool {
        let before = *self;
        let step = |v: &mut f32, to: f32| *v = if (to - *v).abs() < 0.002 { to } else { *v + (to - *v) * amount };
        step(&mut self.opacity, goal.opacity);
        step(&mut self.blur, goal.blur);
        step(&mut self.noise, goal.noise);
        step(&mut self.dark, goal.dark);
        for i in 0..3 {
            step(&mut self.tint[i], goal.tint[i]);
            step(&mut self.text[i], goal.text[i]);
        }
        *self != before
    }
}

#[repr(C)]
struct Constants {
    window_size: [f32; 2],
    card_origin: [f32; 2],
    card_size: [f32; 2],
    sample_origin: [f32; 2],
    blur_size: [f32; 2],
    radius: f32,
    opacity: f32,
    tint: [f32; 4],
    text: [f32; 4],
    noise: f32,
    shadow: f32,
    dark: f32,
    unit: f32,
}

/// Where the card sits, in screen pixels.
pub struct Layout {
    pub window: (i32, i32),
    pub margin: i32,
    pub card: (i32, i32),
    pub unit: f32,
}

pub struct Material {
    shader: ID3D11PixelShader,
    constants: ID3D11Buffer,
    ink: ID3D11Texture2D,
    ink_view: ID3D11ShaderResourceView,
}

impl Material {
    pub fn new(gpu: &Gpu, layout: &Layout) -> Result<Self> {
        let ink = gpu.texture(layout.card.0, layout.card.1, D3D11_BIND_SHADER_RESOURCE.0 as u32)?;
        let mut ink_view = None;
        unsafe { gpu.device.CreateShaderResourceView(&ink, None, Some(&mut ink_view))? };
        Ok(Material {
            shader: gpu.pixel_shader(s!("material"))?,
            constants: gpu.constants(size_of::<Constants>())?,
            ink,
            ink_view: ink_view.unwrap(),
        })
    }

    /// Redraws the text layer. Only needed when what it says changes.
    pub fn write(&self, gpu: &Gpu, layout: &Layout, lines: &[String]) {
        let pixels = rasterize(layout, lines);
        unsafe { gpu.context.UpdateSubresource(&self.ink, 0, None, pixels.as_ptr().cast(), layout.card.0 as u32 * 4, 0) };
    }

    pub fn draw(&self, gpu: &Gpu, target: &ID3D11RenderTargetView, layout: &Layout, look: &Look, backdrop: &Blurred, sample_origin: (i32, i32)) {
        let pair = |p: (i32, i32)| [p.0 as f32, p.1 as f32];
        let rgb = |c: [f32; 3]| [c[0], c[1], c[2], 1.0];
        let constants = Constants {
            window_size: pair(layout.window),
            card_origin: pair((layout.margin, layout.margin)),
            card_size: pair(layout.card),
            sample_origin: pair(sample_origin),
            blur_size: [backdrop.covers.0, backdrop.covers.1],
            radius: 8.0 * layout.unit,
            opacity: look.opacity,
            tint: rgb(look.tint),
            text: rgb(look.text),
            noise: look.noise,
            shadow: 0.32,
            dark: look.dark,
            unit: layout.unit,
        };
        let inputs = [Some(backdrop.view.clone()), Some(self.ink_view.clone())];
        gpu.draw(target, layout.window, &self.shader, 1, &self.constants, &constants, &inputs);
    }
}

/// White antialiased text on black; the shader uses it as coverage.
fn rasterize(layout: &Layout, lines: &[String]) -> Vec<u32> {
    let (width, height) = layout.card;
    let scaled = |v: f32| (v * layout.unit).round() as i32;
    unsafe {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                ..std::mem::zeroed()
            },
            ..std::mem::zeroed()
        };
        let dc = CreateCompatibleDC(std::ptr::null_mut());
        let mut bits = std::ptr::null_mut();
        let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        if bitmap.is_null() {
            DeleteDC(dc);
            return vec![0; (width * height) as usize];
        }
        let old = SelectObject(dc, bitmap);
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, 0x00FF_FFFF);
        let face = wide("Segoe UI");
        let mut y = scaled(28.0);
        for (i, line) in lines.iter().enumerate() {
            let (size, weight) = if i == 0 { (28.0, 600) } else { (15.0, 400) };
            let font = CreateFontW(-scaled(size), 0, 0, 0, weight, 0, 0, 0, 0, 0, 0, ANTIALIASED_QUALITY as u32, 0, face.as_ptr());
            let previous = SelectObject(dc, font);
            let text: Vec<u16> = line.encode_utf16().collect();
            TextOutW(dc, scaled(28.0), y, text.as_ptr(), text.len() as i32);
            SelectObject(dc, previous);
            DeleteObject(font);
            y += scaled(if i == 0 { 56.0 } else { 26.0 });
        }
        GdiFlush();
        let pixels = std::slice::from_raw_parts(bits.cast::<u32>(), (width * height) as usize).to_vec();
        SelectObject(dc, old);
        DeleteObject(bitmap);
        DeleteDC(dc);
        pixels
    }
}
