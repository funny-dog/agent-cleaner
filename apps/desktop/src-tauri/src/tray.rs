use crate::commands::refresh_overview_from_config;
use cleaner_core::config::load_config;
use cleaner_core::types::{CleanerContext, Language};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder, WindowEvent,
};

pub const MAIN_TRAY_ID: &str = "main-tray";
pub const TRAY_OPENED_EVENT: &str = "cleaner://tray-opened";
const TRAY_POPOVER_WIDTH: f64 = 360.0;
const TRAY_POPOVER_HEIGHT: f64 = 452.0;
const POPOVER_REOPEN_SUPPRESS_WINDOW: Duration = Duration::from_millis(250);

/// Tracks when the tray popover was last hidden by focus-loss so a left-click
/// on the tray icon (especially on Windows, where blur fires right before the
/// tray click event) closes the popover instead of immediately reopening it.
#[derive(Default)]
pub struct TrayPopoverState(pub Mutex<Option<Instant>>);

pub fn should_suppress_reopen(last_hidden_at: Option<Instant>, now: Instant) -> bool {
    last_hidden_at
        .and_then(|t| now.checked_duration_since(t))
        .is_some_and(|elapsed| elapsed < POPOVER_REOPEN_SUPPRESS_WINDOW)
}

pub fn tray_menu_labels(lang: Language) -> (&'static str, &'static str, &'static str) {
    match lang {
        Language::Zh => ("打开主面板", "立即重新扫描", "退出 Agent Cleaner"),
        Language::En => ("Open Dashboard", "Rescan Now", "Quit Agent Cleaner"),
    }
}

fn build_tray_menu(app: &AppHandle, lang: Language) -> tauri::Result<Menu<tauri::Wry>> {
    let (open_label, rescan_label, quit_label) = tray_menu_labels(lang);
    let open_item = MenuItem::with_id(app, "open_dashboard", open_label, true, None::<&str>)?;
    let rescan_item = MenuItem::with_id(app, "rescan_now", rescan_label, true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let quit_item = MenuItem::with_id(app, "quit", quit_label, true, None::<&str>)?;
    Menu::with_items(app, &[&open_item, &rescan_item, &sep, &quit_item])
}

pub fn update_tray_menu(app: &AppHandle, lang: Language) {
    if let Some(tray) = app.tray_by_id(MAIN_TRAY_ID) {
        if let Ok(menu) = build_tray_menu(app, lang) {
            let _ = tray.set_menu(Some(menu));
        }
    }
}

pub fn format_compact_bytes(bytes: u64) -> String {
    if bytes == 0 {
        return "0 B".to_string();
    }
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut val = bytes as f64;
    let mut idx = 0;
    while val >= 1024.0 && idx < UNITS.len() - 1 {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{bytes} B")
    } else {
        format!("{val:.1} {}", UNITS[idx])
    }
}

pub fn update_tray_summary(app: &AppHandle, reclaimable_bytes: u64, orphan_mcp_count: usize) {
    if let Some(tray) = app.tray_by_id(MAIN_TRAY_ID) {
        let size_str = format_compact_bytes(reclaimable_bytes);
        let compact = if orphan_mcp_count > 0 {
            format!("{size_str} · {orphan_mcp_count} MCP")
        } else {
            size_str
        };
        let tooltip = format!("Agent Cleaner · {compact}");
        #[cfg(target_os = "macos")]
        {
            let _ = tray.set_title(Some(&compact));
        }
        let _ = tray.set_tooltip(Some(&tooltip));
    }
}

pub fn open_dashboard_window(app: &AppHandle) -> tauri::Result<()> {
    if let Some(win) = app.get_webview_window("dashboard") {
        let _ = win.unminimize();
        win.show()?;
        win.set_focus()?;
        return Ok(());
    }

    // Create dashboard WebView on demand; closing it destroys the WebView to free RAM.
    WebviewWindowBuilder::new(app, "dashboard", WebviewUrl::App("index.html".into()))
        .title("Agent Cleaner")
        .inner_size(1080.0, 720.0)
        .min_inner_size(860.0, 580.0)
        .center()
        .build()?;
    Ok(())
}

/// Compute physical top-left coordinates for the tray popover, clamped to the target
/// monitor's usable work area (excluding macOS menu bar/notch/Dock and Windows bottom,
/// top, left, or right taskbars) across Retina and Windows DPI scaling.
pub fn calculate_popover_position(
    click_pos: PhysicalPosition<f64>,
    work_area_pos: PhysicalPosition<i32>,
    work_area_size: PhysicalSize<u32>,
    scale_factor: f64,
    logical_width: f64,
    logical_height: f64,
) -> PhysicalPosition<i32> {
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let pop_w = logical_width * scale;
    let pop_h = logical_height * scale;
    let margin = 12.0 * scale;

    let work_left = work_area_pos.x as f64;
    let work_top = work_area_pos.y as f64;
    let work_right = work_left + work_area_size.width as f64;
    let work_bottom = work_top + work_area_size.height as f64;
    let work_mid_y = work_top + (work_area_size.height as f64) / 2.0;

    let max_x = (work_right - pop_w - margin).max(work_left + margin);
    let x = (click_pos.x - pop_w / 2.0).clamp(work_left + margin, max_x);

    let max_y = (work_bottom - pop_h - margin).max(work_top + margin);
    let raw_y = if click_pos.y > work_mid_y {
        // Bottom taskbar (typical Windows): open popover above the tray icon / taskbar.
        click_pos.y - pop_h - margin
    } else {
        // Top menu bar (macOS or top taskbar): open popover below the tray icon / menu bar.
        click_pos.y + margin
    };
    let y = raw_y.clamp(work_top + margin, max_y);

    PhysicalPosition::new(x.round() as i32, y.round() as i32)
}

fn position_tray_popover(app: &AppHandle, win: &WebviewWindow, click_pos: PhysicalPosition<f64>) {
    let monitors = app.available_monitors().ok().unwrap_or_default();
    let target_monitor = monitors
        .iter()
        .find(|m| {
            let p = m.position();
            let s = m.size();
            let left = p.x as f64;
            let top = p.y as f64;
            let right = left + s.width as f64;
            let bottom = top + s.height as f64;
            click_pos.x >= left && click_pos.x < right && click_pos.y >= top && click_pos.y < bottom
        })
        .or_else(|| {
            monitors.iter().find(|m| {
                let p = m.position();
                let s = m.size();
                let left = p.x as f64;
                let top = p.y as f64;
                let right = left + s.width as f64;
                let bottom = top + s.height as f64;
                click_pos.x >= left
                    && click_pos.x <= right
                    && click_pos.y >= top
                    && click_pos.y <= bottom
            })
        })
        .cloned()
        .or_else(|| app.primary_monitor().ok().flatten());

    if let Some(monitor) = target_monitor {
        let work_area = monitor.work_area();
        let pos = calculate_popover_position(
            click_pos,
            work_area.position,
            work_area.size,
            monitor.scale_factor(),
            TRAY_POPOVER_WIDTH,
            TRAY_POPOVER_HEIGHT,
        );
        let _ = win.set_position(pos);
    } else {
        let scale = win.scale_factor().unwrap_or(1.0);
        let x = (click_pos.x - (TRAY_POPOVER_WIDTH * scale) / 2.0).max(16.0) as i32;
        #[cfg(windows)]
        let y = (click_pos.y - TRAY_POPOVER_HEIGHT * scale - 12.0 * scale).max(16.0) as i32;
        #[cfg(not(windows))]
        let y = (click_pos.y + 12.0 * scale).max(24.0) as i32;
        let _ = win.set_position(PhysicalPosition::new(x, y));
    }
}

fn toggle_tray_popover(app: &AppHandle, click_pos: Option<PhysicalPosition<f64>>) {
    if let Some(win) = app.get_webview_window("tray") {
        if win.is_visible().unwrap_or(false) {
            if let Ok(mut guard) = app.state::<TrayPopoverState>().0.lock() {
                *guard = None;
            }
            let _ = win.hide();
            return;
        }
        if let Ok(mut guard) = app.state::<TrayPopoverState>().0.lock() {
            if should_suppress_reopen(*guard, Instant::now()) {
                *guard = None;
                return;
            }
            *guard = None;
        }
        if let Some(pos) = click_pos {
            position_tray_popover(app, &win, pos);
        }
        let _ = win.show();
        let _ = win.set_focus();
        let _ = win.emit(TRAY_OPENED_EVENT, ());
        return;
    }

    let builder =
        WebviewWindowBuilder::new(app, "tray", WebviewUrl::App("index.html?view=tray".into()))
            .title("Agent Cleaner Tray")
            .inner_size(TRAY_POPOVER_WIDTH, TRAY_POPOVER_HEIGHT)
            .resizable(false)
            .decorations(false)
            .always_on_top(true)
            .skip_taskbar(true)
            .visible(false);

    if let Ok(win) = builder.build() {
        if let Some(pos) = click_pos {
            position_tray_popover(app, &win, pos);
        }
        let win_clone = win.clone();
        let app_clone = app.clone();
        win.on_window_event(move |event| {
            if let WindowEvent::Focused(false) = event {
                if win_clone.is_visible().unwrap_or(false) {
                    if let Ok(mut guard) = app_clone.state::<TrayPopoverState>().0.lock() {
                        *guard = Some(Instant::now());
                    }
                    let _ = win_clone.hide();
                }
            }
        });
        let _ = win.show();
        let _ = win.set_focus();
    }
}

pub fn setup_tray(app: &AppHandle) -> tauri::Result<()> {
    let initial_lang = load_config(&CleanerContext::default()).lang;
    let menu = build_tray_menu(app, initial_lang)?;

    let mut builder = TrayIconBuilder::with_id(MAIN_TRAY_ID)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .tooltip("Agent Cleaner")
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open_dashboard" => {
                let _ = open_dashboard_window(app);
            }
            "rescan_now" => {
                let handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    let _ = refresh_overview_from_config(&handle, true).await;
                });
            }
            "quit" => {
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                position,
                ..
            } = event
            {
                toggle_tray_popover(tray.app_handle(), Some(position));
            }
        });

    #[cfg(target_os = "macos")]
    {
        builder = builder.title("Agent Cleaner");
    }

    if let Some(icon) = app.default_window_icon().cloned() {
        builder = builder.icon(icon);
    }

    builder.build(app)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn popover_clamps_to_macos_retina_top_right_below_notch_menubar() {
        // 1512x982 logical @ 2x = 3024x1964 physical; notch menu bar = 74px, Dock = 140px
        // => work_area = (0, 74) size (3024, 1750)
        let pos = calculate_popover_position(
            PhysicalPosition::new(2950.0, 36.0),
            PhysicalPosition::new(0, 74),
            PhysicalSize::new(3024, 1750),
            2.0,
            360.0,
            452.0,
        );
        // Should clamp within right edge (3024 - 720 - 24 = 2280) and below menu bar (74 + 24 = 98)
        assert_eq!(pos.x, 2280);
        assert_eq!(pos.y, 98);
    }

    #[test]
    fn popover_opens_above_windows_150_dpi_bottom_taskbar_without_overlap() {
        // 1920x1080 physical @ 1.5x DPI, bottom taskbar 72px => work_area = (0, 0) size (1920, 1008)
        let pos = calculate_popover_position(
            PhysicalPosition::new(1820.0, 1050.0),
            PhysicalPosition::new(0, 0),
            PhysicalSize::new(1920, 1008),
            1.5,
            360.0,
            452.0,
        );
        // pop_w = 540, pop_h = 678, margin = 18
        // max_x = 1920 - 540 - 18 = 1362
        // max_y = 1008 - 678 - 18 = 312 (clears taskbar cleanly with 18px gap)
        assert_eq!(pos.x, 1362);
        assert_eq!(pos.y, 312);
        assert!(pos.y + 678 <= 1008 - 18);
    }

    #[test]
    fn popover_avoids_windows_right_taskbar() {
        // 1920x1080 @ 1.5x, right taskbar 100px => work_area = (0, 0) size (1820, 1080)
        let pos = calculate_popover_position(
            PhysicalPosition::new(1870.0, 980.0),
            PhysicalPosition::new(0, 0),
            PhysicalSize::new(1820, 1080),
            1.5,
            360.0,
            452.0,
        );
        // max_x = 1820 - 540 - 18 = 1262 (stays cleanly left of right taskbar)
        assert_eq!(pos.x, 1262);
        assert!(pos.x + 540 <= 1820 - 18);
    }

    #[test]
    fn popover_handles_negative_secondary_monitor_coords() {
        // Secondary monitor to the left of primary: x in [-1920, 0), top bar 25px
        let pos = calculate_popover_position(
            PhysicalPosition::new(-1850.0, 12.0),
            PhysicalPosition::new(-1920, 25),
            PhysicalSize::new(1920, 1055),
            1.0,
            360.0,
            452.0,
        );
        // Clamped to left edge: -1920 + 12 = -1908; below top bar: 25 + 12 = 37
        assert_eq!(pos.x, -1908);
        assert_eq!(pos.y, 37);
    }

    #[test]
    fn tray_menu_labels_match_language() {
        let (zh_open, zh_rescan, zh_quit) = tray_menu_labels(Language::Zh);
        assert!(zh_open.contains("面板"));
        assert!(zh_rescan.contains("扫描"));
        assert!(zh_quit.contains("退出"));

        let (en_open, en_rescan, en_quit) = tray_menu_labels(Language::En);
        assert_eq!(en_open, "Open Dashboard");
        assert_eq!(en_rescan, "Rescan Now");
        assert_eq!(en_quit, "Quit Agent Cleaner");
    }

    #[test]
    fn suppress_reopen_blocks_rapid_windows_blur_click_race() {
        let t0 = Instant::now();
        assert!(!should_suppress_reopen(None, t0));
        assert!(should_suppress_reopen(
            Some(t0),
            t0 + Duration::from_millis(80)
        ));
        assert!(!should_suppress_reopen(
            Some(t0),
            t0 + Duration::from_millis(300)
        ));
    }
}
