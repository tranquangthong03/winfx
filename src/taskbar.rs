//! Keeps every animation off the taskbar: nothing is captured from it, drawn over it, or ordered above it.
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::wide;

/// Windows' own taskbars, then third-party docks that stand in for it.
// lean-ctx: docks are recognized by window class, add others here
const WINDOWS_BARS: [&str; 2] = ["Shell_TrayWnd", "Shell_SecondaryTrayWnd"];
const DOCKS: [&str; 1] = ["SmoothShell"];

/// Visible windows of `class` on `monitor`. Docks may register hidden decoys, so look at all of them.
unsafe fn visible(class: &str, monitor: HMONITOR) -> Vec<HWND> {
    let class = wide(class);
    let mut found = Vec::new();
    unsafe {
        let mut h = FindWindowExW(null_mut(), null_mut(), class.as_ptr(), null());
        while !h.is_null() {
            if IsWindowVisible(h) != 0 && MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST) == monitor {
                found.push(h);
            }
            h = FindWindowExW(null_mut(), h, class.as_ptr(), null());
        }
    }
    found
}

/// Whether `h` belongs to a taskbar or a dock.
pub unsafe fn is_bar(h: HWND) -> bool {
    let mut class = [0u16; 64];
    let n = unsafe { GetClassNameW(GetAncestor(h, GA_ROOT), class.as_mut_ptr(), 64) }.max(0) as usize;
    let class = String::from_utf16_lossy(&class[..n]);
    WINDOWS_BARS.iter().chain(&DOCKS).any(|&c| c == class)
}

/// The lowest taskbar or dock window in z-order, or null. Whatever goes under it is under all of them.
pub unsafe fn lowest(monitor: HMONITOR) -> HWND {
    unsafe {
        let bars: Vec<HWND> = WINDOWS_BARS.iter().chain(&DOCKS).flat_map(|c| visible(c, monitor)).collect();
        let mut lowest = null_mut();
        let mut h = GetTopWindow(null_mut());
        while !h.is_null() {
            if bars.contains(&h) {
                lowest = h;
            }
            h = GetWindow(h, GW_HWNDNEXT);
        }
        lowest
    }
}

/// Whether `r` reaches onto a taskbar or dock of `monitor`.
pub unsafe fn touches(r: RECT, monitor: HMONITOR) -> bool {
    WINDOWS_BARS.iter().chain(&DOCKS).flat_map(|c| unsafe { visible(c, monitor) }).any(|bar| unsafe {
        let mut at: RECT = std::mem::zeroed();
        let found = GetWindowRect(bar, &mut at) != 0;
        let both = intersect(r, at);
        found && both.left < both.right && both.top < both.bottom
    })
}

/// The part of `monitor` clear of Windows' taskbar. Docks sit on top of windows instead of
/// reserving space, so they are handled by z-order only.
pub unsafe fn safe_area(monitor: HMONITOR) -> RECT {
    unsafe {
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        GetMonitorInfoW(monitor, &mut info);
        // The work area misses an auto-hidden taskbar, so cut its current position out as well.
        let mut area = info.rcWork;
        for bar in WINDOWS_BARS.iter().flat_map(|c| visible(c, monitor)) {
            let mut r: RECT = std::mem::zeroed();
            if GetWindowRect(bar, &mut r) != 0 {
                area = cut(area, r);
            }
        }
        area
    }
}

/// The part of `monitor` clear of the taskbar and of docks: for windows that stay put.
#[allow(dead_code)] // used by the acrylic binary
pub unsafe fn clear_area(monitor: HMONITOR) -> RECT {
    unsafe {
        let mut area = safe_area(monitor);
        for dock in DOCKS.iter().flat_map(|c| visible(c, monitor)) {
            let mut r: RECT = std::mem::zeroed();
            if GetWindowRect(dock, &mut r) != 0 {
                area = cut(area, r);
            }
        }
        area
    }
}

pub fn intersect(a: RECT, b: RECT) -> RECT {
    RECT {
        left: a.left.max(b.left),
        top: a.top.max(b.top),
        right: a.right.min(b.right),
        bottom: a.bottom.min(b.bottom),
    }
}

/// `area` without the strip taken by a bar docked to one of its edges.
fn cut(mut area: RECT, bar: RECT) -> RECT {
    let overlap = intersect(area, bar);
    if overlap.left >= overlap.right || overlap.top >= overlap.bottom {
        return area;
    }
    if bar.right - bar.left >= bar.bottom - bar.top {
        if bar.top + bar.bottom > area.top + area.bottom {
            area.bottom = bar.top;
        } else {
            area.top = bar.bottom;
        }
    } else if bar.left + bar.right > area.left + area.right {
        area.right = bar.left;
    } else {
        area.left = bar.right;
    }
    area
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT { left, top, right, bottom }
    }

    fn edges(r: RECT) -> (i32, i32, i32, i32) {
        (r.left, r.top, r.right, r.bottom)
    }

    #[test]
    fn a_taskbar_is_cut_from_whichever_edge_it_sits_on() {
        let screen = rect(0, 0, 1920, 1080);
        assert_eq!(edges(cut(screen, rect(0, 1032, 1920, 1080))), (0, 0, 1920, 1032));
        assert_eq!(edges(cut(screen, rect(0, 0, 1920, 48))), (0, 48, 1920, 1080));
        assert_eq!(edges(cut(screen, rect(1860, 0, 1920, 1080))), (0, 0, 1860, 1080));
        // Already outside the area: nothing to cut.
        assert_eq!(edges(cut(rect(0, 0, 1920, 1032), rect(0, 1032, 1920, 1080))), (0, 0, 1920, 1032));
    }
}
