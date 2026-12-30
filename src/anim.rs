//! The open, close and genie animations: where the mesh is at each moment, and the window that shows it.
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmFlush, DwmSetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::render::{Row, Scene};
use crate::{taskbar, wide};

/// macOS grows a new window from slightly smaller, and shrinks a closing one.
const OPEN_SCALE: f32 = 0.6;
const OPEN_MS: u32 = 320;
const CLOSE_SCALE: f32 = 0.65;
const CLOSE_MS: u32 = 260;

const MINIMIZE_MS: u32 = 480;
const RESTORE_MS: u32 = 420;
/// Lines in the genie mesh. The funnel is straight between two lines, so more means a rounder curve.
const ROWS: usize = 128;
/// Width of the funnel's mouth, about one taskbar icon.
const MOUTH: i32 = 48;

/// A saved image of a window and where it was.
#[derive(Clone, Copy)]
pub struct Picture {
    pub bitmap: HBITMAP,
    /// The visible frame on screen; the bitmap has exactly this size.
    pub at: RECT,
    /// Corner rounding Windows was drawing on it.
    pub radius: f32,
}

/// S-curve from 0 at `from` to 1 at `to`.
fn smooth(from: f32, to: f32, x: f32) -> f32 {
    let t = ((x - from) / (to - from).max(1.0e-3)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Quart ease-out: quick start, long soft landing.
fn ease_out(t: f32) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(4)
}

/// The whole picture in `at`, scaled about its center.
fn zoom_rows(at: RECT, scale: f32) -> [Row; 2] {
    let (cx, cy) = ((at.left + at.right) as f32 / 2.0, (at.top + at.bottom) as f32 / 2.0);
    let (hw, hh) = ((at.right - at.left) as f32 / 2.0 * scale, (at.bottom - at.top) as f32 / 2.0 * scale);
    let row = |y, v| Row { left: cx - hw, right: cx + hw, y, v };
    [row(cy - hh, 0.0), row(cy + hh, 1.0)]
}

/// The genie at progress `p`: 0 is the window in place, 1 is swallowed by the dock.
fn genie_rows(win: RECT, dock: POINT, p: f32) -> [Row; ROWS + 1] {
    let mix = |a: i32, b: i32, t: f32| a as f32 + (b - a) as f32 * t;
    // The sides bend first, then the whole window slides down the funnel.
    let bend = smooth(0.0, 0.45, p);
    let slide = smooth(0.2, 1.0, p);
    let top = mix(win.top, dock.y, slide);
    let bottom = mix(win.bottom, dock.y, bend);
    std::array::from_fn(|i| {
        let v = i as f32 / ROWS as f32;
        let y = top + (bottom - top) * v;
        let pinch = bend * smooth(win.top as f32, dock.y as f32, y);
        Row { left: mix(win.left, dock.x - MOUTH / 2, pinch), right: mix(win.right, dock.x + MOUTH / 2, pinch), y, v }
    })
}

/// Shows one of our surfaces just below the taskbar, so the taskbar always paints over it.
unsafe fn show_under_taskbar(win: HWND) {
    unsafe {
        let bar = taskbar::lowest(MonitorFromWindow(win, MONITOR_DEFAULTTONEAREST));
        let after = if bar.is_null() { HWND_TOPMOST } else { bar };
        SetWindowPos(win, after, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
    }
}

fn trace(what: &str) {
    if std::env::var_os("WINFX_LOG").is_some() {
        eprintln!("play: {what}");
    }
}

/// Hides one of our own windows from the screen while DWM keeps its content ready.
pub unsafe fn cloak(win: HWND, on: bool) {
    let value = i32::from(on);
    unsafe {
        DwmSetWindowAttribute(win, DWMWA_CLOAK as u32, (&raw const value).cast(), 4);
    }
}

/// A hidden window of ours with a picture loaded, ready to be shown and animated.
pub struct Stage {
    host: HWND,
    scene: Option<Scene>,
    at: RECT,
    area: RECT,
    starts_at_rest: bool,
}

impl Stage {
    /// `area` is the part of the screen the animation may draw on.
    pub unsafe fn new(picture: Picture, area: RECT) -> Option<Stage> {
        let size = (picture.at.right - picture.at.left, picture.at.bottom - picture.at.top);
        let class = wide("STATIC");
        unsafe {
            let host = CreateWindowExW(
                WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class.as_ptr(), null(), WS_POPUP,
                area.left, area.top, area.right - area.left, area.bottom - area.top,
                null_mut(), null_mut(), null_mut(), null(),
            );
            if host.is_null() {
                return None;
            }
            SetLayeredWindowAttributes(host, 0, 255, LWA_ALPHA);
            let mut stage = Stage { host, scene: None, at: picture.at, area, starts_at_rest: false };
            let rect = windows::Win32::Foundation::RECT { left: area.left, top: area.top, right: area.right, bottom: area.bottom };
            let bitmap = windows::Win32::Graphics::Gdi::HBITMAP(picture.bitmap);
            match Scene::new(windows::Win32::Foundation::HWND(host), rect, bitmap, size, picture.radius) {
                Ok(scene) => stage.scene = Some(scene),
                Err(error) => {
                    eprintln!("cannot draw: {error}");
                    return None;
                }
            }
            // Shown but cloaked: uncloaking later costs nothing, showing a new window costs a frame.
            cloak(host, true);
            show_under_taskbar(host);
            stage.rest();
            Some(stage)
        }
    }

    /// Draws the window exactly where it is, so showing the stage changes nothing on screen.
    unsafe fn rest(&self) {
        if let Some(scene) = &self.scene {
            let _ = unsafe { scene.draw(&zoom_rows(self.at, 1.0), 1.0) };
        }
    }

    /// Our window: uncloaking it shows the picture.
    pub fn host(&self) -> HWND {
        self.host
    }

    /// True if this stage already fits a window at `at` drawing on `area`.
    pub fn fits(&self, at: RECT, area: RECT) -> bool {
        let edges = |r: RECT| (r.left, r.top, r.right, r.bottom);
        edges(self.at) == edges(at) && edges(self.area) == edges(area)
    }

    /// Loads a newer picture. The caller has checked [`Stage::fits`].
    pub unsafe fn refresh(&mut self, picture: Picture) -> bool {
        let Some(scene) = &mut self.scene else { return false };
        let bitmap = windows::Win32::Graphics::Gdi::HBITMAP(picture.bitmap);
        unsafe {
            if scene.update(bitmap).is_err() {
                return false;
            }
            self.rest();
        }
        true
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        // The swap chain goes before the window it draws on.
        self.scene = None;
        unsafe {
            DestroyWindow(self.host);
        }
    }
}

/// Plays `frame` over `millis`. `ready` runs once the first frame is up, `done` while the last one
/// is still showing.
unsafe fn play(stage: Stage, millis: u32, frame: impl Fn(&Scene, f32), done: impl FnOnce()) {
    let Some(scene) = &stage.scene else { return };
    unsafe {
        frame(scene, 0.0);
        // Unless the first frame is what the stage already holds (the window at rest, as a
        // minimize starts), let it reach the screen first or the old content flashes.
        if !stage.starts_at_rest {
            DwmFlush();
        }
        show_under_taskbar(stage.host);
        cloak(stage.host, false);
        DwmFlush();
        trace("shown");
        let start = std::time::Instant::now();
        let mut frames = 0;
        loop {
            let t = (start.elapsed().as_secs_f32() * 1000.0 / millis as f32).min(1.0);
            frame(scene, t);
            frames += 1;
            if t >= 1.0 {
                break;
            }
        }
        trace(&format!("{frames} frames in {:?}", start.elapsed()));
        DwmFlush();
        done();
    }
}

/// Marks windows we made transparent, so they can be recovered even by a later run.
const HIDDEN: &str = "winfx_hidden";

/// Makes a window fully transparent until [`show`]. False if it manages its own
/// transparency or cannot be changed (elevated).
pub unsafe fn hide(target: HWND) -> bool {
    unsafe { veil(target, 0) }
}

/// Like [`hide`] with a chosen opacity: at 1 the window looks gone but still takes clicks.
pub unsafe fn veil(target: HWND, alpha: u8) -> bool {
    unsafe {
        let ex = GetWindowLongW(target, GWL_EXSTYLE);
        if ex as u32 & WS_EX_LAYERED != 0 || SetPropW(target, wide(HIDDEN).as_ptr(), 1 as _) == 0 {
            return false;
        }
        SetWindowLongW(target, GWL_EXSTYLE, ex | WS_EX_LAYERED as i32);
        if SetLayeredWindowAttributes(target, 0, alpha, LWA_ALPHA) == 0 {
            show(target);
            return false;
        }
        true
    }
}

/// Whether [`hide`] is still in effect on a window: an app can undo it by resetting its styles.
pub unsafe fn is_hidden(target: HWND) -> bool {
    unsafe {
        !GetPropW(target, wide(HIDDEN).as_ptr()).is_null() && GetWindowLongW(target, GWL_EXSTYLE) as u32 & WS_EX_LAYERED != 0
    }
}

unsafe extern "system" fn find_stuck(h: HWND, found: LPARAM) -> windows_sys::core::BOOL {
    unsafe {
        if is_hidden(h) && IsWindowVisible(h) != 0 && IsIconic(h) == 0 {
            (*(found as *mut Vec<HWND>)).push(h);
        }
    }
    1
}

/// Windows that are on screen yet still hidden by us.
pub unsafe fn stuck() -> Vec<HWND> {
    let mut found: Vec<HWND> = Vec::new();
    unsafe {
        EnumWindows(Some(find_stuck), (&raw mut found) as LPARAM);
    }
    found
}

/// Undoes [`hide`]; does nothing to windows we did not hide.
pub unsafe fn show(target: HWND) {
    let name = wide(HIDDEN);
    unsafe {
        if GetPropW(target, name.as_ptr()).is_null() {
            return;
        }
        let ex = GetWindowLongW(target, GWL_EXSTYLE);
        SetLayeredWindowAttributes(target, 0, 255, LWA_ALPHA);
        SetWindowLongW(target, GWL_EXSTYLE, ex & !(WS_EX_LAYERED as i32));
        RemovePropW(target, name.as_ptr());
    }
}

unsafe extern "system" fn show_one(h: HWND, _: LPARAM) -> windows_sys::core::BOOL {
    unsafe { show(h) };
    1
}

/// Nothing may stay invisible after we are gone.
pub unsafe fn show_all() {
    unsafe {
        EnumWindows(Some(show_one), 0);
    }
}

/// Reveals a hidden window and lets it repaint while our copy still covers it.
unsafe fn reveal(target: HWND) {
    unsafe {
        show(target);
        DwmFlush();
        DwmFlush();
    }
}

/// Zooms a new window in. The window must be hidden with [`hide`].
pub unsafe fn open(target: HWND, picture: Picture) {
    let frame = |scene: &Scene, t: f32| {
        let e = ease_out(t);
        // A lost frame only shortens the effect, so drawing errors are ignored.
        let _ = unsafe { scene.draw(&zoom_rows(picture.at, OPEN_SCALE + (1.0 - OPEN_SCALE) * e), e) };
    };
    unsafe {
        if let Some(stage) = Stage::new(picture, picture.at) {
            play(stage, OPEN_MS, frame, || reveal(target));
        }
    }
}

/// Zooms out a saved picture of a window that is already gone.
pub unsafe fn close(picture: Picture) {
    let frame = |scene: &Scene, t: f32| {
        let e = ease_out(t);
        let _ = unsafe { scene.draw(&zoom_rows(picture.at, 1.0 + (CLOSE_SCALE - 1.0) * e), 1.0 - e) };
    };
    unsafe {
        if let Some(stage) = Stage::new(picture, picture.at) {
            play(stage, CLOSE_MS, frame, || {});
        }
    }
}

/// Where a genie from `win` may draw. It spans the safe width because the funnel's end is only
/// known at the moment of the click, and the stage is built before that.
pub fn genie_area(win: RECT, safe: RECT) -> RECT {
    taskbar::intersect(RECT { left: safe.left, top: win.top, right: safe.right, bottom: safe.bottom }, safe)
}

/// Sucks the picture of a just-minimized window into the taskbar, on a stage made for [`genie_area`].
pub unsafe fn minimize(mut stage: Stage, dock: POINT) {
    stage.starts_at_rest = true;
    let at = stage.at;
    let frame = |scene: &Scene, t: f32| {
        let _ = unsafe { scene.draw(&genie_rows(at, dock, t), 1.0) };
    };
    unsafe {
        play(stage, MINIMIZE_MS, frame, || {});
    }
}

/// The reverse: the window pours back out of the taskbar, then the real one appears.
pub unsafe fn restore(target: HWND, picture: Picture, safe: RECT, dock: POINT) {
    let frame = |scene: &Scene, t: f32| {
        let _ = unsafe { scene.draw(&genie_rows(picture.at, dock, 1.0 - t), 1.0) };
    };
    unsafe {
        if let Some(stage) = Stage::new(picture, genie_area(picture.at, safe)) {
            play(stage, RESTORE_MS, frame, || reveal(target));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn easing_hits_both_ends() {
        assert_eq!(ease_out(0.0), 0.0);
        assert_eq!(ease_out(1.0), 1.0);
        assert_eq!(ease_out(2.0), 1.0);
        assert!(ease_out(0.5) > 0.5);
    }

    #[test]
    fn genie_starts_in_place_and_ends_in_the_dock() {
        let win = RECT { left: 100, top: 100, right: 740, bottom: 740 };
        let dock = POINT { x: 960, y: 1056 };
        let first = genie_rows(win, dock, 0.0);
        assert_eq!((first[0].left, first[0].y, first[0].right, first[ROWS].y), (100.0, 100.0, 740.0, 740.0));
        assert!(genie_rows(win, dock, 1.0).iter().all(|r| r.y == 1056.0));
        // The mesh never folds over itself on the way.
        for step in 0..=20 {
            let rows = genie_rows(win, dock, step as f32 / 20.0);
            assert!(rows.windows(2).all(|w| w[1].y >= w[0].y && w[1].v > w[0].v));
            assert!(rows.iter().all(|r| r.right > r.left));
        }
    }

    #[test]
    fn scaling_keeps_the_center() {
        let at = RECT { left: 0, top: 0, right: 200, bottom: 100 };
        let [top, bottom] = zoom_rows(at, 0.8);
        assert_eq!((top.left, top.y, bottom.right, bottom.y), (20.0, 10.0, 180.0, 90.0));
    }
}
