//! Módulo de integrações específicas do Windows: Wake Lock, monitor USB, bounds de monitor,
//! bootstrapper da `libmpv-2.dll` e auto-updater via GitHub Releases.

pub mod runtime_bootstrap;
pub mod updater;
pub mod usb_monitor;
pub mod wakelock;

/// Retângulo lógico (`x, y, width, height`) de um monitor para posicionamento BorderlessWindowed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MonitorRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// Consulta os limites completos do monitor atual (em pontos lógicos `egui`) via Win32
/// `MonitorFromWindow` / `MonitorFromPoint` + `GetMonitorInfoW`, garantindo funcionamento
/// em setups multi-monitor.
#[cfg(target_os = "windows")]
pub fn current_monitor_rect_logical(
    pixels_per_point: f32,
    window_center_logical: Option<(f32, f32)>,
) -> Option<MonitorRect> {
    use std::mem::size_of;
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, MONITORINFO,
        MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId,
    };

    let scale = if pixels_per_point.is_finite() && pixels_per_point > 0.1 {
        pixels_per_point
    } else {
        1.0
    };

    let hmonitor = unsafe {
        let fg = GetForegroundWindow();
        let mut fg_pid = 0_u32;
        if !fg.0.is_null() {
            let _ = GetWindowThreadProcessId(fg, Some(&mut fg_pid));
        }

        if !fg.0.is_null() && fg_pid == std::process::id() {
            MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST)
        } else if let Some((cx, cy)) = window_center_logical {
            let pt = POINT {
                x: (cx * scale).round() as i32,
                y: (cy * scale).round() as i32,
            };
            MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST)
        } else if !fg.0.is_null() {
            MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST)
        } else {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST)
        }
    };

    if hmonitor.0.is_null() {
        return None;
    }

    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };

    let ok = unsafe { GetMonitorInfoW(hmonitor, &mut info).as_bool() };
    if !ok {
        return None;
    }

    let rect = info.rcMonitor;
    let width_px = rect.right.saturating_sub(rect.left);
    let height_px = rect.bottom.saturating_sub(rect.top);
    if width_px <= 0 || height_px <= 0 {
        return None;
    }

    Some(MonitorRect {
        x: rect.left as f32 / scale,
        y: rect.top as f32 / scale,
        width: width_px as f32 / scale,
        height: height_px as f32 / scale,
    })
}

#[cfg(not(target_os = "windows"))]
pub fn current_monitor_rect_logical(
    _pixels_per_point: f32,
    _window_center_logical: Option<(f32, f32)>,
) -> Option<MonitorRect> {
    None
}
