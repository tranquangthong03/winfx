//! Window lift: a soft shadow that rises under a window while it is dragged.
//! The window itself is never touched; the shadow is our own click-through window just below it.
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::time::Instant;
use windows_sys::Win32::Foundation::{HWND, POINT, RECT, SIZE};
use windows_sys::Win32::Graphics::Dwm::DwmFlush;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::{frame, wide};

const RISE_MS: f32 = 150.0;
const FALL_MS: f32 = 120.0;
/// Sizes in pixels at 100% scaling: how far the shadow reaches, how far it drops, the window corner.
const BLUR: f32 = 44.0;
const DROP: f32 = 14.0;
const CORNER: f32 = 8.0;
/// Darkest point of the shadow, on top of the one Windows already draws.
const DARKNESS: f32 = 0.24;

/// Changes whenever a drag starts or ends, telling the previous follower to leave.
static DRAG: AtomicU32 = AtomicU32::new(0);
static DRAGGING: AtomicBool = AtomicBool::new(false);

/// True while a window is being dragged.
pub fn active() -> bool {
    DRAGGING.load(Relaxed)
}

/// A window entered the move or resize loop.
pub unsafe fn start(h: HWND) {
    // A shadow under a topmost window could end up above the taskbar.
    if unsafe { GetWindowLongW(h, GWL_EXSTYLE) } as u32 & WS_EX_TOPMOST != 0 {
        return;
    }
    DRAGGING.store(true, Relaxed);
    let drag = DRAG.fetch_add(1, Relaxed).wrapping_add(1);
    let window = h as isize;
    // Its own thread, so it keeps up even while another animation is playing.
    std::thread::spawn(move || unsafe { follow(window as *mut c_void, drag) });
}

pub fn stop() {
    DRAGGING.store(false, Relaxed);
    DRAG.fetch_add(1, Relaxed);
}

/// Opacity of the shadow around a pixel: `outside` is the distance from the dropped outline.
fn shade(outside: f32, blur: f32) -> f32 {
    let t = (1.0 - outside.max(0.0) / blur).clamp(0.0, 1.0);
    DARKNESS * t * t
}

/// Signed distance to a rounded rectangle of half size `half` centered on the origin.
pub fn distance(x: f32, y: f32, half: (f32, f32), radius: f32) -> f32 {
    let (qx, qy) = (x.abs() - half.0 + radius, y.abs() - half.1 + radius);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - radius
}

/// Premultiplied black pixels for the shadow of a `w` x `h` window with `margin` around it.
/// Nothing is painted where the window itself is.
fn pixels(w: i32, h: i32, margin: i32, scale: f32) -> Vec<u32> {
    let (blur, drop, radius) = (BLUR * scale, DROP * scale, CORNER * scale);
    let half = (w as f32 / 2.0, h as f32 / 2.0);
    let (full_w, full_h) = (w + 2 * margin, h + 2 * margin);
    let mut out = vec![0u32; (full_w * full_h) as usize];
    let edge = radius.ceil() as i32;
    for y in 0..full_h {
        let cy = (y - margin) as f32 + 0.5 - half.1;
        // Rows through the middle of the window only need their two ends.
        let middle = y >= margin + edge && y < margin + h - edge;
        for x in 0..full_w {
            if middle && x >= margin && x < margin + w {
                continue;
            }
            let cx = (x - margin) as f32 + 0.5 - half.0;
            let uncovered = distance(cx, cy, half, radius).clamp(0.0, 1.0);
            let alpha = shade(distance(cx, cy - drop, half, radius), blur) * uncovered;
            out[(y * full_w + x) as usize] = ((alpha * 255.0) as u32) << 24;
        }
    }
    out
}

struct Shadow {
    win: HWND,
    margin: i32,
}

impl Shadow {
    unsafe fn new(at: RECT, scale: f32) -> Option<Shadow> {
        let (w, h) = (at.right - at.left, at.bottom - at.top);
        let margin = ((BLUR + DROP) * scale).ceil() as i32;
        let size = SIZE { cx: w + 2 * margin, cy: h + 2 * margin };
        let painted = pixels(w, h, margin, scale);
        unsafe {
            let win = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                wide("STATIC").as_ptr(), null(), WS_POPUP,
                at.left - margin, at.top - margin, size.cx, size.cy,
                null_mut(), null_mut(), null_mut(), null(),
            );
            if win.is_null() {
                return None;
            }
            let shadow = Shadow { win, margin };
            let mut info: BITMAPINFO = zeroed();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size.cx,
                biHeight: -size.cy,
                biPlanes: 1,
                biBitCount: 32,
                ..zeroed()
            };
            let mut bits = null_mut();
            let dc = CreateCompatibleDC(null_mut());
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            let mut ok = false;
            if !bitmap.is_null() {
                std::ptr::copy_nonoverlapping(painted.as_ptr(), bits.cast::<u32>(), painted.len());
                let old = SelectObject(dc, bitmap);
                let origin = POINT { x: 0, y: 0 };
                let blend = blend(0.0);
                ok = UpdateLayeredWindow(win, null_mut(), null(), &size, dc, &origin, 0, &blend, ULW_ALPHA) != 0;
                SelectObject(dc, old);
                DeleteObject(bitmap);
            }
            DeleteDC(dc);
            ok.then_some(shadow)
        }
    }

    /// Puts the shadow directly under `window`, which now sits at `at`.
    unsafe fn place(&self, window: HWND, at: RECT, strength: f32) {
        unsafe {
            UpdateLayeredWindow(self.win, null_mut(), null(), null(), null_mut(), null(), 0, &blend(strength), ULW_ALPHA);
            SetWindowPos(
                self.win, window, at.left - self.margin, at.top - self.margin, 0, 0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }
}

impl Drop for Shadow {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.win);
        }
    }
}

fn blend(strength: f32) -> BLENDFUNCTION {
    let alpha = (strength.clamp(0.0, 1.0) * 255.0) as u8;
    BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: alpha, AlphaFormat: AC_SRC_ALPHA as u8 }
}

/// Waits for the next screen refresh and answers messages sent to our windows.
unsafe fn next_frame() {
    unsafe {
        let mut msg: MSG = zeroed();
        while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
            DispatchMessageW(&msg);
        }
        if DwmFlush() != 0 {
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
    }
}

unsafe fn still_moving(h: HWND) -> bool {
    unsafe {
        let mut info: GUITHREADINFO = zeroed();
        info.cbSize = size_of::<GUITHREADINFO>() as u32;
        IsWindow(h) != 0
            && IsIconic(h) == 0
            && GetGUIThreadInfo(GetWindowThreadProcessId(h, null_mut()), &mut info) != 0
            && info.flags & GUI_INMOVESIZE != 0
    }
}

unsafe fn follow(h: HWND, drag: u32) {
    unsafe {
        let (mut dpi, mut dpi_y) = (96, 96);
        GetDpiForMonitor(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST), MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
        let scale = dpi as f32 / 96.0;
        let size = |r: RECT| (r.right - r.left, r.bottom - r.top);
        let mut last = frame(h);
        let mut lifted: Option<(Shadow, Instant)> = None;
        let mut strength = 0.0;
        while DRAG.load(Relaxed) == drag && still_moving(h) {
            next_frame();
            let now = frame(h);
            // Only a real move lifts: a click on the title bar or a resize does not.
            if size(now) != size(last) {
                lifted = None;
            } else if lifted.is_none() && (now.left, now.top) != (last.left, last.top) {
                lifted = Shadow::new(now, scale).map(|shadow| (shadow, Instant::now()));
            }
            if let Some((shadow, since)) = &lifted {
                let t = (since.elapsed().as_secs_f32() * 1000.0 / RISE_MS).min(1.0);
                strength = 1.0 - (1.0 - t) * (1.0 - t);
                shadow.place(h, now, strength);
            }
            last = now;
        }
        if let Some((shadow, _)) = lifted {
            let since = Instant::now();
            loop {
                let t = (since.elapsed().as_secs_f32() * 1000.0 / FALL_MS).min(1.0);
                if t >= 1.0 || IsWindowVisible(h) == 0 || IsIconic(h) != 0 {
                    break;
                }
                shadow.place(h, frame(h), strength * (1.0 - t));
                next_frame();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shadow_surrounds_the_window_without_covering_it() {
        let (w, h, margin) = (300, 200, 58);
        let px = pixels(w, h, margin, 1.0);
        let alpha = |x: i32, y: i32| px[(y * (w + 2 * margin) + x) as usize] >> 24;
        assert_eq!(alpha(margin + w / 2, margin + h / 2), 0);
        assert_eq!(alpha(margin + 2, margin + h / 2), 0);
        assert_eq!(alpha(0, 0), 0);
        // Heavier below than above: the light comes from the top.
        assert!(alpha(margin + w / 2, margin + h + 4) > alpha(margin + w / 2, margin - 5));
        assert!(alpha(margin - 1, margin + h / 2) > alpha(margin - 30, margin + h / 2));
    }
}
