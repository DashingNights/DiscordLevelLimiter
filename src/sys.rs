use crate::dsp::Params;
use serde::{Deserialize, Serialize};
use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::sync::Arc;
use tray_icon::menu::{Menu, MenuEvent, MenuEventHandler, MenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HWND, LPARAM};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumThreadWindows, GetWindowTextW, IsIconic, SW_HIDE, SW_RESTORE, SW_SHOW, SW_SHOWNORMAL, SetForegroundWindow,
    ShowWindow,
};
use windows::core::{BOOL, HSTRING, PCWSTR, w};

pub const APP_NAME: &str = "LevelLimiting";
pub const VB_CABLE_URL: &str = "https://vb-audio.com/Cable/";

/// Opens a file or URL with its default program.
pub fn open(target: &str) -> Result<(), String> {
    let r =
        unsafe { ShellExecuteW(None, w!("open"), &HSTRING::from(target), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) };
    // ShellExecuteW returns a value above 32 on success.
    if r.0 as isize > 32 { Ok(()) } else { Err(format!("code {}", r.0 as isize)) }
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub input_id: Option<String>,
    pub output_id: Option<String>,
    pub buffer_ms: u32,
    pub params: Params,
    pub start_minimized: bool,
    pub close_to_tray: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            input_id: None,
            output_id: None,
            buffer_ms: 10,
            params: Params::default(),
            start_minimized: false,
            close_to_tray: true,
        }
    }
}

fn config_path() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("APPDATA")?).join(APP_NAME).join("config.json"))
}

impl AppConfig {
    /// Clamps every number to its UI range (main.rs sliders, eq_view.rs) and replaces NaN or
    /// infinity with the default, as a hand-edited `mid_q` of 0 fills the filter state with NaN.
    pub fn sanitized(mut self) -> Self {
        fn fix(v: &mut f32, range: RangeInclusive<f32>, default: f32) {
            *v = if v.is_finite() { v.clamp(*range.start(), *range.end()) } else { default };
        }
        let d = Params::default();
        let p = &mut self.params;
        self.buffer_ms = self.buffer_ms.clamp(10, 40);
        fix(&mut p.gate.threshold_db, -80.0..=-20.0, d.gate.threshold_db);
        fix(&mut p.gate.range_db, -60.0..=0.0, d.gate.range_db);
        fix(&mut p.gate.hold_ms, 0.0..=500.0, d.gate.hold_ms);
        fix(&mut p.gate.release_ms, 10.0..=1000.0, d.gate.release_ms);
        // 0 Hz means off.
        let lc = &mut p.eq.low_cut_hz;
        *lc = if !lc.is_finite() { d.eq.low_cut_hz } else if *lc <= 0.0 { 0.0 } else { lc.clamp(20.0, 500.0) };
        fix(&mut p.eq.low_shelf_db, -15.0..=15.0, d.eq.low_shelf_db);
        fix(&mut p.eq.low_shelf_hz, 50.0..=1000.0, d.eq.low_shelf_hz);
        fix(&mut p.eq.mid_db, -15.0..=15.0, d.eq.mid_db);
        fix(&mut p.eq.mid_hz, 200.0..=8000.0, d.eq.mid_hz);
        fix(&mut p.eq.mid_q, 0.3..=5.0, d.eq.mid_q);
        fix(&mut p.eq.high_shelf_db, -15.0..=15.0, d.eq.high_shelf_db);
        fix(&mut p.eq.high_shelf_hz, 1000.0..=16000.0, d.eq.high_shelf_hz);
        fix(&mut p.comp.threshold_db, -60.0..=0.0, d.comp.threshold_db);
        fix(&mut p.comp.ratio, 1.0..=20.0, d.comp.ratio);
        fix(&mut p.comp.knee_db, 0.0..=24.0, d.comp.knee_db);
        fix(&mut p.comp.attack_ms, 0.1..=100.0, d.comp.attack_ms);
        fix(&mut p.comp.release_ms, 10.0..=1000.0, d.comp.release_ms);
        fix(&mut p.comp.makeup_db, 0.0..=30.0, d.comp.makeup_db);
        fix(&mut p.limiter.ceiling_db, -30.0..=0.0, d.limiter.ceiling_db);
        fix(&mut p.limiter.release_ms, 10.0..=2000.0, d.limiter.release_ms);
        fix(&mut p.output_gain_db, -20.0..=20.0, d.output_gain_db);
        self
    }
}

/// A missing or unreadable file gives the defaults: a bad file must not stop the app.
pub fn load_config() -> AppConfig {
    config_path()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice::<AppConfig>(&b).ok())
        .unwrap_or_default()
        .sanitized()
}

/// Writes a temp file and renames it over the old one, so a crash never leaves a truncated file.
pub fn save_config(c: &AppConfig) -> std::io::Result<()> {
    let path = config_path().ok_or_else(|| std::io::Error::other("APPDATA is not set"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(c)?)?;
    std::fs::rename(&tmp, &path)
}

const RUN_KEY: windows::core::PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");

pub fn autostart_enabled() -> bool {
    let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, w!("LevelLimiting"), RRF_RT_REG_SZ, None, None, None) };
    r == ERROR_SUCCESS
}

pub fn set_autostart(on: bool) -> Result<(), String> {
    let r = if on {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let value: Vec<u16> = format!("\"{}\"", exe.display()).encode_utf16().chain([0]).collect();
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                w!("LevelLimiting"),
                REG_SZ.0,
                Some(value.as_ptr().cast()),
                (value.len() * 2) as u32,
            )
        }
    } else {
        match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, w!("LevelLimiting")) } {
            ERROR_FILE_NOT_FOUND => ERROR_SUCCESS,
            r => r,
        }
    };
    r.ok().map_err(|e| e.message())
}

unsafe extern "system" fn match_title(hwnd: HWND, found: LPARAM) -> BOOL {
    let mut buf = [0u16; 64];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) } as usize;
    if String::from_utf16_lossy(&buf[..n]) == APP_NAME {
        unsafe { *(found.0 as *mut isize) = hwnd.0 as isize };
        return false.into();
    }
    true.into()
}

/// The main window's HWND, found among this thread's windows by title.
/// eframe built with glow exposes the handle only through `raw-window-handle` traits,
/// which this crate cannot name without adding that crate.
pub fn find_main_window() -> isize {
    let mut found: isize = 0;
    unsafe {
        let _ = EnumThreadWindows(GetCurrentThreadId(), Some(match_title), LPARAM(&mut found as *mut isize as isize));
    }
    found
}

pub fn show_window(hwnd: isize) {
    let h = HWND(hwnd as *mut _);
    unsafe {
        let _ = ShowWindow(h, if IsIconic(h).as_bool() { SW_RESTORE } else { SW_SHOW });
        let _ = SetForegroundWindow(h);
    }
}

pub fn hide_window(hwnd: isize) {
    unsafe {
        let _ = ShowWindow(HWND(hwnd as *mut _), SW_HIDE);
    }
}

pub const ICON_SIZE: u32 = 32;

/// A rounded dark square with three green level bars.
pub fn icon_rgba() -> Vec<u8> {
    let s = ICON_SIZE as i32;
    let mut px = Vec::with_capacity((s * s * 4) as usize);
    for y in 0..s {
        for x in 0..s {
            let (cx, cy) = ((x - 6).min(s - 7 - x).min(0), (y - 6).min(s - 7 - y).min(0));
            let inside = cx * cx + cy * cy <= 36;
            let bar = [(7, 8), (14, 14), (21, 20)].iter().any(|&(x0, h)| (x0..x0 + 4).contains(&x) && y >= 26 - h && y < 26);
            let c = match (inside, bar) {
                (false, _) => [0, 0, 0, 0],
                (true, true) => [90, 210, 130, 255],
                (true, false) => [38, 42, 52, 255],
            };
            px.extend_from_slice(&c);
        }
    }
    px
}

/// Builds the tray icon and installs handlers that run in winit's message pump,
/// so they work while the window is hidden and eframe is not calling `ui()`.
pub fn create_tray(hwnd: isize, ctx: eframe::egui::Context) -> Result<TrayIcon, String> {
    let show = MenuItem::with_id("show", "Show LevelLimiting", true, None);
    let quit = MenuItem::with_id("quit", "Quit", true, None);
    let menu = Menu::with_items(&[&show, &quit]).map_err(|e| e.to_string())?;
    let icon = Icon::from_rgba(icon_rgba(), ICON_SIZE, ICON_SIZE).map_err(|e| e.to_string())?;

    let ctx2 = ctx.clone();
    TrayIconEvent::set_event_handler(Some(move |e| {
        if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
            show_window(hwnd);
            ctx2.request_repaint();
        }
    }));
    let on_menu: MenuEventHandler = Arc::new(move |e: MenuEvent| {
        if e.id == "quit" {
            std::process::exit(0);
        } else if e.id == "show" {
            show_window(hwnd);
            ctx.request_repaint();
        }
    });
    MenuEvent::set_event_handler(Some(on_menu));

    TrayIconBuilder::new()
        .with_icon(icon)
        .with_tooltip(APP_NAME)
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .build()
        .map_err(|e| e.to_string())
}
