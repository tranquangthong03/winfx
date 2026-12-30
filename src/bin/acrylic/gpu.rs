//! The few Direct3D things every pass needs, on top of winfx's device and shader compiler.
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{PCSTR, Result, s};

use crate::render::{bytes, compile, create_device};

const SHADERS: &str = include_str!("shaders.hlsl");

pub struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    sampler: ID3D11SamplerState,
}

/// A texture that one pass draws and the next one reads.
pub struct Target {
    pub view: ID3D11ShaderResourceView,
    pub target: ID3D11RenderTargetView,
    pub width: i32,
    pub height: i32,
}

impl Gpu {
    pub fn new() -> Result<Self> {
        let (device, context) = create_device()?;
        unsafe {
            let code = compile(SHADERS, s!("vs"), s!("vs_4_0"))?;
            let mut vs = None;
            device.CreateVertexShader(bytes(&code), None, Some(&mut vs))?;
            let mut sampler = None;
            device.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                },
                Some(&mut sampler),
            )?;
            Ok(Gpu { device, context, vs: vs.unwrap(), sampler: sampler.unwrap() })
        }
    }

    pub fn pixel_shader(&self, entry: PCSTR) -> Result<ID3D11PixelShader> {
        unsafe {
            let code = compile(SHADERS, entry, s!("ps_4_0"))?;
            let mut shader = None;
            self.device.CreatePixelShader(bytes(&code), None, Some(&mut shader))?;
            Ok(shader.unwrap())
        }
    }

    pub fn constants(&self, size: usize) -> Result<ID3D11Buffer> {
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: size.next_multiple_of(16) as u32,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let mut buffer = None;
        unsafe { self.device.CreateBuffer(&desc, None, Some(&mut buffer))? };
        Ok(buffer.unwrap())
    }

    pub fn texture(&self, width: i32, height: i32, bind: u32) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width as u32,
            Height: height as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BindFlags: bind,
            ..Default::default()
        };
        let mut texture = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut texture))? };
        Ok(texture.unwrap())
    }

    pub fn target(&self, width: i32, height: i32) -> Result<Target> {
        let texture = self.texture(width, height, (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32)?;
        let (mut view, mut target) = (None, None);
        unsafe {
            self.device.CreateShaderResourceView(&texture, None, Some(&mut view))?;
            self.device.CreateRenderTargetView(&texture, None, Some(&mut target))?;
        }
        Ok(Target { view: view.unwrap(), target: target.unwrap(), width, height })
    }

    /// Fills `target` by running `shader` over every pixel.
    pub fn pass<T>(&self, target: &Target, shader: &ID3D11PixelShader, buffer: &ID3D11Buffer, constants: &T, input: &ID3D11ShaderResourceView) {
        self.draw(&target.target, (target.width, target.height), shader, 0, buffer, constants, &[Some(input.clone())]);
    }

    /// `constants` must be at least as large as `buffer`, which is a multiple of 16 bytes.
    #[allow(clippy::too_many_arguments)]
    pub fn draw<T>(
        &self,
        target: &ID3D11RenderTargetView,
        size: (i32, i32),
        shader: &ID3D11PixelShader,
        slot: u32,
        buffer: &ID3D11Buffer,
        constants: &T,
        inputs: &[Option<ID3D11ShaderResourceView>],
    ) {
        let context = &self.context;
        unsafe {
            context.UpdateSubresource(buffer, 0, None, (constants as *const T).cast(), 0, 0);
            // A texture cannot be read while still bound for drawing, and the other way round.
            context.PSSetShaderResources(0, Some(&[None, None]));
            context.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
            context.RSSetViewports(Some(&[D3D11_VIEWPORT { Width: size.0 as f32, Height: size.1 as f32, MaxDepth: 1.0, ..Default::default() }]));
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vs, None);
            context.PSSetShader(shader, None);
            context.PSSetConstantBuffers(slot, Some(&[Some(buffer.clone())]));
            context.PSSetShaderResources(0, Some(inputs));
            context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            context.Draw(3, 0);
        }
    }
}
