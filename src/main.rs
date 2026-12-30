//! winfx: macOS-like open, close and genie minimize animations for ordinary windows.
//! Also lifts a dragged window with a shadow and animates classic context menus.
//! Ctrl+Alt with minus, plus or 0 fades the focused window, restores a step, or restores all.
//! It does not touch the caption buttons. Quit with Ctrl+Alt+Q. Switches: --no-lift, --no-menu.
mod anim;
mod fade;
mod lift;
mod menu;
mod render;
mod taskbar;

use std::cell::RefCell;
use std::mem::{size_of, zeroed};
use std::ptr::null_mut;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, AtomicPtr, AtomicU32, Ordering::Relaxed};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Storage::Xps::PrintWindow;
use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegGetValueW};
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::Accessibility::{SetWinEventHook, HWINEVENTHOOK};
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// How often the focused window is photographed for its close animation.
// lean-ctx: polling screen copies, move to Windows.Graphics.Capture if stale or costly
const SNAPSHOT_MS: u32 = 400;

/// Pictures kept for recently focused windows, so minimized ones can pour back out.
const KEPT: usize = 6;

/// Windows' own minimize animation as it was before we turned it off.
static NATIVE_MINIMIZE: AtomicI32 = AtomicI32::new(1);

/// The last picture of a focused window. A closed window can no longer be captured.
struct Snapshot {
    window: HWND,
    picture: anim::Picture,
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.picture.bitmap);
        }
    }
}

/// Held while a window is being hidden before it is shown, so its SHOW event is not judged
/// halfway through.
static HIDING: Mutex<()> = Mutex::new(());

thread_local! {
    /// Most recently photographed last.
    static SHOTS: RefCell<Vec<Snapshot>> = const { RefCell::new(Vec::new()) };
    /// The focused window's minimize animation, built ahead of time.
    static READY: RefCell<Option<(HWND, anim::Stage)>> = const { RefCell::new(None) };
}

/// Set WINFX_LOG=1 to see why a window was or was not animated.
fn log(event: &str, h: HWND) {
    if std::env::var_os("WINFX_LOG").is_none() {
        return;
    }
    unsafe {
        let mut class = [0u16; 80];
        let n = GetClassNameW(h, class.as_mut_ptr(), 80).max(0) as usize;
        let mut pid = 0;
        GetWindowThreadProcessId(h, &mut pid);
        let style = GetWindowLongW(h, GWL_STYLE) as u32;
        let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
        let mut cloaked = 0u32;
        DwmGetWindowAttribute(h, DWMWA_CLOAKED as u32, (&raw mut cloaked).cast(), 4);
        let r = frame(h);
        eprintln!(
            "{event} pid={pid} class={} style={style:#x} ex={ex:#x} cloaked={cloaked} size={}x{} target={}",
            String::from_utf16_lossy(&class[..n]),
            r.right - r.left,
            r.bottom - r.top,
            is_target(h),
        );
    }
}

/// Each effect can be turned off on the command line.
fn enabled(off_switch: &str) -> bool {
    !std::env::args().any(|arg| arg == off_switch)
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// A normal captioned window of another process that is currently on screen.
unsafe fn is_target(h: HWND) -> bool {
    unsafe {
        if h.is_null() || IsWindowVisible(h) == 0 || IsIconic(h) != 0 {
            return false;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(h, &mut pid);
        let style = GetWindowLongW(h, GWL_STYLE) as u32;
        let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
        let mut cloaked = 0u32;
        DwmGetWindowAttribute(h, DWMWA_CLOAKED as u32, (&raw mut cloaked).cast(), 4);
        pid != GetCurrentProcessId()
            && style & WS_CAPTION == WS_CAPTION
            && ex & WS_EX_TOOLWINDOW == 0
            && cloaked == 0
    }
}

/// Visible frame of a window, without the invisible resize borders.
unsafe fn frame(h: HWND) -> RECT {
    unsafe {
        let mut r: RECT = zeroed();
        let size = size_of::<RECT>() as u32;
        if DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS as u32, (&raw mut r).cast(), size) != 0 {
            GetWindowRect(h, &mut r);
        }
        r
    }
}

/// The part of the window that is clear of the taskbar. Only this is ever captured or animated.
unsafe fn visible_frame(h: HWND) -> RECT {
    unsafe {
        let safe = taskbar::safe_area(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST));
        taskbar::intersect(frame(h), safe)
    }
}

/// Tiny popups should just appear and disappear.
fn big_enough(r: &RECT) -> bool {
    r.right - r.left >= 200 && r.bottom - r.top >= 100
}

/// Photograph a window itself, so nothing lying on top of it (dock, toast) gets in.
unsafe fn photograph(h: HWND) -> Option<Snapshot> {
    unsafe {
        // PrintWindow waits for the app to draw; never wait on a hung one.
        if !is_target(h) || IsHungAppWindow(h) != 0 {
            return None;
        }
        let at = visible_frame(h);
        if !big_enough(&at) {
            return None;
        }
        let bitmap = capture(h, at, PW_RENDERFULLCONTENT)?;
        let (mut dpi, mut dpi_y) = (96, 96);
        GetDpiForMonitor(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST), MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
        // Maximized windows have square corners, others the Windows 11 rounding.
        let radius = if IsZoomed(h) != 0 { 0.0 } else { 8.0 * dpi as f32 / 96.0 };
        let shot = Snapshot { window: h, picture: anim::Picture { bitmap, at, radius } };
        // The window may have vanished while we were copying.
        is_target(h).then_some(shot)
    }
}

/// Includes content drawn by DirectX; waits for the compositor, so it is slower.
const PW_RENDERFULLCONTENT: u32 = 2;

/// Copies what a window draws of itself inside `at`.
unsafe fn capture(h: HWND, at: RECT, flags: u32) -> Option<HBITMAP> {
    unsafe {
        // PrintWindow draws the whole window, invisible borders included: crop to the visible part.
        let mut outer: RECT = zeroed();
        GetWindowRect(h, &mut outer);
        // Apps unaware of display scaling draw themselves smaller than Windows shows them.
        let (mut dpi, mut dpi_y) = (96, 96);
        GetDpiForMonitor(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST), MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
        let drawn = GetDpiForWindow(h).max(96) as f32 / dpi.max(96) as f32;
        let scaled = |v: i32| (v as f32 * drawn).round() as i32;
        let screen = GetDC(null_mut());
        let (whole_dc, part_dc) = (CreateCompatibleDC(screen), CreateCompatibleDC(screen));
        let whole = CreateCompatibleBitmap(screen, scaled(outer.right - outer.left), scaled(outer.bottom - outer.top));
        let part = CreateCompatibleBitmap(screen, at.right - at.left, at.bottom - at.top);
        let old_whole = SelectObject(whole_dc, whole);
        let old_part = SelectObject(part_dc, part);
        let copied = PrintWindow(h, whole_dc, flags) != 0
            && SetStretchBltMode(part_dc, HALFTONE) != 0
            && StretchBlt(
                part_dc, 0, 0, at.right - at.left, at.bottom - at.top,
                whole_dc, scaled(at.left - outer.left), scaled(at.top - outer.top), scaled(at.right - at.left), scaled(at.bottom - at.top),
                SRCCOPY,
            ) != 0;
        SelectObject(whole_dc, old_whole);
        SelectObject(part_dc, old_part);
        DeleteObject(whole);
        DeleteDC(whole_dc);
        DeleteDC(part_dc);
        ReleaseDC(null_mut(), screen);
        if !copied {
            DeleteObject(part);
            log("photograph-failed", h);
        }
        copied.then_some(part)
    }
}

/// True if a grid of sample points across the picture is pure black.
unsafe fn black(picture: anim::Picture) -> bool {
    let (w, h) = (picture.at.right - picture.at.left, picture.at.bottom - picture.at.top);
    unsafe {
        let dc = CreateCompatibleDC(null_mut());
        let old = SelectObject(dc, picture.bitmap);
        let black = (1..8).all(|x| (1..8).all(|y| GetPixel(dc, w * x / 8, h * y / 8) == 0));
        SelectObject(dc, old);
        DeleteDC(dc);
        black
    }
}

/// The window with a stage ready and that stage's host, for the mouse thread.
static PEEK_WINDOW: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(null_mut());
static PEEK_HOST: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(null_mut());
/// When the mouse thread last showed a stage; 0 if it has not.
static PEEKED_AT: AtomicU32 = AtomicU32::new(0);

fn publish(ready: Option<(HWND, HWND)>) {
    let (window, host) = ready.unwrap_or((null_mut(), null_mut()));
    PEEK_HOST.store(host, Relaxed);
    PEEK_WINDOW.store(window, Relaxed);
}

/// Whether `point` is on the minimize button of `h`.
unsafe fn on_minimize_button(h: HWND, point: POINT) -> bool {
    unsafe {
        if GetWindowLongW(h, GWL_STYLE) as u32 & WS_MINIMIZEBOX == 0 {
            return false;
        }
        let (mut buttons, mut window): (RECT, RECT) = (zeroed(), zeroed());
        let size = size_of::<RECT>() as u32;
        let known = DwmGetWindowAttribute(h, DWMWA_CAPTION_BUTTON_BOUNDS as u32, (&raw mut buttons).cast(), size) == 0;
        if known && buttons.right > buttons.left {
            GetWindowRect(h, &mut window);
            let (mut dpi, mut dpi_y) = (96, 96);
            GetDpiForMonitor(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST), MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
            // DWM answers in the window's own units, relative to it. Only its right and vertical
            // edges match what is drawn: each button is 46 units wide at 100% scaling.
            let scale = dpi as f32 / GetDpiForWindow(h).max(96) as f32;
            let right = window.left + (buttons.right as f32 * scale) as i32;
            let cell = 46 * dpi as i32 / 96;
            let top = window.top + (buttons.top as f32 * scale) as i32;
            let bottom = window.top + (buttons.bottom as f32 * scale) as i32;
            return point.x >= right - 3 * cell && point.x < right - 2 * cell && point.y >= top && point.y < bottom;
        }
        // Apps that draw their own title bar report the button through hit testing.
        let at = ((point.y as u32) << 16 | (point.x as u32 & 0xFFFF)) as LPARAM;
        let mut hit = 0;
        SendMessageTimeoutW(h, WM_NCHITTEST, 0, at, SMTO_ABORTIFHUNG, 30, &mut hit);
        hit == HTMINBUTTON as usize
    }
}

/// Sees a click on a minimize button before the app does, and puts the picture up first, so the
/// window is already covered when it vanishes. Only looks at where the left button is released.
unsafe extern "system" fn on_mouse(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
    unsafe {
        let target = PEEK_WINDOW.load(Relaxed);
        if code >= 0 && message as u32 == WM_LBUTTONUP && !target.is_null() {
            let point = (*(data as *const MSLLHOOKSTRUCT)).pt;
            if GetAncestor(WindowFromPoint(point), GA_ROOT) == target && on_minimize_button(target, point) {
                anim::cloak(PEEK_HOST.load(Relaxed), false);
                DwmFlush();
                PEEKED_AT.store(GetTickCount().max(1), Relaxed);
            }
        }
        CallNextHookEx(null_mut(), code, message, data)
    }
}

/// The hook runs on its own thread: the main one stops reading messages while it animates,
/// which would stall the mouse of the whole system.
fn watch_minimize_clicks() {
    std::thread::spawn(|| unsafe {
        if SetWindowsHookExW(WH_MOUSE_LL, Some(on_mouse), GetModuleHandleW(std::ptr::null()), 0).is_null() {
            eprintln!("cannot watch clicks: minimizing may blink");
            return;
        }
        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {}
    });
}

/// A click that did not minimize after all must not leave the picture up.
unsafe fn take_back_peek() {
    let at = PEEKED_AT.load(Relaxed);
    if at == 0 || unsafe { GetTickCount() }.wrapping_sub(at) < 300 {
        return;
    }
    PEEKED_AT.store(0, Relaxed);
    READY.with_borrow(|ready| {
        if let Some((_, stage)) = ready {
            unsafe { anim::cloak(stage.host(), true) };
        }
    });
}

/// Build the minimize stage for `shot` now, so a click on the minimize button only has to show it.
unsafe fn prepare(shot: &Snapshot) {
    unsafe {
        let safe = taskbar::safe_area(MonitorFromWindow(shot.window, MONITOR_DEFAULTTONEAREST));
        let area = anim::genie_area(shot.picture.at, safe);
        READY.with_borrow_mut(|ready| match ready {
            Some((window, stage)) if *window == shot.window && stage.fits(shot.picture.at, area) => {
                if !stage.refresh(shot.picture) {
                    *ready = None;
                }
            }
            _ => {
                publish(None);
                *ready = anim::Stage::new(shot.picture, area).map(|stage| (shot.window, stage));
            }
        });
        publish(READY.with_borrow(|ready| ready.as_ref().map(|(window, stage)| (*window, stage.host()))));
    }
}

/// Keep the focused window's picture fresh.
unsafe fn take_snapshot() {
    unsafe {
        let h = GetForegroundWindow();
        // A window we hid is on its way back and may not be painted yet: keep its old picture.
        if anim::is_hidden(h) {
            return;
        }
        if let Some(shot) = photograph(h).filter(|shot| !black(shot.picture)) {
            prepare(&shot);
            SHOTS.with_borrow_mut(|shots| {
                shots.retain(|s| s.window != h && IsWindow(s.window) != 0);
                shots.push(shot);
                if shots.len() > KEPT {
                    shots.remove(0);
                }
            });
        }
    }
}

/// Harmless if DWM refuses for a foreign window.
unsafe fn native_transitions(h: HWND, enabled: bool) {
    let off = i32::from(!enabled);
    unsafe {
        DwmSetWindowAttribute(h, DWMWA_TRANSITIONS_FORCEDISABLED as u32, (&raw const off).cast(), 4);
    }
}

/// Runs before a window is on screen: turns off the native transition and hides an app window,
/// so that its first visible frame can already be our animation. Closing to the tray hides it
/// again, ready for the next time.
unsafe extern "system" fn before_shown(_: HWINEVENTHOOK, event: u32, h: HWND, object: i32, child: i32, _: u32, _: u32) {
    // A hidden window that moves or is renamed is still being set up, which can undo our hiding.
    let watched = matches!(event, EVENT_OBJECT_CREATE | EVENT_OBJECT_HIDE | EVENT_OBJECT_LOCATIONCHANGE | EVENT_OBJECT_NAMECHANGE);
    if object != OBJID_WINDOW || child != 0 || h.is_null() || !watched {
        return;
    }
    unsafe {
        if GetAncestor(h, GA_ROOT) != h || anim::is_hidden(h) {
            return;
        }
        let style = GetWindowLongW(h, GWL_STYLE) as u32;
        let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
        let _busy = HIDING.lock();
        if style & WS_CAPTION == WS_CAPTION && ex & WS_EX_TOOLWINDOW == 0 && IsWindowVisible(h) == 0 && IsIconic(h) == 0 && anim::hide(h) {
            // Hiding waits for the app to take the change. If it showed the window first, undo at
            // once: an animation now would be a blink.
            if IsWindowVisible(h) != 0 {
                anim::show(h);
            } else {
                // Ours replaces the native transition. One we are too late for keeps Windows' own.
                native_transitions(h, false);
            }
        }
    }
}

/// A thread of its own: it has to be quicker than the app, even while an animation is playing.
fn watch_new_windows() {
    std::thread::spawn(|| unsafe {
        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        if SetWinEventHook(EVENT_OBJECT_CREATE, EVENT_OBJECT_HIDE, null_mut(), Some(before_shown), 0, 0, flags).is_null()
            || SetWinEventHook(EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_NAMECHANGE, null_mut(), Some(before_shown), 0, 0, flags).is_null()
        {
            eprintln!("cannot watch new windows: they will not zoom in");
            return;
        }
        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {}
    });
}

/// Shows windows that stayed hidden although they are on screen, in case an event went missing.
/// Waits for a second look, so a window about to be animated is left alone.
unsafe fn rescue(suspects: &mut Vec<HWND>) {
    unsafe {
        let now = anim::stuck();
        for &h in now.iter().filter(|h| suspects.contains(h)) {
            log("rescued", h);
            anim::show(h);
        }
        *suspects = now;
    }
}

/// Where the genie ends, on the taskbar's edge: under the pointer if it is on the taskbar, else centered.
/// Also returns the area the animation is confined to.
unsafe fn dock(h: HWND) -> (RECT, POINT) {
    unsafe {
        let safe = taskbar::safe_area(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST));
        let mut cursor: POINT = zeroed();
        GetCursorPos(&mut cursor);
        // lean-ctx: Windows has no API for an app's taskbar button, try UI Automation if the middle looks wrong
        let on_taskbar = taskbar::is_bar(WindowFromPoint(cursor));
        let x = if on_taskbar { cursor.x } else { (safe.left + safe.right) / 2 };
        (safe, POINT { x, y: safe.bottom })
    }
}

unsafe fn genie(h: HWND, restoring: bool) {
    // Taken out while animating, put back for the next minimize or restore.
    let found = SHOTS.with_borrow_mut(|shots| shots.iter().position(|s| s.window == h).map(|i| shots.remove(i)));
    let Some(shot) = found else { return };
    unsafe {
        let (safe, to) = dock(h);
        // A window we could not hide is already back on screen: playing over it would blink.
        if restoring && !anim::is_hidden(h) {
            log("restore-plain", h);
        } else if restoring {
            log("restore-animate", h);
            anim::restore(h, shot.picture, safe, to);
        } else {
            log("minimize-animate", h);
            // Hide it now: we only hear about a restore after the window is already on screen.
            anim::hide(h);
            let area = anim::genie_area(shot.picture.at, safe);
            publish(None);
            PEEKED_AT.store(0, Relaxed);
            let ready = READY
                .take()
                .filter(|(window, stage)| *window == h && stage.fits(shot.picture.at, area))
                .map(|(_, stage)| stage);
            log(if ready.is_some() { "minimize-prepared" } else { "minimize-built" }, h);
            let stage = ready.or_else(|| anim::Stage::new(shot.picture, area));
            if let Some(stage) = stage {
                anim::minimize(stage, to);
            }
        }
    }
    SHOTS.with_borrow_mut(|shots| shots.push(shot));
}

/// The user's own setting. The live value cannot be trusted: a killed run leaves it off.
unsafe fn saved_native_minimize() -> i32 {
    let mut text = [0u16; 8];
    let mut size = size_of_val(&text) as u32;
    let found = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER, wide("Control Panel\\Desktop\\WindowMetrics").as_ptr(), wide("MinAnimate").as_ptr(),
            RRF_RT_REG_SZ, null_mut(), text.as_mut_ptr().cast(), &mut size,
        )
    };
    // Windows treats a missing value as on.
    i32::from(found != 0 || text[0] != u16::from(b'0'))
}

/// Session only (not written to the registry), so signing out also restores it.
unsafe fn set_native_minimize(on: i32) {
    unsafe {
        let mut info = ANIMATIONINFO { cbSize: size_of::<ANIMATIONINFO>() as u32, iMinAnimate: 0 };
        info.iMinAnimate = on;
        SystemParametersInfoW(SPI_SETANIMATION, info.cbSize, (&raw mut info).cast(), 0);
    }
}

/// Windows' own menu fade as the user has it set, read from the registry for the same reason.
unsafe fn saved_menu_animation() -> bool {
    let mut mask = [0u8; 32];
    let mut size = mask.len() as u32;
    let found = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER, wide("Control Panel\\Desktop").as_ptr(), wide("UserPreferencesMask").as_ptr(),
            RRF_RT_REG_BINARY, null_mut(), mask.as_mut_ptr().cast(), &mut size,
        )
    };
    found != 0 || mask[0] & 0x02 != 0
}

/// Session only, like [`set_native_minimize`].
unsafe fn set_menu_animation(on: bool) {
    unsafe {
        SystemParametersInfoW(SPI_SETMENUANIMATION, 0, usize::from(on) as *mut _, 0);
    }
}

/// Ctrl+C or closing the console must not leave the system setting changed.
unsafe extern "system" fn on_console_end(_: u32) -> windows_sys::core::BOOL {
    unsafe {
        set_native_minimize(NATIVE_MINIMIZE.load(Relaxed));
        set_menu_animation(saved_menu_animation());
        anim::show_all();
        fade::restore_all();
    }
    0
}

/// An app may not have painted yet when its window appears, and then comes out black.
/// Give it a moment while it is hidden; if it stays black, let it just appear.
unsafe fn open_when_painted(h: HWND) {
    for _ in 0..10 {
        unsafe {
            if let Some(shot) = photograph(h)
                && !black(shot.picture)
            {
                log("open-animate", h);
                anim::open(h, shot.picture);
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
    }
    log("open-skipped", h);
}

unsafe extern "system" fn on_event(_: HWINEVENTHOOK, event: u32, h: HWND, object: i32, child: i32, _: u32, _: u32) {
    if object != OBJID_WINDOW || child != 0 || h.is_null() {
        return;
    }
    unsafe {
        match event {
            EVENT_OBJECT_SHOW if GetAncestor(h, GA_ROOT) == h => {
                log("show", h);
                drop(HIDING.lock());
                // Only a window hidden before it appeared can zoom in: hiding one that is
                // already on screen would make it blink.
                if anim::is_hidden(h) && big_enough(&visible_frame(h)) && is_target(h) {
                    open_when_painted(h);
                }
                // Whatever happened, a shown window must not stay hidden. A minimized one
                // waits for its restore.
                if IsIconic(h) == 0 {
                    anim::show(h);
                }
                // Give the native effects back (maximize, minimize) now that it is on screen.
                native_transitions(h, true);
            }
            EVENT_OBJECT_HIDE | EVENT_OBJECT_DESTROY => {
                // Minimizing does not come through here; only closing or hiding does.
                // Only the focused window zooms out: anything older may be covered by others.
                let gone = SHOTS.with_borrow_mut(|shots| shots.pop_if(|s| s.window == h && IsWindowVisible(h) == 0));
                if let Some(shot) = gone {
                    log("close-animate", h);
                    anim::close(shot.picture);
                }
            }
            // Photograph a newly focused window at once: it may be minimized right away.
            EVENT_SYSTEM_FOREGROUND => {
                // Minimizing moves focus first: do not replace the stage that is about to be used.
                let leaving = READY.with_borrow(|ready| ready.as_ref().is_some_and(|(window, _)| IsIconic(*window) != 0));
                if !leaving {
                    take_snapshot();
                }
            }
            EVENT_SYSTEM_MOVESIZESTART if is_target(h) && enabled("--no-lift") => lift::start(h),
            EVENT_SYSTEM_MOVESIZEEND => {
                lift::stop();
                // It moved: its picture and prepared stage are for the old place.
                take_snapshot();
            }
            EVENT_SYSTEM_MINIMIZESTART => genie(h, false),
            EVENT_SYSTEM_MINIMIZEEND => {
                genie(h, true);
                // Even without an animation, it must not stay hidden.
                anim::show(h);
            }
            _ => {}
        }
    }
}

fn main() {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // Without the quit hotkey there is no clean way out, so refuse to start.
        if RegisterHotKey(null_mut(), 1, MOD_CONTROL | MOD_ALT, b'Q' as u32) == 0 {
            eprintln!("Ctrl+Alt+Q is taken (is winfx already running?)");
            std::process::exit(1);
        }
        if !render::warm_up() {
            eprintln!("Direct3D 11 is not available");
            std::process::exit(1);
        }
        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        if SetWinEventHook(EVENT_OBJECT_CREATE, EVENT_OBJECT_HIDE, null_mut(), Some(on_event), 0, 0, flags).is_null() {
            eprintln!("cannot watch window events");
            std::process::exit(1);
        }
        if SetWinEventHook(EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND, null_mut(), Some(on_event), 0, 0, flags).is_null() {
            eprintln!("cannot watch minimize events");
            std::process::exit(1);
        }
        if SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, null_mut(), Some(on_event), 0, 0, flags).is_null() {
            eprintln!("cannot watch focus changes");
            std::process::exit(1);
        }
        if SetWinEventHook(EVENT_SYSTEM_MOVESIZESTART, EVENT_SYSTEM_MOVESIZEEND, null_mut(), Some(on_event), 0, 0, flags).is_null() {
            eprintln!("cannot watch window dragging");
            std::process::exit(1);
        }
        if SetTimer(null_mut(), 0, SNAPSHOT_MS, None) == 0 {
            eprintln!("cannot start the snapshot timer");
            std::process::exit(1);
        }
        println!("winfx running, Ctrl+Alt+Q to quit");
        watch_minimize_clicks();
        // Recover windows left hidden by a run that was killed.
        anim::show_all();
        fade::restore_all();
        fade::register();
        SetConsoleCtrlHandler(Some(on_console_end), 1);
        NATIVE_MINIMIZE.store(saved_native_minimize(), Relaxed);
        set_native_minimize(0);
        if enabled("--no-menu") {
            set_menu_animation(false);
            menu::watch();
        }
        // Only now, or the recovery above would undo it.
        watch_new_windows();
        let mut suspects = Vec::new();
        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            match msg.message {
                WM_HOTKEY if msg.wParam == 1 => break,
                WM_HOTKEY => fade::hotkey(msg.wParam as i32),
                WM_TIMER => {
                    take_back_peek();
                    rescue(&mut suspects);
                    // Copying a window while it is dragged would make the drag stutter.
                    if !lift::active() {
                        take_snapshot();
                    }
                }
                _ => {
                    DispatchMessageW(&msg);
                }
            }
        }
        set_native_minimize(NATIVE_MINIMIZE.load(Relaxed));
        set_menu_animation(saved_menu_animation());
        anim::show_all();
        fade::restore_all();
    }
}
