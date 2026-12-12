//! Módulo de interface gráfica: tema moderno Dark/Light, HUD flutuante e painel de configurações.

pub mod brand;
pub mod hud;
pub mod settings_drawer;
pub mod telemetry;
pub mod theme;

use crate::capture::device_enum::PixelFormat;
use crate::capture::mpv_engine::AspectRatio;
use crate::config::schema::{
    ColorConfig, DeinterlaceMode, DisplayMode, ReplayConfig, ShaderPreset, ThemeMode,
};

/// Margem externa padrão dos elementos flutuantes (HUD e painel lateral).
pub const DRAWER_MARGIN: f32 = 14.0;

/// Duração padrão da animação de abertura/fechamento do overlay `Tab` (em segundos).
pub const OVERLAY_ANIMATION_SECS: f32 = 0.22;

/// Ações desacopladas emitidas pelos componentes de UI e executadas pelo `CaptureViewerApp`.
///
/// Nenhum módulo em `src/ui/` acessa `MpvEngine` ou `AudioEngine` diretamente.
#[derive(Debug, Clone, PartialEq)]
pub enum UiAction {
    CloseOverlay,
    RescanDevices,
    SelectVideoFormat {
        device_id: String,
        friendly_name: String,
        width: u32,
        height: u32,
        fps: f32,
        pixel_format: PixelFormat,
    },
    SetAspectRatio(AspectRatio),
    SetShaderPreset(ShaderPreset),
    SetAntiAliasing(bool),
    SetOverscanPercent(f32),
    SetDeinterlace(DeinterlaceMode),
    ApplyProfile(String),
    SaveCurrentAsProfile(String),
    UpdateActiveProfile,
    DeleteProfile(String),
    UpdateColorSettings(ColorConfig),
    ResetColorSettings,
    SetAudioEnabled(bool),
    SelectAudioDevices {
        input: Option<String>,
        output: Option<String>,
    },
    SetVolume(f32),
    ToggleMute,
    SetAudioBufferMs(u32),
    SetAudioDelayOffsetMs(i32),
    ResetAudio,
    RestartStream,
    SetDisplayMode(DisplayMode),
    SetTheme(ThemeMode),
    ToggleAlwaysOnTop,
    SetPreventSleep(bool),
    SetAutoReconnect(bool),
    ToggleTelemetry,
    SetShowFpsCounter(bool),
    CaptureScreenshot,
    ToggleRecording,
    SetDiscordFriendlyTitle(bool),
    CheckForUpdates,
    StartUpdateDownload,
    SetAutoCheckUpdates(bool),
    SetReplayEnabled(bool),
    UpdateReplayConfig(ReplayConfig),
    SaveReplayClip,
    OpenClipsFolder,
}

/// Curva de easing cúbica *ease-out* (`0.0..=1.0` -> `0.0..=1.0`) para animações fluidas.
#[inline]
pub fn ease_out_cubic(t: f32) -> f32 {
    let x = t.clamp(0.0, 1.0);
    let inv = 1.0 - x;
    1.0 - inv * inv * inv
}

/// Calcula o deslocamento horizontal (`dx >= 0`) do painel lateral a partir da borda direita.
///
/// - Em `progress = 0.0`, retorna `drawer_width + DRAWER_MARGIN` (totalmente fora da viewport).
/// - Em `progress = 1.0`, retorna `0.0` (encaixado na margem direita da viewport).
#[inline]
pub fn drawer_offset_x(progress: f32, drawer_width: f32) -> f32 {
    let p = progress.clamp(0.0, 1.0);
    let travel = drawer_width.max(0.0) + DRAWER_MARGIN;
    (1.0 - p) * travel
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ease_out_cubic_respects_bounds_monotonicity_and_curve() {
        assert_eq!(ease_out_cubic(-0.5), 0.0);
        assert_eq!(ease_out_cubic(0.0), 0.0);
        assert_eq!(ease_out_cubic(1.0), 1.0);
        assert_eq!(ease_out_cubic(1.5), 1.0);

        let mid = ease_out_cubic(0.5);
        assert!(
            mid > 0.5 && (mid - 0.875).abs() < 1e-6,
            "esperado ease_out_cubic(0.5) == 0.875, obtido {mid}"
        );

        let mut prev = 0.0_f32;
        for step in 1..=20 {
            let t = step as f32 / 20.0;
            let val = ease_out_cubic(t);
            assert!(val >= prev, "ease_out_cubic deve ser monotônica crescente");
            prev = val;
        }
    }

    #[test]
    fn drawer_offset_x_slides_from_offscreen_to_docked_margin() {
        let width = 380.0_f32;
        let closed = drawer_offset_x(0.0, width);
        assert!(
            closed >= width + DRAWER_MARGIN - 1e-4,
            "em progress=0.0 o painel deve estar totalmente fora da tela: {closed}"
        );

        let open = drawer_offset_x(1.0, width);
        assert!(
            open.abs() < 1e-5,
            "em progress=1.0 o deslocamento deve ser 0.0 (encaixado na margem): {open}"
        );

        let mid = drawer_offset_x(0.5, width);
        assert!(mid > 0.0 && mid < closed);
    }
}
