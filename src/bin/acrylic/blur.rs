//! Multi-resolution Gaussian blur: halve until the kernel is small, then blur in two directions.
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::core::{Result, s};

use crate::gpu::{Gpu, Target};

/// Largest sigma blurred directly; a wider blur is done on a smaller picture.
const DIRECT: f32 = 5.0;
const MAX_LEVEL: u32 = 5;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Constants {
    origin: [f32; 2],
    source_size: [f32; 2],
    low: [f32; 2],
    high: [f32; 2],
    axis: [f32; 2],
    scale: f32,
    sigma: f32,
}

pub struct Blur {
    down: ID3D11PixelShader,
    blur: ID3D11PixelShader,
    constants: ID3D11Buffer,
    levels: Vec<Target>,
    scratch: Option<Target>,
    size: (i32, i32),
    level: u32,
}

pub struct Blurred<'a> {
    pub view: &'a ID3D11ShaderResourceView,
    /// Screen pixels the texture covers, from the top left of the blurred area.
    pub covers: (f32, f32),
}

/// How many halvings keep the remaining sigma small.
pub fn level_for(sigma: f32) -> u32 {
    let mut level = 0;
    while sigma / (1 << level) as f32 > DIRECT && level < MAX_LEVEL {
        level += 1;
    }
    level
}

impl Blur {
    pub fn new(gpu: &Gpu) -> Result<Self> {
        Ok(Blur {
            down: gpu.pixel_shader(s!("down"))?,
            blur: gpu.pixel_shader(s!("blur"))?,
            constants: gpu.constants(size_of::<Constants>())?,
            levels: Vec::new(),
            scratch: None,
            size: (0, 0),
            level: 0,
        })
    }

    /// Blurs `area` of `source`. No pixel outside `area` is read.
    pub fn run(&mut self, gpu: &Gpu, source: &ID3D11ShaderResourceView, source_size: (i32, i32), area: RECT, sigma: f32) -> Result<Blurred<'_>> {
        let size = (area.right - area.left, area.bottom - area.top);
        let level = level_for(sigma);
        if size != self.size || level != self.level || self.levels.is_empty() {
            self.levels.clear();
            // Level 0 is only a full-size copy, needed only when not downsampling at all.
            for i in level.min(1)..=level {
                self.levels.push(gpu.target(shrink(size.0, i), shrink(size.1, i))?);
            }
            let last = self.levels.last().unwrap();
            self.scratch = Some(gpu.target(last.width, last.height)?);
            (self.size, self.level) = (size, level);
        }
        let mut c = Constants {
            origin: [area.left as f32, area.top as f32],
            source_size: [source_size.0 as f32, source_size.1 as f32],
            low: [area.left as f32, area.top as f32],
            high: [area.right as f32, area.bottom as f32],
            scale: if level == 0 { 1.0 } else { 2.0 },
            ..Default::default()
        };
        let mut input = source;
        for target in &self.levels {
            gpu.pass(target, &self.down, &self.constants, &c, input);
            input = &target.view;
            (c.origin, c.low, c.scale) = ([0.0; 2], [0.0; 2], 2.0);
            c.source_size = [target.width as f32, target.height as f32];
            c.high = c.source_size;
        }
        let small = sigma / (1 << level) as f32;
        let last = self.levels.last().unwrap();
        if small > 0.25 {
            let scratch = self.scratch.as_ref().unwrap();
            (c.sigma, c.axis) = (small, [1.0, 0.0]);
            gpu.pass(scratch, &self.blur, &self.constants, &c, &last.view);
            c.axis = [0.0, 1.0];
            gpu.pass(last, &self.blur, &self.constants, &c, &scratch.view);
        }
        let covers = ((last.width << level) as f32, (last.height << level) as f32);
        Ok(Blurred { view: &last.view, covers })
    }
}

fn shrink(length: i32, level: u32) -> i32 {
    ((length + (1 << level) - 1) >> level).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_blurs_run_on_smaller_pictures() {
        assert_eq!(level_for(0.0), 0);
        assert_eq!(level_for(5.0), 0);
        assert_eq!(level_for(5.1), 1);
        assert_eq!(level_for(40.0), 3);
        assert_eq!(level_for(10_000.0), MAX_LEVEL);
        assert_eq!(shrink(801, 3), 101);
    }
}
