use crate::audio::passthrough::{AudioStatus, AudioTelemetrySnapshot};
use crate::capture::mpv_engine::VideoTelemetrySnapshot;
use crate::replay::engine::ReplayStatus;
use crate::ui::theme::{with_alpha, UiPalette, RADIUS_PANEL, RADIUS_PILL};
use crate::ui::{ease_out_cubic, DRAWER_MARGIN};
use eframe::egui::{self, Frame, Order, RichText, Rounding, Stroke, Vec2};
use std::time::{Duration, Instant};

const TOAST_HOLD_SECS: f32 = 2.0;
const TOAST_FADE_SECS: f32 = 0.5;
const TOAST_TOTAL_SECS: f32 = TOAST_HOLD_SECS + TOAST_FADE_SECS;

/// Converte uma contagem de frames de áudio para milissegundos, protegendo contra `sample_rate == 0`.
pub fn frames_to_ms(frames: usize, sample_rate: u32) -> f32 {
    if sample_rate == 0 {
        return 0.0;
    }
    ((frames as f64) * 1000.0_f64 / f64::from(sample_rate)) as f32
}

/// Formata duração de gravação (`MM:SS` abaixo de 1h; `HH:MM:SS` a partir de 1h).
pub fn format_rec_duration(secs: u64) -> String {
    let hours = secs / 3_600;
    let minutes = (secs % 3_600) / 60;
    let seconds = secs % 60;
    if hours > 0 {
        format!("{hours:02}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

/// Snapshot somente-leitura exibido no HUD de telemetria (`F3`).
pub struct TelemetryHudInput<'a> {
    pub video: &'a VideoTelemetrySnapshot,
    pub fallback_video_size: (u32, u32),
    pub fallback_pixel_format: Option<&'a str>,
    pub audio: &'a AudioTelemetrySnapshot,
    pub audio_status: &'a AudioStatus,
    pub audio_enabled: bool,
    pub audio_muted: bool,
    pub replay_status: &'a ReplayStatus,
    pub overlay_progress: f32,
}

/// Severidade visual do toast flutuante não-bloqueante.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Success,
    Info,
    Error,
}

struct ActiveToast {
    message: String,
    kind: ToastKind,
    shown_at: Instant,
}

/// Gerenciador leve de notificações flutuantes com fade-out automático (~2.5 s).
#[derive(Default)]
pub struct ToastState {
    active: Option<ActiveToast>,
}

impl ToastState {
    pub fn show(&mut self, kind: ToastKind, message: impl Into<String>) {
        self.active = Some(ActiveToast {
            message: message.into(),
            kind,
            shown_at: Instant::now(),
        });
    }

    pub fn show_success(&mut self, message: impl Into<String>) {
        self.show(ToastKind::Success, message);
    }

    pub fn show_info(&mut self, message: impl Into<String>) {
        self.show(ToastKind::Info, message);
    }

    pub fn show_error(&mut self, message: impl Into<String>) {
        self.show(ToastKind::Error, message);
    }

    /// Renderiza o toast na parte inferior central com `interactable(false)` e fade-out suave.
    pub fn render(&mut self, ctx: &egui::Context, palette: &UiPalette) {
        let Some(toast) = &self.active else {
            return;
        };

        let elapsed = toast.shown_at.elapsed().as_secs_f32();
        if elapsed >= TOAST_TOTAL_SECS {
            self.active = None;
            return;
        }

        let alpha = if elapsed <= TOAST_HOLD_SECS {
            let remaining_hold = (TOAST_HOLD_SECS - elapsed).max(0.05);
            ctx.request_repaint_after(Duration::from_secs_f32(remaining_hold));
            1.0_f32
        } else {
            ctx.request_repaint();
            let fade_t = ((elapsed - TOAST_HOLD_SECS) / TOAST_FADE_SECS).clamp(0.0, 1.0);
            1.0 - ease_out_cubic(fade_t)
        };

        let dot_color = match toast.kind {
            ToastKind::Success => palette.success,
            ToastKind::Info => palette.accent,
            ToastKind::Error => palette.accent_crab,
        };

        let frame = Frame::none()
            .fill(with_alpha(palette.hud_bg, alpha * 0.96))
            .stroke(Stroke::new(1.0_f32, with_alpha(palette.border_strong, alpha)))
            .rounding(Rounding::same(RADIUS_PILL))
            .inner_margin(egui::Margin::symmetric(16.0, 8.5))
            .shadow(egui::epaint::Shadow {
                offset: Vec2::new(0.0, 6.0),
                blur: 18.0,
                spread: 0.0,
                color: with_alpha(palette.shadow, alpha),
            });

        egui::Area::new(egui::Id::new("capture_viewer_toast"))
            .order(Order::Foreground)
            .anchor(egui::Align2::CENTER_BOTTOM, Vec2::new(0.0, -22.0))
            .interactable(false)
            .show(ctx, |ui| {
                frame.show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let (dot_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(9.0), egui::Sense::hover());
                        ui.painter().circle_filled(
                            dot_rect.center(),
                            4.0,
                            with_alpha(dot_color, alpha),
                        );
                        ui.label(
                            RichText::new(&toast.message)
                                .size(12.5)
                                .color(with_alpha(palette.text_primary, alpha)),
                        );
                    });
                });
            });
    }
}

/// Renderiza o HUD compacto de telemetria (`F3`) no canto superior esquerdo sem capturar cliques.
pub fn render_telemetry_hud(
    ctx: &egui::Context,
    palette: &UiPalette,
    input: &TelemetryHudInput<'_>,
) {
    let eased_overlay = ease_out_cubic(input.overlay_progress);
    let y_offset = DRAWER_MARGIN + eased_overlay * 58.0;

    let frame = Frame::none()
        .fill(with_alpha(palette.hud_bg, 0.92))
        .stroke(Stroke::new(1.0_f32, with_alpha(palette.border_strong, 0.9)))
        .rounding(Rounding::same(RADIUS_PANEL))
        .inner_margin(egui::Margin::symmetric(12.0, 9.0))
        .shadow(egui::epaint::Shadow {
            offset: Vec2::new(0.0, 6.0),
            blur: 16.0,
            spread: 0.0,
            color: with_alpha(palette.shadow, 0.65),
        });

    let (w, h) = if input.video.width > 0 && input.video.height > 0 {
        (input.video.width, input.video.height)
    } else {
        input.fallback_video_size
    };

    let fps = if input.video.estimated_fps > 0.1 {
        input.video.estimated_fps
    } else {
        input.video.container_fps
    };

    let pixfmt = if !input.video.pixel_format.trim().is_empty() {
        input.video.pixel_format.to_uppercase()
    } else {
        input
            .fallback_pixel_format
            .unwrap_or("—")
            .to_uppercase()
    };

    let drops_color = if input.video.dropped_frames <= 0 {
        palette.text_secondary
    } else if input.video.dropped_frames <= 5 {
        palette.warning
    } else {
        palette.accent_crab
    };

    egui::Area::new(egui::Id::new("capture_viewer_telemetry_hud"))
        .order(Order::Foreground)
        .anchor(egui::Align2::LEFT_TOP, Vec2::new(DRAWER_MARGIN, y_offset))
        .interactable(false)
        .show(ctx, |ui| {
            frame.show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 3.0;

                // Linha 1: Vídeo (resolução, FPS, pixel format, drops)
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("VÍDEO")
                            .monospace()
                            .strong()
                            .size(10.5)
                            .color(palette.accent),
                    );
                    let res_str = if w > 0 && h > 0 {
                        format!("{w}x{h}")
                    } else {
                        "—".to_string()
                    };
                    let fps_str = if fps > 0.1 {
                        format!("{fps:.1} fps")
                    } else {
                        "— fps".to_string()
                    };
                    ui.label(
                        RichText::new(format!("{res_str} • {fps_str} • {pixfmt}"))
                            .monospace()
                            .size(11.5)
                            .color(palette.text_primary),
                    );
                    ui.label(
                        RichText::new(format!("• Drops: {}", input.video.dropped_frames))
                            .monospace()
                            .size(11.5)
                            .color(drops_color),
                    );
                });

                // Linha 2: Áudio WASAPI (preenchimento ms vs alvo, kHz, underruns/overruns/resets)
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("ÁUDIO")
                            .monospace()
                            .strong()
                            .size(10.5)
                            .color(palette.accent),
                    );

                    if !input.audio_enabled {
                        ui.label(
                            RichText::new("Desabilitado")
                                .monospace()
                                .size(11.5)
                                .color(palette.text_secondary),
                        );
                    } else {
                        match input.audio_status {
                            AudioStatus::Running { output_rate, .. } => {
                                let rate = if input.audio.sample_rate > 0 {
                                    input.audio.sample_rate
                                } else {
                                    *output_rate
                                };
                                let filled_ms = frames_to_ms(input.audio.buffered_frames, rate);
                                let target_ms = input.audio.effective_target_ms;
                                let khz = if rate > 0 {
                                    format!("{:.1} kHz", f64::from(rate) / 1000.0)
                                } else {
                                    "— kHz".to_string()
                                };
                                let mute_tag = if input.audio_muted { " • MUTADO" } else { "" };

                                ui.label(
                                    RichText::new(format!(
                                        "{filled_ms:.1} / {target_ms} ms • {khz}{mute_tag}"
                                    ))
                                    .monospace()
                                    .size(11.5)
                                    .color(if input.audio_muted {
                                        palette.warning
                                    } else {
                                        palette.text_primary
                                    }),
                                );

                                let health_color =
                                    if input.audio.underruns > 0 || input.audio.overruns > 0 {
                                        palette.warning
                                    } else {
                                        palette.text_secondary
                                    };
                                ui.label(
                                    RichText::new(format!(
                                        "• UR:{} OR:{} RST:{}",
                                        input.audio.underruns,
                                        input.audio.overruns,
                                        input.audio.resets
                                    ))
                                    .monospace()
                                    .size(11.0)
                                    .color(health_color),
                                );
                            }
                            AudioStatus::Stopped => {
                                ui.label(
                                    RichText::new("Parado")
                                        .monospace()
                                        .size(11.5)
                                        .color(palette.text_secondary),
                                );
                            }
                            AudioStatus::Error(_) => {
                                ui.label(
                                    RichText::new("Erro WASAPI")
                                        .monospace()
                                        .size(11.5)
                                        .color(palette.danger),
                                );
                            }
                        }
                    }
                });

                // Linha 3 (opcional): Replay Buffer quando ativo
                if let ReplayStatus::Buffering {
                    buffered_secs,
                    target_secs,
                    hw_accel,
                    dropped_frames,
                    ..
                } = input.replay_status
                {
                    let shown = (*buffered_secs as u64).min(u64::from(*target_secs));
                    let target = u64::from(*target_secs);
                    let enc_tag = if *hw_accel { "GPU" } else { "SW" };
                    let enc_color = if *hw_accel {
                        palette.text_primary
                    } else {
                        palette.warning
                    };
                    let drop_color = if *dropped_frames == 0 {
                        palette.text_secondary
                    } else {
                        palette.warning
                    };

                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("REPLAY")
                                .monospace()
                                .strong()
                                .size(10.5)
                                .color(palette.accent),
                        );
                        ui.label(
                            RichText::new(format!(
                                "{} / {} • {enc_tag} H.264",
                                format_rec_duration(shown),
                                format_rec_duration(target)
                            ))
                            .monospace()
                            .size(11.5)
                            .color(enc_color),
                        );
                        ui.label(
                            RichText::new(format!("• Drops: {dropped_frames}"))
                                .monospace()
                                .size(11.0)
                                .color(drop_color),
                        );
                    });
                }
            });
        });
}

/// Renderiza a pílula discreta `● REC 00:42` no canto superior direito enquanto grava (mesmo sem F3).
pub fn render_recording_badge(
    ctx: &egui::Context,
    palette: &UiPalette,
    elapsed_secs: u64,
    overlay_progress: f32,
) {
    let eased_overlay = ease_out_cubic(overlay_progress);
    let x_shift = -DRAWER_MARGIN - eased_overlay * 408.0;
    let pulse = if elapsed_secs % 2 == 0 { 1.0_f32 } else { 0.45_f32 };

    let frame = Frame::none()
        .fill(with_alpha(palette.hud_bg, 0.94))
        .stroke(Stroke::new(1.0_f32, with_alpha(palette.accent_crab, 0.88)))
        .rounding(Rounding::same(RADIUS_PILL))
        .inner_margin(egui::Margin::symmetric(12.0, 5.5))
        .shadow(egui::epaint::Shadow {
            offset: Vec2::new(0.0, 4.0),
            blur: 14.0,
            spread: 0.0,
            color: with_alpha(palette.shadow, 0.6),
        });

    egui::Area::new(egui::Id::new("capture_viewer_rec_badge"))
        .order(Order::Foreground)
        .anchor(egui::Align2::RIGHT_TOP, Vec2::new(x_shift, DRAWER_MARGIN))
        .interactable(false)
        .show(ctx, |ui| {
            frame.show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let (dot_rect, _) =
                        ui.allocate_exact_size(Vec2::splat(9.0), egui::Sense::hover());
                    ui.painter().circle_filled(
                        dot_rect.center(),
                        4.2,
                        with_alpha(palette.accent_crab, pulse),
                    );
                    ui.label(
                        RichText::new(format!("REC {}", format_rec_duration(elapsed_secs)))
                            .monospace()
                            .strong()
                            .size(12.0)
                            .color(palette.accent_crab),
                    );
                });
            });
        });
}

/// Renderiza a pílula ultra-discreta `↺ REPLAY MM:SS` no canto superior direito quando o Replay Buffer está ativo.
///
/// Posiciona-se logo abaixo da pílula `● REC` se ambos estiverem ativos simultaneamente.
pub fn render_replay_badge(
    ctx: &egui::Context,
    palette: &UiPalette,
    buffered_secs: f64,
    target_secs: u32,
    is_saving: bool,
    has_rec_badge: bool,
    overlay_progress: f32,
) {
    let eased_overlay = ease_out_cubic(overlay_progress);
    let x_shift = -DRAWER_MARGIN - eased_overlay * 408.0;
    let y_pos = DRAWER_MARGIN + if has_rec_badge { 36.0 } else { 0.0 };

    let shown_secs = (buffered_secs.max(0.0) as u64).min(u64::from(target_secs));
    let (label, accent_color) = if is_saving {
        ("↺ SALVANDO...".to_string(), palette.warning)
    } else {
        (
            format!("↺ REPLAY {}", format_rec_duration(shown_secs)),
            palette.accent,
        )
    };

    let frame = Frame::none()
        .fill(with_alpha(palette.hud_bg, 0.92))
        .stroke(Stroke::new(1.0_f32, with_alpha(accent_color, 0.78)))
        .rounding(Rounding::same(RADIUS_PILL))
        .inner_margin(egui::Margin::symmetric(12.0, 5.5))
        .shadow(egui::epaint::Shadow {
            offset: Vec2::new(0.0, 4.0),
            blur: 14.0,
            spread: 0.0,
            color: with_alpha(palette.shadow, 0.55),
        });

    egui::Area::new(egui::Id::new("capture_viewer_replay_badge"))
        .order(Order::Foreground)
        .anchor(egui::Align2::RIGHT_TOP, Vec2::new(x_shift, y_pos))
        .interactable(false)
        .show(ctx, |ui| {
            frame.show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let (dot_rect, _) =
                        ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
                    ui.painter().circle_filled(
                        dot_rect.center(),
                        3.6,
                        with_alpha(accent_color, 0.92),
                    );
                    ui.label(
                        RichText::new(label)
                            .monospace()
                            .strong()
                            .size(11.5)
                            .color(with_alpha(palette.text_primary, 0.94)),
                    );
                });
            });
        });
}

/// Seleciona o FPS efetivo do stream (`estimated_fps` prioritário, com fallback para `container_fps`).
pub fn resolve_effective_fps(estimated_fps: f64, container_fps: f64) -> Option<f64> {
    if estimated_fps.is_finite() && estimated_fps > 0.1 {
        Some(estimated_fps)
    } else if container_fps.is_finite() && container_fps > 0.1 {
        Some(container_fps)
    } else {
        None
    }
}

/// Formata o texto compacto do contador de FPS (ex.: `"60 FPS"`, ou `"— FPS"` sem sinal).
pub fn format_fps_counter_text(estimated_fps: f64, container_fps: f64) -> String {
    match resolve_effective_fps(estimated_fps, container_fps) {
        Some(fps) => format!("{:.0} FPS", fps.round().max(0.0)),
        None => "— FPS".to_string(),
    }
}

/// Renderiza um contador compacto de FPS no canto superior esquerdo (não-interativo).
///
/// Usa fonte monoespaçada para evitar trepidação horizontal dos dígitos e acompanha o
/// deslocamento vertical suave quando o HUD do `Tab` está aberto.
pub fn render_fps_counter(
    ctx: &egui::Context,
    palette: &UiPalette,
    video: &VideoTelemetrySnapshot,
    overlay_progress: f32,
) {
    let eased_overlay = ease_out_cubic(overlay_progress);
    let y_offset = DRAWER_MARGIN + eased_overlay * 58.0;

    let effective_fps = resolve_effective_fps(video.estimated_fps, video.container_fps);
    let label = format_fps_counter_text(video.estimated_fps, video.container_fps);

    let (dot_color, text_color) = match effective_fps {
        Some(fps) => {
            let target = if video.container_fps.is_finite() && video.container_fps >= 20.0 {
                video.container_fps
            } else {
                60.0
            };
            if fps >= target * 0.92 {
                (palette.success, palette.text_primary)
            } else if fps >= target * 0.70 {
                (palette.warning, palette.warning)
            } else {
                (palette.accent_crab, palette.accent_crab)
            }
        }
        None => (palette.text_secondary, palette.text_secondary),
    };

    let frame = Frame::none()
        .fill(with_alpha(palette.hud_bg, 0.88))
        .stroke(Stroke::new(1.0_f32, with_alpha(palette.border_strong, 0.85)))
        .rounding(Rounding::same(RADIUS_PILL))
        .inner_margin(egui::Margin::symmetric(10.0, 5.0))
        .shadow(egui::epaint::Shadow {
            offset: Vec2::new(0.0, 4.0),
            blur: 12.0,
            spread: 0.0,
            color: with_alpha(palette.shadow, 0.55),
        });

    egui::Area::new(egui::Id::new("capture_viewer_fps_counter"))
        .order(Order::Foreground)
        .anchor(egui::Align2::LEFT_TOP, Vec2::new(DRAWER_MARGIN, y_offset))
        .interactable(false)
        .show(ctx, |ui| {
            frame.show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let (dot_rect, _) =
                        ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
                    ui.painter()
                        .circle_filled(dot_rect.center(), 3.5, with_alpha(dot_color, 0.95));
                    ui.label(
                        RichText::new(label)
                            .monospace()
                            .strong()
                            .size(12.0)
                            .color(text_color),
                    );
                });
            });
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_to_ms_handles_zero_rate_and_common_rates() {
        assert_eq!(frames_to_ms(960, 0), 0.0);
        assert_eq!(frames_to_ms(0, 48_000), 0.0);
        assert!((frames_to_ms(960, 48_000) - 20.0).abs() < 1e-4);
        assert!((frames_to_ms(441, 44_100) - 10.0).abs() < 1e-4);
    }

    #[test]
    fn format_rec_duration_formats_mm_ss_and_hh_mm_ss() {
        assert_eq!(format_rec_duration(0), "00:00");
        assert_eq!(format_rec_duration(75), "01:15");
        assert_eq!(format_rec_duration(3_599), "59:59");
        assert_eq!(format_rec_duration(3_661), "01:01:01");
    }

    #[test]
    fn format_fps_counter_prefers_estimated_falls_back_to_container_and_handles_idle() {
        assert_eq!(format_fps_counter_text(59.94, 60.0), "60 FPS");
        assert_eq!(format_fps_counter_text(0.0, 30.0), "30 FPS");
        assert_eq!(format_fps_counter_text(0.0, 0.0), "— FPS");
        assert_eq!(format_fps_counter_text(f64::NAN, 59.9), "60 FPS");
    }
}
