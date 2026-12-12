use crate::app::StreamState;
use crate::capture::mpv_engine::MpvVideoConfig;
use crate::config::schema::{ConsoleProfile, DisplayMode, ShaderPreset};
use crate::ui::theme::{
    keycap_button, with_alpha, KeycapButtonTone, UiPalette, RADIUS_PANEL, RADIUS_PILL,
};
use crate::ui::{ease_out_cubic, UiAction, DRAWER_MARGIN};
use eframe::egui::{self, Frame, Order, RichText, Rounding, Stroke, Vec2};

/// Snapshot somente-leitura consumido pelo HUD flutuante.
pub struct HudState<'a> {
    pub stream_state: &'a StreamState,
    pub active_device_name: Option<&'a str>,
    pub active_video_config: Option<&'a MpvVideoConfig>,
    pub video_size: (u32, u32),
    pub active_profile: Option<&'a str>,
    pub profiles: &'a [ConsoleProfile],
    pub shader_preset: &'a ShaderPreset,
    pub anti_aliasing: bool,
    pub overscan_percent: f32,
    pub audio_enabled: bool,
    pub audio_muted: bool,
    pub always_on_top: bool,
    pub display_mode: DisplayMode,
    pub preferred_fullscreen_mode: DisplayMode,
    pub show_telemetry: bool,
    pub is_recording: bool,
    pub replay_enabled: bool,
    pub clip_save_in_progress: bool,
    pub available_update_version: Option<&'a str>,
    pub is_scanning: bool,
}

/// Renderiza a pílula HUD flutuante de ações rápidas quando o overlay `Tab` está aberto/animando.
pub fn render_hud(
    ctx: &egui::Context,
    progress: f32,
    palette: &UiPalette,
    state: &HudState<'_>,
    actions: &mut Vec<UiAction>,
) {
    if progress <= 0.001 {
        return;
    }

    let eased = ease_out_cubic(progress);
    let y_offset = DRAWER_MARGIN - (1.0 - eased) * 12.0;

    let frame = Frame::none()
        .fill(with_alpha(palette.hud_bg, eased))
        .stroke(Stroke::new(1.0_f32, with_alpha(palette.border, eased)))
        .rounding(Rounding::same(RADIUS_PANEL))
        .inner_margin(egui::Margin::symmetric(14.0, 8.5))
        .shadow(egui::epaint::Shadow {
            offset: Vec2::new(0.0, 8.0),
            blur: 22.0,
            spread: 0.0,
            color: with_alpha(palette.shadow, eased),
        });

    egui::Area::new(egui::Id::new("capture_viewer_floating_hud"))
        .order(Order::Foreground)
        .anchor(egui::Align2::LEFT_TOP, Vec2::new(DRAWER_MARGIN, y_offset))
        .interactable(progress > 0.1)
        .show(ctx, |ui| {
            frame.show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 7.0;

                    // Indicador de status colorido (sucesso #34D399 / accent / crab #F43F5E)
                    let dot_color = match state.stream_state {
                        StreamState::Active => palette.success,
                        StreamState::Connecting => palette.accent,
                        StreamState::Error(_) => palette.accent_crab,
                        StreamState::Idle => palette.text_secondary,
                    };
                    let (dot_rect, _) =
                        ui.allocate_exact_size(Vec2::splat(10.0), egui::Sense::hover());
                    ui.painter().circle_filled(
                        dot_rect.center(),
                        4.5,
                        with_alpha(dot_color, eased),
                    );

                    // Nome da placa ativa + formato/resolução/FPS em pílula monospace
                    let title = state
                        .active_device_name
                        .unwrap_or("Sem dispositivo ativo");
                    ui.label(
                        RichText::new(title)
                            .strong()
                            .size(13.0)
                            .color(with_alpha(palette.text_primary, eased)),
                    );

                    if let Some(cfg) = state.active_video_config {
                        let (w, h) = if state.video_size.0 > 0 && state.video_size.1 > 0 {
                            state.video_size
                        } else {
                            (cfg.width, cfg.height)
                        };
                        let fps_label = format_compact_fps(cfg.fps);
                        let badge = format!("{w}x{h} • {fps_label} fps • {}", cfg.pixel_format);
                        Frame::none()
                            .fill(with_alpha(palette.surface_subtle, eased))
                            .stroke(Stroke::new(1.0_f32, with_alpha(palette.border, eased)))
                            .rounding(Rounding::same(RADIUS_PILL))
                            .inner_margin(egui::Margin::symmetric(9.0, 3.0))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(badge)
                                        .monospace()
                                        .size(11.5)
                                        .color(with_alpha(palette.text_secondary, eased)),
                                );
                            });
                    }

                    // Seletor rápido de perfil (quando houver perfis salvos) ou badge de perfil ativo
                    if !state.profiles.is_empty() {
                        let current_prof = state.active_profile.unwrap_or("Perfil");
                        egui::ComboBox::from_id_salt("hud_quick_profile_combo")
                            .width(105.0)
                            .selected_text(
                                RichText::new(current_prof)
                                    .size(11.5)
                                    .color(with_alpha(
                                        if state.active_profile.is_some() {
                                            palette.accent
                                        } else {
                                            palette.text_secondary
                                        },
                                        eased,
                                    )),
                            )
                            .show_ui(ui, |ui| {
                                for profile in state.profiles {
                                    let is_sel =
                                        state.active_profile == Some(profile.name.as_str());
                                    if ui.selectable_label(is_sel, &profile.name).clicked()
                                        && !is_sel
                                    {
                                        actions.push(UiAction::ApplyProfile(profile.name.clone()));
                                    }
                                }
                            });
                    } else if let Some(active_prof) = state.active_profile {
                        hud_status_badge(ui, active_prof, palette.accent_soft, palette.accent, eased);
                    }

                    // Badges discretos para pós-processamento GPU ativo e overscan > 0%
                    let gpu_label = match (state.anti_aliasing, state.shader_preset.is_active()) {
                        (true, true) => {
                            Some(format!("GPU: FXAA + {}", state.shader_preset.short_label()))
                        }
                        (true, false) => Some("GPU: FXAA".to_string()),
                        (false, true) => Some(format!("GPU: {}", state.shader_preset.short_label())),
                        (false, false) => None,
                    };
                    if let Some(label) = gpu_label {
                        hud_status_badge(ui, &label, palette.accent_soft, palette.accent, eased);
                    }

                    if state.overscan_percent > 0.05 {
                        let label = format!("Crop {:.1}%", state.overscan_percent);
                        hud_status_badge(
                            ui,
                            &label,
                            palette.surface_subtle,
                            palette.text_secondary,
                            eased,
                        );
                    }

                    if let Some(ver) = state.available_update_version {
                        let label = format!("Update v{ver}");
                        hud_status_badge(ui, &label, palette.accent_soft, palette.accent, eased);
                    }

                    // Separador vertical sutil
                    let (sep_rect, _) =
                        ui.allocate_exact_size(Vec2::new(1.0, 18.0), egui::Sense::hover());
                    ui.painter().rect_filled(
                        sep_rect,
                        0.0,
                        with_alpha(palette.border_strong, eased),
                    );

                    // Ações rápidas com keycaps estilizados e destaque semântico
                    if hud_action_button(
                        ui,
                        "hud_btn_mute",
                        if state.audio_muted { "Mutado" } else { "Mute" },
                        Some("M"),
                        state.audio_muted,
                        true,
                        state.audio_enabled,
                        palette,
                        eased,
                    )
                    .clicked()
                    {
                        actions.push(UiAction::ToggleMute);
                    }

                    if hud_action_button(
                        ui,
                        "hud_btn_reset_audio",
                        "Reset Áudio",
                        Some("Ctrl+R"),
                        false,
                        false,
                        state.audio_enabled,
                        palette,
                        eased,
                    )
                    .on_hover_text("Reiniciar apenas o pipeline WASAPI")
                    .clicked()
                    {
                        actions.push(UiAction::ResetAudio);
                    }

                    if hud_action_button(
                        ui,
                        "hud_btn_reconnect",
                        "Reconectar",
                        Some("R"),
                        false,
                        false,
                        true,
                        palette,
                        eased,
                    )
                    .on_hover_text("Reiniciar vídeo e áudio")
                    .clicked()
                    {
                        actions.push(UiAction::RestartStream);
                    }

                    if hud_action_button(
                        ui,
                        "hud_btn_top",
                        "Topo",
                        Some("Ctrl+T"),
                        state.always_on_top,
                        false,
                        true,
                        palette,
                        eased,
                    )
                    .on_hover_text("Alternar Sempre no Topo")
                    .clicked()
                    {
                        actions.push(UiAction::ToggleAlwaysOnTop);
                    }

                    let (fs_label, fs_target, fs_tooltip) = match state.display_mode {
                        DisplayMode::Windowed => (
                            "Tela Cheia",
                            state.preferred_fullscreen_mode,
                            format!(
                                "Modo atual: Janela — alternar para {} (F11 / Alt+Enter)",
                                state.preferred_fullscreen_mode.label()
                            ),
                        ),
                        DisplayMode::BorderlessWindowed => (
                            "Borderless",
                            DisplayMode::Windowed,
                            "Modo atual: Tela Cheia em Janela — voltar para Janela (F11 / Alt+Enter)"
                                .to_string(),
                        ),
                        DisplayMode::Fullscreen => (
                            "Tela Cheia",
                            DisplayMode::Windowed,
                            "Modo atual: Tela Cheia — voltar para Janela (F11 / Alt+Enter)"
                                .to_string(),
                        ),
                    };

                    if hud_action_button(
                        ui,
                        "hud_btn_fullscreen",
                        fs_label,
                        Some("F11"),
                        state.display_mode.is_fullscreen_like(),
                        false,
                        true,
                        palette,
                        eased,
                    )
                    .on_hover_text(fs_tooltip)
                    .clicked()
                    {
                        actions.push(UiAction::SetDisplayMode(fs_target));
                    }

                    let stream_active = matches!(state.stream_state, StreamState::Active);

                    if hud_action_button(
                        ui,
                        "hud_btn_telemetry",
                        "FPS",
                        Some("F3"),
                        state.show_telemetry,
                        false,
                        true,
                        palette,
                        eased,
                    )
                    .on_hover_text("Alternar HUD de Telemetria")
                    .clicked()
                    {
                        actions.push(UiAction::ToggleTelemetry);
                    }

                    if hud_action_button(
                        ui,
                        "hud_btn_screenshot",
                        "PNG",
                        Some("F12"),
                        false,
                        false,
                        stream_active,
                        palette,
                        eased,
                    )
                    .on_hover_text("Capturar Screenshot PNG limpa sem HUD")
                    .clicked()
                    {
                        actions.push(UiAction::CaptureScreenshot);
                    }

                    if hud_action_button(
                        ui,
                        "hud_btn_record",
                        if state.is_recording { "● REC" } else { "REC" },
                        Some("F9"),
                        state.is_recording,
                        true,
                        stream_active || state.is_recording,
                        palette,
                        eased,
                    )
                    .on_hover_text("Gravar/parar stream direto (.mkv, sem re-encode na CPU)")
                    .clicked()
                    {
                        actions.push(UiAction::ToggleRecording);
                    }

                    if state.replay_enabled
                        && hud_action_button(
                            ui,
                            "hud_btn_replay_clip",
                            if state.clip_save_in_progress {
                                "Salvando..."
                            } else {
                                "Clipe"
                            },
                            if state.clip_save_in_progress {
                                None
                            } else {
                                Some("F10")
                            },
                            state.clip_save_in_progress,
                            false,
                            stream_active && !state.clip_save_in_progress,
                            palette,
                            eased,
                        )
                        .on_hover_text("Salvar os últimos minutos do Replay Buffer em .mp4")
                        .clicked()
                    {
                        actions.push(UiAction::SaveReplayClip);
                    }

                    if hud_action_button(
                        ui,
                        "hud_btn_rescan",
                        if state.is_scanning {
                            "Escaneando..."
                        } else {
                            "Reescanear"
                        },
                        if state.is_scanning { None } else { Some("F5") },
                        false,
                        false,
                        !state.is_scanning,
                        palette,
                        eased,
                    )
                    .on_hover_text("Reescanear dispositivos DirectShow e WASAPI")
                    .clicked()
                    {
                        actions.push(UiAction::RescanDevices);
                    }
                });
            });
        });
}

fn hud_status_badge(
    ui: &mut egui::Ui,
    text: &str,
    bg: egui::Color32,
    fg: egui::Color32,
    alpha: f32,
) {
    Frame::none()
        .fill(with_alpha(bg, alpha))
        .rounding(Rounding::same(RADIUS_PILL))
        .inner_margin(egui::Margin::symmetric(8.5, 3.0))
        .show(ui, |ui| {
            ui.label(
                RichText::new(text)
                    .size(11.0)
                    .strong()
                    .color(with_alpha(fg, alpha)),
            );
        });
}

#[allow(clippy::too_many_arguments)]
fn hud_action_button(
    ui: &mut egui::Ui,
    id_salt: &str,
    label: &str,
    keycap: Option<&str>,
    active: bool,
    crab_when_active: bool,
    enabled: bool,
    palette: &UiPalette,
    alpha: f32,
) -> egui::Response {
    let tone = if active && crab_when_active {
        KeycapButtonTone::CrabSoft
    } else if active {
        KeycapButtonTone::AccentSoft
    } else {
        KeycapButtonTone::Subtle
    };

    keycap_button(
        ui,
        id_salt,
        label,
        keycap,
        tone,
        enabled,
        Vec2::ZERO,
        palette,
        alpha,
    )
}

fn format_compact_fps(fps: f32) -> String {
    if !fps.is_finite() || fps <= 0.0 {
        return "?".to_string();
    }
    let rounded = fps.round();
    if (fps - rounded).abs() < 0.05 {
        format!("{}", rounded as u32)
    } else {
        format!("{fps:.2}")
    }
}
