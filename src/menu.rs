//! Classic context menus grow out of the pointer and fade away again.
//! Menus drawn by XAML or by the apps themselves (Explorer on Windows 11, browsers) are left alone.
//! A menu is small and must be quick, so its picture is scaled on the CPU onto a plain layered
//! window instead of going through Direct3D.
use std::cell::RefCell;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::time::Instant;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::DwmFlush;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::{anim, capture, lift, log, taskbar, wide};

/// The class Windows gives its own popup menus.
const CLASS: &str = "#32768";
/// Menus come quicker and travel less than windows.
const SCALE: f32 = 0.92;
const IN_MS: f32 = 120.0;
const OUT_MS: f32 = 90.0;
/// Corner rounding of a Windows 11 menu at 100% scaling.
const CORNER: f32 = 8.0;
/// How often an open menu is photographed, so it fades out looking as it last did.
const REFRESH_MS: u32 = 100;

thread_local! {
    /// The pictures of the menus on screen: a menu and its submenus.
    static OPEN: RefCell<Vec<Ghost>> = const { RefCell::new(Vec::new()) };
}

/// A menu's picture and the window of ours that shows it. While the menu is open that window lies
/// right underneath, so the picture is already on screen the moment the menu vanishes.
struct Ghost {
    menu: HWND,
    win: HWND,
    at: RECT,
    radius: f32,
    pivot: (f32, f32),
    pixels: Vec<u32>,
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u32,
}

impl Ghost {
    fn size(&self) -> (i32, i32) {
        (self.at.right - self.at.left, self.at.bottom - self.at.top)
    }

    unsafe fn new(menu: HWND, at: RECT, radius: f32) -> Option<Ghost> {
        let (w, h) = (at.right - at.left, at.bottom - at.top);
        unsafe {
            let pixels = photograph(menu, at, radius)?;
            let mut cursor: POINT = zeroed();
            GetCursorPos(&mut cursor);
            // The menu grows from the pointer, or from its own corner nearest to it.
            let pivot = ((cursor.x.clamp(at.left, at.right) - at.left) as f32, (cursor.y.clamp(at.top, at.bottom) - at.top) as f32);
            let win = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                wide("STATIC").as_ptr(), null(), WS_POPUP, at.left, at.top, w, h,
                null_mut(), null_mut(), null_mut(), null(),
            );
            if win.is_null() {
                return None;
            }
            let info = top_down(w, h);
            let mut bits = null_mut();
            let dc = CreateCompatibleDC(null_mut());
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            let old = if bitmap.is_null() { null_mut() } else { SelectObject(dc, bitmap) };
            let ghost = Ghost { menu, win, at, radius, pivot, pixels, dc, bitmap, old, bits: bits.cast() };
            if ghost.bitmap.is_null() {
                return None;
            }
            ghost.draw(1.0, 0.0);
            SetWindowPos(win, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
            Some(ghost)
        }
    }

    /// Shows the picture at `scale` about the pivot with the given opacity.
    unsafe fn draw(&self, scale: f32, opacity: f32) {
        let (w, h) = self.size();
        unsafe {
            let out = std::slice::from_raw_parts_mut(self.bits, (w * h) as usize);
            scaled(&self.pixels, (w, h), self.pivot, scale, out);
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: (opacity.clamp(0.0, 1.0) * 255.0) as u8,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let (size, origin) = (SIZE { cx: w, cy: h }, POINT { x: 0, y: 0 });
            UpdateLayeredWindow(self.win, null_mut(), null(), &size, self.dc, &origin, 0, &blend, ULW_ALPHA);
        }
    }

    unsafe fn lie_under(&self) {
        unsafe {
            // Asking for our window to go below another process's menu is ignored, so raise the menu.
            SetWindowPos(self.menu, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }

    /// Calls `frame` once per screen refresh with progress from 0 to 1.
    unsafe fn play(&self, millis: f32, frame: impl Fn(&Ghost, f32)) {
        let start = Instant::now();
        loop {
            let t = (start.elapsed().as_secs_f32() * 1000.0 / millis).min(1.0);
            frame(self, t);
            unsafe { DwmFlush() };
            if t >= 1.0 {
                break;
            }
        }
    }
}

impl Drop for Ghost {
    fn drop(&mut self) {
        unsafe {
            if !self.old.is_null() {
                SelectObject(self.dc, self.old);
            }
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
            DestroyWindow(self.win);
        }
    }
}

fn top_down(w: i32, h: i32) -> BITMAPINFO {
    let mut info: BITMAPINFO = unsafe { zeroed() };
    info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    info.bmiHeader.biWidth = w;
    info.bmiHeader.biHeight = -h;
    info.bmiHeader.biPlanes = 1;
    info.bmiHeader.biBitCount = 32;
    info
}

/// The menu as premultiplied pixels with its corners rounded off.
unsafe fn photograph(menu: HWND, at: RECT, radius: f32) -> Option<Vec<u32>> {
    let (w, h) = (at.right - at.left, at.bottom - at.top);
    unsafe {
        // Menus are drawn with GDI, so the quick kind of PrintWindow is enough.
        let bitmap = capture(menu, at, 0)?;
        let mut pixels = vec![0u32; (w * h) as usize];
        let mut info = top_down(w, h);
        let screen = GetDC(null_mut());
        let lines = GetDIBits(screen, bitmap, 0, h as u32, pixels.as_mut_ptr().cast(), &mut info, DIB_RGB_COLORS);
        ReleaseDC(null_mut(), screen);
        DeleteObject(bitmap);
        // All black means the menu has not painted yet.
        if lines != h || pixels.iter().all(|p| p & 0x00FF_FFFF == 0) {
            return None;
        }
        round_corners(&mut pixels, (w, h), radius);
        Some(pixels)
    }
}

fn round_corners(pixels: &mut [u32], (w, h): (i32, i32), radius: f32) {
    let half = (w as f32 / 2.0, h as f32 / 2.0);
    for (i, pixel) in pixels.iter_mut().enumerate() {
        let (x, y) = ((i as i32 % w) as f32 + 0.5 - half.0, (i as i32 / w) as f32 + 0.5 - half.1);
        let alpha = (0.5 - lift::distance(x, y, half, radius)).clamp(0.0, 1.0);
        let channel = |shift: u32| (((*pixel >> shift) & 0xFF) as f32 * alpha) as u32;
        *pixel = ((alpha * 255.0) as u32) << 24 | channel(16) << 16 | channel(8) << 8 | channel(0);
    }
}

/// Draws `source` shrunk about `pivot` into `out` of the same size, smoothly sampled.
fn scaled(source: &[u32], (w, h): (i32, i32), pivot: (f32, f32), scale: f32, out: &mut [u32]) {
    if scale >= 1.0 {
        out.copy_from_slice(source);
        return;
    }
    let at = |x: i32, y: i32| {
        if x < 0 || y < 0 || x >= w || y >= h { 0 } else { source[(y * w + x) as usize] }
    };
    // Weights out of 256, so the four channels mix with integers.
    let mix = |a: u32, b: u32, f: u32| {
        let low = ((a & 0x00FF_00FF) * (256 - f) + (b & 0x00FF_00FF) * f) >> 8 & 0x00FF_00FF;
        let high = (((a >> 8) & 0x00FF_00FF) * (256 - f) + ((b >> 8) & 0x00FF_00FF) * f) & 0xFF00_FF00;
        low | high
    };
    for y in 0..h {
        let sy = pivot.1 + (y as f32 + 0.5 - pivot.1) / scale - 0.5;
        let (y0, fy) = (sy.floor() as i32, ((sy - sy.floor()) * 256.0) as u32);
        for x in 0..w {
            let sx = pivot.0 + (x as f32 + 0.5 - pivot.0) / scale - 0.5;
            let (x0, fx) = (sx.floor() as i32, ((sx - sx.floor()) * 256.0) as u32);
            let top = mix(at(x0, y0), at(x0 + 1, y0), fx);
            let bottom = mix(at(x0, y0 + 1), at(x0 + 1, y0 + 1), fx);
            out[(y * w + x) as usize] = mix(top, bottom, fy);
        }
    }
}

unsafe fn is_menu(h: HWND) -> bool {
    let mut class = [0u16; 16];
    let n = unsafe { GetClassNameW(h, class.as_mut_ptr(), 16) }.max(0) as usize;
    String::from_utf16_lossy(&class[..n]) == CLASS
}

fn ease_out(t: f32) -> f32 {
    1.0 - (1.0 - t).powi(3)
}

unsafe fn appear(h: HWND) {
    unsafe {
        // Refused for menus of elevated programs: those are left as they are.
        if !anim::is_hidden(h) && !anim::veil(h, 1) {
            return;
        }
        let mut at: RECT = zeroed();
        let monitor = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST);
        // Nothing is drawn over the taskbar, so a menu reaching onto it just appears.
        if GetWindowRect(h, &mut at) != 0 && at.right > at.left && at.bottom > at.top && !taskbar::touches(at, monitor) {
            let (mut dpi, mut dpi_y) = (96, 96);
            GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
            // It may not have painted yet: give it a few tries.
            for _ in 0..5 {
                if let Some(ghost) = Ghost::new(h, at, CORNER * dpi as f32 / 96.0) {
                    log("menu-open", h);
                    ghost.play(IN_MS, |ghost, t| {
                        let e = ease_out(t);
                        ghost.draw(SCALE + (1.0 - SCALE) * e, e);
                    });
                    anim::show(h);
                    DwmFlush();
                    ghost.lie_under();
                    OPEN.with_borrow_mut(|open| {
                        open.retain(|g| g.menu != h);
                        open.push(ghost);
                    });
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(8));
            }
        }
        // Whatever happened, it must not stay invisible.
        anim::show(h);
    }
}

unsafe fn disappear(h: HWND) {
    let Some(ghost) = OPEN.with_borrow_mut(|open| open.iter().position(|g| g.menu == h).map(|i| open.remove(i))) else {
        return;
    };
    unsafe {
        // Another menu taking its place must not be held back.
        let next = FindWindowW(wide(CLASS).as_ptr(), null());
        if !next.is_null() && next != h && IsWindowVisible(next) != 0 {
            return;
        }
        log("menu-close", h);
        ghost.play(OUT_MS, |ghost, t| ghost.draw(1.0 - (1.0 - SCALE) * 0.5 * t, 1.0 - t));
    }
}

unsafe extern "system" fn on_event(_: HWINEVENTHOOK, event: u32, h: HWND, object: i32, child: i32, _: u32, _: u32) {
    if object != OBJID_WINDOW || child != 0 || h.is_null() {
        return;
    }
    // A closed menu may already be destroyed and have no class left to read, so closing goes by
    // the list of menus we know.
    unsafe {
        match event {
            // All but invisible until it can be animated, yet still taking clicks.
            EVENT_OBJECT_CREATE if is_menu(h) => {
                anim::veil(h, 1);
            }
            EVENT_OBJECT_SHOW if is_menu(h) => appear(h),
            EVENT_OBJECT_HIDE | EVENT_OBJECT_DESTROY => {
                disappear(h);
                // Windows may reuse this window for the next menu.
                if event == EVENT_OBJECT_HIDE && is_menu(h) {
                    anim::veil(h, 1);
                }
            }
            _ => {}
        }
    }
}

unsafe fn refresh() {
    // A missed closing event must not leave a picture on the screen.
    let gone: Vec<HWND> = OPEN.with_borrow(|open| open.iter().map(|g| g.menu).filter(|&menu| unsafe { IsWindowVisible(menu) } == 0).collect());
    for menu in gone {
        unsafe { disappear(menu) };
    }
    OPEN.with_borrow_mut(|open| {
        for ghost in open {
            if let Some(pixels) = unsafe { photograph(ghost.menu, ghost.at, ghost.radius) } {
                ghost.pixels = pixels;
                unsafe { ghost.draw(1.0, 1.0) };
            }
        }
    });
}

/// Watches menus on a thread of its own, so other animations never delay one.
pub fn watch() {
    std::thread::spawn(|| unsafe {
        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        if SetWinEventHook(EVENT_OBJECT_CREATE, EVENT_OBJECT_HIDE, null_mut(), Some(on_event), 0, 0, flags).is_null()
            || SetTimer(null_mut(), 0, REFRESH_MS, None) == 0
        {
            eprintln!("cannot watch menus");
            return;
        }
        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            if msg.message == WM_TIMER {
                refresh();
            } else {
                DispatchMessageW(&msg);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corners_are_cut_and_the_middle_is_kept() {
        let mut px = vec![0x0040_8000u32; 100 * 60];
        round_corners(&mut px, (100, 60), 8.0);
        assert_eq!(px[0] >> 24, 0);
        assert_eq!(px[30 * 100 + 50], 0xFF40_8000);
    }

    #[test]
    fn shrinking_stays_around_the_pivot() {
        let solid = vec![0xFFFF_FFFFu32; 100 * 100];
        let mut out = vec![0; 100 * 100];
        scaled(&solid, (100, 100), (0.0, 0.0), 0.5, &mut out);
        assert_eq!(out[25 * 100 + 25], 0xFFFF_FFFF);
        assert_eq!(out[75 * 100 + 75], 0);
        scaled(&solid, (100, 100), (0.0, 0.0), 1.0, &mut out);
        assert_eq!(out, solid);
    }
}
