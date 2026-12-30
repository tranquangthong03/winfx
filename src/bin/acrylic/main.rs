//! acrylic: a frosted-glass window in the style of Windows 11 Acrylic.
//! Drag it anywhere. Up/Down tint, Left/Right blur, T light/dark, C colour, N noise, Esc quits.
//! `--dump file.bmp` saves one rendered frame and exits; `--stats` prints how often it redraws.
mod blur;
mod capture;
mod gpu;
mod material;
#[allow(dead_code)] // only the device and shader compiler are used here
#[path = "../../render.rs"]
mod render;
#[allow(dead_code)]
#[path = "../../taskbar.rs"]
mod taskbar;
mod window;

use std::cell::RefCell;
use std::mem::zeroed;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::time::Instant;

use windows::Win32::Foundation::{HWND as ComHwnd, RECT as ComRect};
use windows::Win32::Graphics::Gdi::HMONITOR as ComMonitor;
use windows::core::Result;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::material::{Layout, Look, TINTS};

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

const CARD: (f32, f32) = (640.0, 380.0);
const MARGIN: f32 = 36.0;

struct Settings {
    dark: bool,
    tint: usize,
    opacity: f32,
    blur: f32,
    noise: bool,
}

impl Settings {
    fn look(&self, glass: bool) -> Look {
        let opacity = if glass { self.opacity } else { 1.0 };
        Look::new(self.dark, self.tint, opacity, self.blur, if self.noise { 0.035 } else { 0.0 })
    }
}

struct App {
    hwnd: HWND,
    gpu: gpu::Gpu,
    surface: window::Surface,
    blur: blur::Blur,
    material: material::Material,
    capture: Option<(HMONITOR, capture::Capture)>,
    layout: Layout,
    settings: Settings,
    look: Look,
    /// False when Windows' transparency effects are off or the backdrop cannot be captured.
    glass: bool,
    dirty: bool,
    words_changed: bool,
    clear: RECT,
    last_tick: Instant,
    dump: Option<(PathBuf, Instant)>,
    stats: Option<(u32, Instant)>,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

fn registry_flag(name: &str, default: bool) -> bool {
    let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let (mut value, mut size) = (0u32, 4u32);
    let read = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), wide(name).as_ptr(), RRF_RT_REG_DWORD, null_mut(), (&raw mut value).cast(), &mut size)
    };
    if read == 0 { value != 0 } else { default }
}

fn overlap(a: RECT, b: RECT) -> RECT {
    taskbar::intersect(a, b)
}

fn inflate(r: RECT, by: i32) -> RECT {
    RECT { left: r.left - by, top: r.top - by, right: r.right + by, bottom: r.bottom + by }
}

/// False while something of the dock's covers so much of the screen that no free place is left.
fn fits(size: (i32, i32), area: RECT) -> bool {
    area.right - area.left >= size.0 && area.bottom - area.top >= size.1
}

/// Top left corner that keeps a window of `size` inside `area`.
fn keep_inside(at: (i32, i32), size: (i32, i32), area: RECT) -> (i32, i32) {
    (at.0.min(area.right - size.0).max(area.left), at.1.min(area.bottom - size.1).max(area.top))
}

impl App {
    fn words(&self) -> Vec<String> {
        let s = &self.settings;
        let mut lines = vec![
            "Acrylic".to_string(),
            format!("Tint opacity   {:.0}%        \u{2191} \u{2193}", s.opacity * 100.0),
            format!("Blur radius    {:.0} px       \u{2190} \u{2192}", s.blur),
            format!("Appearance     {}       T", if s.dark { "dark" } else { "light" }),
            format!("Tint colour    {}       C", TINTS[s.tint]),
            format!("Noise          {}       N", if s.noise { "on" } else { "off" }),
            String::new(),
            "Drag to move. Esc closes.".to_string(),
        ];
        if !self.glass {
            lines.push("Transparency is unavailable or turned off in Windows.".to_string());
        }
        lines
    }

    /// Where neither taskbar nor dock is, on the window's monitor. Asked every time: docks come and go.
    fn clear_area(&mut self) -> (HMONITOR, RECT) {
        unsafe {
            let monitor = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
            let area = taskbar::clear_area(monitor);
            let old = self.clear;
            self.dirty |= (old.left, old.top, old.right, old.bottom) != (area.left, area.top, area.right, area.bottom);
            self.clear = area;
            (monitor, area)
        }
    }

    fn tick(&mut self) -> Result<()> {
        let elapsed = self.last_tick.elapsed().as_secs_f32().min(0.1);
        self.last_tick = Instant::now();
        let goal = self.settings.look(self.glass);
        // Frame-rate independent easing: about 150 ms to settle.
        self.dirty |= self.look.ease(&goal, 1.0 - (-elapsed * 14.0).exp());

        let (monitor, clear) = self.clear_area();
        let mut at: RECT = unsafe { zeroed() };
        unsafe { GetWindowRect(self.hwnd, &mut at) };
        // Stay put and leave the screen alone: the last picture remains on the glass.
        if !fits(self.layout.window, clear) {
            return Ok(());
        }
        // A bar that appeared under the window pushes it away.
        let inside = keep_inside((at.left, at.top), self.layout.window, clear);
        if inside != (at.left, at.top) {
            unsafe { SetWindowPos(self.hwnd, null_mut(), inside.0, inside.1, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE) };
            return Ok(());
        }
        let margin = self.layout.margin;
        let card = RECT {
            left: at.left + margin,
            top: at.top + margin,
            right: at.left + margin + self.layout.card.0,
            bottom: at.top + margin + self.layout.card.1,
        };
        // Real pixels around the card feed the blur, so its edges do not smear; none from a bar.
        let sigma = self.look.blur * self.layout.unit / 2.0;
        let area = overlap(inflate(card, (sigma * 3.0).ceil() as i32), clear);
        if area.right <= area.left || area.bottom <= area.top {
            return Ok(());
        }
        let mut info: MONITORINFO = unsafe { zeroed() };
        info.cbSize = size_of::<MONITORINFO>() as u32;
        unsafe { GetMonitorInfoW(monitor, &mut info) };
        let origin = info.rcMonitor;
        let local = ComRect {
            left: area.left - origin.left,
            top: area.top - origin.top,
            right: area.right - origin.left,
            bottom: area.bottom - origin.top,
        };

        if self.capture.as_ref().is_none_or(|(m, _)| *m != monitor) {
            self.capture = Some((monitor, capture::Capture::new(&self.gpu.device, ComMonitor(monitor))?));
        }
        let (_, capture) = self.capture.as_mut().unwrap();
        self.dirty |= capture.poll(&self.gpu.device, local)?;
        let Some(view) = capture.view.clone() else { return Ok(()) };
        let source_size = capture.texture_size;
        if !self.dirty {
            return Ok(());
        }
        if std::mem::take(&mut self.words_changed) {
            self.material.write(&self.gpu, &self.layout, &self.words());
        }
        // Give the material time to settle before saving a picture of it.
        let dump = self.dump.as_ref().filter(|(_, since)| since.elapsed().as_millis() > 1000).map(|(path, _)| path.clone());
        let blurred = self.blur.run(&self.gpu, &view, source_size, local, sigma)?;
        let sample_origin = (card.left - area.left, card.top - area.top);
        let (gpu, material, layout, look) = (&self.gpu, &self.material, &self.layout, &self.look);
        self.surface.frame(gpu, dump.as_deref(), |target| material.draw(gpu, target, layout, look, &blurred, sample_origin))?;
        self.dirty = false;
        if let Some((count, _)) = &mut self.stats {
            *count += 1;
        }
        if dump.is_some() {
            unsafe { PostQuitMessage(0) };
        }
        Ok(())
    }

    fn report(&mut self) {
        if let Some((count, since)) = &mut self.stats
            && since.elapsed().as_secs() >= 1
        {
            println!("redraws in the last second: {count}; clear area {}x{}", self.clear.right - self.clear.left, self.clear.bottom - self.clear.top);
            (*count, *since) = (0, Instant::now());
        }
    }

    fn key(&mut self, key: u16) {
        let s = &mut self.settings;
        match key {
            VK_UP => s.opacity = (s.opacity + 0.05).min(1.0),
            VK_DOWN => s.opacity = (s.opacity - 0.05).max(0.0),
            VK_RIGHT => s.blur = (s.blur + 5.0).min(100.0),
            VK_LEFT => s.blur = (s.blur - 5.0).max(0.0),
            k if k == u16::from(b'T') => s.dark = !s.dark,
            k if k == u16::from(b'C') => s.tint = (s.tint + 1) % TINTS.len(),
            k if k == u16::from(b'N') => s.noise = !s.noise,
            _ => return,
        }
        self.words_changed = true;
        self.dirty = true;
    }
}

fn with_app(f: impl FnOnce(&mut App)) {
    APP.with(|app| {
        // Messages can arrive while the app is busy; those are safe to skip.
        if let Ok(mut app) = app.try_borrow_mut()
            && let Some(app) = app.as_mut()
        {
            f(app);
        }
    });
}

unsafe extern "system" fn procedure(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match message {
            // The whole card drags the window.
            WM_NCHITTEST => return HTCAPTION as LRESULT,
            // No maximizing: that would cover what must stay visible.
            WM_NCLBUTTONDBLCLK => return 0,
            WM_WINDOWPOSCHANGING => {
                let pos = &mut *(lparam as *mut WINDOWPOS);
                if pos.flags & SWP_NOMOVE == 0 {
                    let mut size: RECT = zeroed();
                    GetWindowRect(hwnd, &mut size);
                    let (w, h) = (size.right - size.left, size.bottom - size.top);
                    let target = RECT { left: pos.x, top: pos.y, right: pos.x + w, bottom: pos.y + h };
                    let area = taskbar::clear_area(MonitorFromRect(&target, MONITOR_DEFAULTTONEAREST));
                    if fits((w, h), area) {
                        (pos.x, pos.y) = keep_inside((pos.x, pos.y), (w, h), area);
                    }
                }
            }
            WM_WINDOWPOSCHANGED => with_app(|app| app.dirty = true),
            // A timer, not a loop: it keeps running while Windows is dragging the window.
            WM_TIMER => with_app(|app| {
                let mut cursor: POINT = zeroed();
                let mut at: RECT = zeroed();
                GetCursorPos(&mut cursor);
                GetWindowRect(hwnd, &mut at);
                let card = inflate(at, -app.layout.margin);
                // Clicks on the shadow go to whatever is behind it.
                let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
                let through = PtInRect(&card, cursor) == 0 && GetCapture() != hwnd;
                let wanted = if through { ex | WS_EX_TRANSPARENT } else { ex & !WS_EX_TRANSPARENT };
                if wanted != ex {
                    SetWindowLongW(hwnd, GWL_EXSTYLE, wanted as i32);
                }
                if let Err(e) = app.tick() {
                    eprintln!("acrylic: {e}");
                    PostQuitMessage(1);
                }
                app.report();
            }),
            WM_KEYDOWN if wparam as u16 == VK_ESCAPE => {
                DestroyWindow(hwnd);
            }
            WM_KEYDOWN => with_app(|app| app.key(wparam as u16)),
            WM_SETTINGCHANGE => with_app(|app| {
                app.glass = registry_flag("EnableTransparency", true);
                (app.dirty, app.words_changed) = (true, true);
            }),
            WM_DESTROY => PostQuitMessage(0),
            _ => {}
        }
        DefWindowProcW(hwnd, message, wparam, lparam)
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dump = args.iter().position(|a| a == "--dump").and_then(|i| args.get(i + 1)).map(|p| (PathBuf::from(p), Instant::now()));
    let stats = args.iter().any(|a| a == "--stats").then(|| (0, Instant::now()));
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(null());
        let class = wide("winfx-acrylic");
        let mut wc: WNDCLASSW = zeroed();
        wc.lpfnWndProc = Some(procedure);
        wc.hInstance = instance;
        wc.lpszClassName = class.as_ptr();
        wc.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        RegisterClassW(&wc);

        let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let (mut dpi, mut dpi_y) = (96, 96);
        GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
        // lean-ctx: sizes fixed at the primary monitor's scale, handle WM_DPICHANGED if mixed scales matter
        let unit = dpi as f32 / 96.0;
        let px = |v: f32| (v * unit).round() as i32;
        let margin = px(MARGIN);
        let card = (px(CARD.0), px(CARD.1));
        let layout = Layout { window: (card.0 + 2 * margin, card.1 + 2 * margin), margin, card, unit };
        let area = taskbar::clear_area(monitor);
        let start = keep_inside(
            ((area.left + area.right - layout.window.0) / 2, (area.top + area.bottom - layout.window.1) / 2),
            layout.window,
            area,
        );
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_LAYERED,
            class.as_ptr(),
            wide("Acrylic").as_ptr(),
            WS_POPUP,
            start.0, start.1, layout.window.0, layout.window.1,
            null_mut(), null_mut(), instance, null(),
        );
        if hwnd.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
        // Keeps the window out of its own backdrop. Without it the glass would feed on itself.
        let excluded = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) != 0;

        let gpu = gpu::Gpu::new()?;
        let surface = window::Surface::new(&gpu, ComHwnd(hwnd), layout.window)?;
        let blur = blur::Blur::new(&gpu)?;
        let material = material::Material::new(&gpu, &layout)?;
        let settings = Settings { dark: !registry_flag("AppsUseLightTheme", false), tint: 0, opacity: 0.55, blur: 40.0, noise: true };
        let glass = excluded && registry_flag("EnableTransparency", true);
        let look = settings.look(glass);
        APP.set(Some(App {
            hwnd, gpu, surface, blur, material, capture: None, layout, settings, look, glass,
            dirty: true,
            words_changed: true,
            clear: area,
            last_tick: Instant::now(),
            dump,
            stats,
        }));
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        SetTimer(hwnd, 1, 10, None);
        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&msg);
        }
        APP.set(None);
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("acrylic: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_stays_clear_of_the_bars() {
        let area = RECT { left: 0, top: 0, right: 1920, bottom: 1032 };
        assert_eq!(keep_inside((100, 900), (400, 300), area), (100, 732));
        assert_eq!(keep_inside((-50, -9), (400, 300), area), (0, 0));
        assert_eq!(keep_inside((1900, 10), (400, 300), area), (1520, 10));
    }
}
