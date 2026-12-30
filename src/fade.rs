//! Makes the focused window see-through, text and all. Ctrl+Alt with minus, plus or 0.
use windows_sys::Win32::Foundation::{HWND, LPARAM};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::{is_target, taskbar, wide};

pub const FAINTER: i32 = 2;
pub const SOLIDER: i32 = 3;
pub const RESET: i32 = 4;

const STEP: i32 = 15;
/// About 40%: any lower and a window is easy to lose.
const FAINTEST: i32 = 100;

/// Holds the alpha we gave a window, so it can be restored even by a later run.
const FADED: &str = "winfx_faded";

pub fn register() {
    let keys = [(FAINTER, VK_OEM_MINUS), (SOLIDER, VK_OEM_PLUS), (RESET, u16::from(b'0'))];
    for (id, key) in keys {
        if unsafe { RegisterHotKey(std::ptr::null_mut(), id, MOD_CONTROL | MOD_ALT, key.into()) } == 0 {
            eprintln!("a transparency shortcut is taken by another program");
        }
    }
}

fn next(alpha: i32, id: i32) -> i32 {
    match id {
        FAINTER => (alpha - STEP).max(FAINTEST),
        SOLIDER => (alpha + STEP).min(255),
        _ => 255,
    }
}

pub unsafe fn hotkey(id: i32) {
    unsafe {
        if id == RESET {
            restore_all();
            return;
        }
        let h = GetForegroundWindow();
        // Never a taskbar or dock; the desktop has no caption, so it is not a target either.
        if !is_target(h) || taskbar::is_bar(h) {
            return;
        }
        let name = wide(FADED);
        let kept = GetPropW(h, name.as_ptr()) as i32;
        let ex = GetWindowLongW(h, GWL_EXSTYLE);
        // A window already layered by someone else has its own transparency: leave it be.
        if kept == 0 && ex as u32 & WS_EX_LAYERED != 0 {
            return;
        }
        let alpha = next(if kept == 0 { 255 } else { kept }, id);
        if alpha == 255 {
            restore(h);
            return;
        }
        // Fails for windows of programs run as administrator.
        if SetPropW(h, name.as_ptr(), alpha as usize as _) == 0 {
            return;
        }
        SetWindowLongW(h, GWL_EXSTYLE, ex | WS_EX_LAYERED as i32);
        if SetLayeredWindowAttributes(h, 0, alpha as u8, LWA_ALPHA) == 0 {
            restore(h);
        }
    }
}

unsafe fn restore(h: HWND) {
    let name = wide(FADED);
    unsafe {
        if GetPropW(h, name.as_ptr()).is_null() {
            return;
        }
        let ex = GetWindowLongW(h, GWL_EXSTYLE);
        SetLayeredWindowAttributes(h, 0, 255, LWA_ALPHA);
        SetWindowLongW(h, GWL_EXSTYLE, ex & !(WS_EX_LAYERED as i32));
        RemovePropW(h, name.as_ptr());
    }
}

unsafe extern "system" fn restore_one(h: HWND, _: LPARAM) -> windows_sys::core::BOOL {
    unsafe { restore(h) };
    1
}

pub unsafe fn restore_all() {
    unsafe {
        EnumWindows(Some(restore_one), 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_never_fades_away() {
        assert_eq!(next(255, FAINTER), 240);
        assert_eq!(next(105, FAINTER), FAINTEST);
        assert_eq!(next(250, SOLIDER), 255);
    }
}
