use crate::audio::devices::AudioDeviceInventory;
use crate::audio::passthrough::{
    AudioStatus, MAX_BUFFER_MS, MAX_DELAY_OFFSET_MS, MAX_VOLUME, MIN_BUFFER_MS,
    MIN_DELAY_OFFSET_MS, MIN_VOLUME,
};
use crate::capture::device_enum::{PixelFormat, VideoCapability, VideoDeviceInfo};
use crate::capture::mpv_engine::{preferred_dshow_device_name, AspectRatio, ColorRange};
use crate::config::schema::{
    AppConfig, ColorConfig, DeinterlaceMode, DisplayMode, ReplayConfig, ShaderPreset, ThemeMode,
    MAX_OVERSCAN_PERCENT, MAX_REPLAY_BITRATE_MBPS, MAX_REPLAY_DURATION_SECS, MIN_OVERSCAN_PERCENT,
    MIN_REPLAY_BITRATE_MBPS, MIN_REPLAY_DURATION_SECS,
};
use crate::config::storage::ConfigMode;
use crate::replay::engine::ReplayStatus;
use crate::replay::stitcher::estimate_buffer_size_mb;
use crate::ui::brand::APP_NAME;
use crate::ui::telemetry::format_rec_duration;
use crate::ui::theme::{
    draw_keycap_alpha, keycap_button, with_alpha, KeycapButtonTone, UiPalette, RADIUS_CARD,
    RADIUS_CONTROL, RADIUS_PANEL,
};
use crate::ui::{drawer_offset_x, ease_out_cubic, UiAction, DRAWER_MARGIN};
use eframe::egui::{self, Color32, Frame, Order, Pos2, RichText, Rounding, Stroke, Vec2};

const BACKDROP_MAX_ALPHA: f32 = 0.48;
const COMMON_FPS_RATES: &[u32] = &[240, 144, 120, 60, 50, 30, 25, 24, 15];

/// Estado de exibição do auto-updater no card "Sistema & Atualizações".
#[derive(Debug, Clone, Default)]
pub enum UpdateUiStatus {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available {
        version: String,
        notes_summary: String,
    },
    Downloading {
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
    },
    Verifying,
    Applying,
    Failed(String),
}

/// Estado efêmero de campos de entrada e confirmações do painel lateral.
#[derive(Debug, Default)]
pub struct SettingsDrawerUiState {
    pub new_profile_name: String,
    pub confirm_delete_profile: Option<String>,
}

/// Snapshot somente-leitura consumido pelo painel lateral de configurações.
pub struct SettingsDrawerState<'a> {
    pub brand_logo: Option<&'a egui::TextureHandle>,
    pub config: &'a AppConfig,
    pub config_mode: ConfigMode,
    pub video_devices: &'a [VideoDeviceInfo],
    pub audio_inventory: &'a AudioDeviceInventory,
    pub audio_status: &'a AudioStatus,
    pub audio_enabled: bool,
    pub audio_volume: f32,
    pub audio_muted: bool,
    pub audio_buffer_ms: u32,
    pub audio_delay_offset_ms: i32,
    pub audio_effective_target_ms: u32,
    pub active_device_id: Option<&'a str>,
    pub active_device_friendly_name: Option<&'a str>,
    pub active_width: u32,
    pub active_height: u32,
    pub active_fps: f32,
    pub active_pixel_format: Option<&'a PixelFormat>,
    pub aspect_ratio: AspectRatio,
    pub custom_shaders: &'a [String],
    pub display_mode: DisplayMode,
    pub always_on_top: bool,
    pub prevent_sleep: bool,
    pub auto_reconnect: bool,
    pub wake_lock_active: bool,
    pub show_telemetry: bool,
    pub show_fps_counter: bool,
    pub is_recording: bool,
    pub replay_status: &'a ReplayStatus,
    pub clip_save_in_progress: bool,
    pub stream_active: bool,
    pub discord_friendly_title: bool,
    pub current_version: &'static str,
    pub libmpv_origin_label: &'static str,
    pub auto_check_updates: bool,
    pub update_status: &'a UpdateUiStatus,
    pub is_scanning: bool,
}

/// Retorna resoluções únicas `(width, height)` ordenadas por área decrescente.
pub fn unique_resolutions(caps: &[VideoCapability]) -> Vec<(u32, u32)> {
    let mut resolutions: Vec<(u32, u32)> = Vec::new();
    for cap in caps {
        let res = (cap.width, cap.height);
        if !resolutions.contains(&res) {
            resolutions.push(res);
        }
    }
    resolutions.sort_by(|a, b| {
        let area_a = u64::from(a.0) * u64::from(a.1);
        let area_b = u64::from(b.0) * u64::from(b.1);
        area_b.cmp(&area_a).then_with(|| b.0.cmp(&a.0))
    });
    resolutions
}

/// Verifica se uma capacidade cobre o `fps` inteiro informado (com tolerância de 0.5 fps para 59.94/29.97).
pub fn capability_supports_fps(cap: &VideoCapability, fps: u32) -> bool {
    if fps == 0 {
        return false;
    }
    let f = fps as f32;
    let max_ok = cap.max_fps > 0.0 && (cap.max_fps + 0.5 >= f);
    let min_ok = cap.min_fps <= 0.0 || (cap.min_fps - 0.5 <= f);
    if cap.max_fps > 0.0 {
        max_ok && min_ok
    } else if cap.default_fps > 0.0 {
        (cap.default_fps - f).abs() <= 0.6
    } else {
        false
    }
}

/// Retorna as taxas de quadros válidas (ordenadas desc) para uma resolução real do dispositivo.
pub fn available_fps_for_resolution(caps: &[VideoCapability], width: u32, height: u32) -> Vec<u32> {
    let mut rates: Vec<u32> = Vec::new();

    for cap in caps
        .iter()
        .filter(|c| c.width == width && c.height == height)
    {
        if cap.max_fps.is_finite() && cap.max_fps > 0.0 {
            let max_r = cap.max_fps.round() as u32;
            if max_r > 0 && !rates.contains(&max_r) {
                rates.push(max_r);
            }
        }
        if cap.default_fps.is_finite() && cap.default_fps > 0.0 {
            let def_r = cap.default_fps.round() as u32;
            if def_r > 0 && !rates.contains(&def_r) {
                rates.push(def_r);
            }
        }
        for &common in COMMON_FPS_RATES {
            if capability_supports_fps(cap, common) && !rates.contains(&common) {
                rates.push(common);
            }
        }
    }

    rates.sort_by(|a, b| b.cmp(a));
    rates
}

/// Retorna os formatos de pixel reais suportados para `(width, height, fps)`, ordenados por prioridade ADR-05.
pub fn available_pixel_formats(
    caps: &[VideoCapability],
    width: u32,
    height: u32,
    fps: u32,
) -> Vec<PixelFormat> {
    let mut formats: Vec<PixelFormat> = Vec::new();

    for cap in caps.iter().filter(|c| {
        c.width == width && c.height == height && capability_supports_fps(c, fps)
    }) {
        if !formats.contains(&cap.pixel_format) {
            formats.push(cap.pixel_format.clone());
        }
    }

    formats.sort_by_key(PixelFormat::priority);
    formats
}

/// Garante uma combinação válida `(resolução, fps, pixel_format)` a partir de preferências do usuário.
pub fn resolve_valid_format_for_selection(
    caps: &[VideoCapability],
    preferred_res: (u32, u32),
    preferred_fps: u32,
    preferred_fmt: Option<&PixelFormat>,
) -> Option<((u32, u32), u32, PixelFormat)> {
    let resolutions = unique_resolutions(caps);
    if resolutions.is_empty() {
        return None;
    }

    let res = if resolutions.contains(&preferred_res) {
        preferred_res
    } else {
        resolutions[0]
    };

    let fps_list = available_fps_for_resolution(caps, res.0, res.1);
    let fps = if fps_list.contains(&preferred_fps) {
        preferred_fps
    } else {
        *fps_list.first()?
    };

    let fmts = available_pixel_formats(caps, res.0, res.1, fps);
    let fmt = match preferred_fmt {
        Some(pf) if fmts.contains(pf) => pf.clone(),
        _ => fmts.into_iter().next()?,
    };

    Some((res, fps, fmt))
}

/// Renderiza o backdrop scrim escurecido e o painel flutuante de configurações com slide-in.
pub fn render_settings_drawer(
    ctx: &egui::Context,
    progress: f32,
    palette: &UiPalette,
    state: &SettingsDrawerState<'_>,
    ui_state: &mut SettingsDrawerUiState,
    actions: &mut Vec<UiAction>,
) {
    if progress <= 0.001 {
        return;
    }

    let eased = ease_out_cubic(progress);
    let screen_rect = ctx.screen_rect();

    // 1. Backdrop Scrim (cobre 100% da viewport; clique fora fecha o overlay)
    let scrim_alpha = (255.0 * BACKDROP_MAX_ALPHA * eased).round().clamp(0.0, 255.0) as u8;
    egui::Area::new(egui::Id::new("capture_viewer_backdrop_scrim"))
        .order(Order::Middle)
        .fixed_pos(screen_rect.min)
        .interactable(progress > 0.05)
        .show(ctx, |ui| {
            let response = ui.allocate_rect(screen_rect, egui::Sense::click());
            ui.painter().rect_filled(
                screen_rect,
                0.0,
                Color32::from_rgba_unmultiplied(0, 0, 0, scrim_alpha),
            );
            if response.clicked() {
                actions.push(UiAction::CloseOverlay);
            }
        });

    // 2. Painel flutuante slide-in vindo da borda direita
    let drawer_width = (screen_rect.width() - 2.0 * DRAWER_MARGIN).clamp(320.0, 392.0);
    let drawer_height = (screen_rect.height() - 2.0 * DRAWER_MARGIN).max(200.0);
    let slide_dx = drawer_offset_x(eased, drawer_width);
    let drawer_x = screen_rect.right() - DRAWER_MARGIN - drawer_width + slide_dx;
    let drawer_y = screen_rect.top() + DRAWER_MARGIN;

    let outer_frame = Frame::none()
        .fill(with_alpha(palette.panel_bg, eased))
        .stroke(Stroke::new(1.0_f32, with_alpha(palette.border, eased)))
        .rounding(Rounding::same(RADIUS_PANEL))
        .inner_margin(egui::Margin::same(16.0))
        .shadow(egui::epaint::Shadow {
            offset: Vec2::new(-8.0, 12.0),
            blur: 28.0,
            spread: 0.0,
            color: with_alpha(palette.shadow, eased),
        });

    egui::Area::new(egui::Id::new("capture_viewer_settings_drawer"))
        .order(Order::Foreground)
        .fixed_pos(Pos2::new(drawer_x, drawer_y))
        .interactable(progress > 0.1)
        .show(ctx, |ui| {
            outer_frame.show(ui, |ui| {
                ui.set_width(drawer_width - 32.0);
                ui.set_min_height(drawer_height - 32.0);
                ui.set_max_height(drawer_height - 32.0);

                // Cabeçalho do painel
                render_header(ui, state, palette, eased, actions);

                ui.add_space(10.0);

                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 12.0;

                        render_profiles_card(ui, state, ui_state, palette, eased, actions);
                        render_video_card(ui, state, palette, eased, actions);
                        render_color_card(ui, state, palette, eased, actions);
                        render_audio_card(ui, state, palette, eased, actions);
                        render_replay_card(ui, state, palette, eased, actions);
                        render_extras_card(ui, state, palette, eased, actions);
                        render_window_card(ui, state, palette, eased, actions);
                        render_updates_card(ui, state, palette, eased, actions);

                        ui.add_space(4.0);
                    });
            });
        });
}

fn render_header(
    ui: &mut egui::Ui,
    state: &SettingsDrawerState<'_>,
    palette: &UiPalette,
    alpha: f32,
    actions: &mut Vec<UiAction>,
) {
    ui.horizontal(|ui| {
        if let Some(logo) = state.brand_logo {
            ui.add(
                egui::Image::from_texture(logo)
                    .fit_to_exact_size(Vec2::splat(30.0))
                    .rounding(Rounding::same(RADIUS_CONTROL))
                    .tint(with_alpha(Color32::WHITE, alpha)),
            );
        }

        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            ui.label(
                RichText::new(APP_NAME)
                    .size(17.5)
                    .strong()
                    .color(with_alpha(palette.text_primary, alpha)),
            );
            let mode_text = format!("Configurações • {}", state.config_mode);
            ui.label(
                RichText::new(mode_text)
                    .size(11.5)
                    .color(with_alpha(palette.text_secondary, alpha)),
            );
        });

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let close_btn = egui::Button::new(
                RichText::new("×")
                    .size(16.0)
                    .strong()
                    .color(with_alpha(palette.text_primary, alpha)),
            )
            .fill(with_alpha(palette.surface_subtle, alpha))
            .stroke(Stroke::new(1.0_f32, with_alpha(palette.border, alpha)))
            .rounding(Rounding::same(RADIUS_CONTROL))
            .min_size(Vec2::new(28.0, 28.0));

            if ui
                .add(close_btn)
                .on_hover_text("Fechar configurações (Tab ou Esc)")
                .clicked()
            {
                actions.push(UiAction::CloseOverlay);
            }

            draw_keycap_alpha(ui, "Tab", palette, alpha);
        });
    });
}

fn section_card(
    ui: &mut egui::Ui,
    title: &str,
    subtitle: &str,
    palette: &UiPalette,
    alpha: f32,
    add_contents: impl FnOnce(&mut egui::Ui),
) {
    Frame::none()
        .fill(with_alpha(palette.card_bg, alpha))
        .stroke(Stroke::new(1.0_f32, with_alpha(palette.border, alpha)))
        .rounding(Rounding::same(RADIUS_CARD))
        .inner_margin(egui::Margin::same(12.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(title)
                        .size(13.5)
                        .strong()
                        .color(with_alpha(palette.text_primary, alpha)),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(subtitle)
                            .size(11.0)
                            .color(with_alpha(palette.text_secondary, alpha)),
                    );
                });
            });
            ui.add_space(6.0);
            add_contents(ui);
        });
}

fn render_profiles_card(
    ui: &mut egui::Ui,
    state: &SettingsDrawerState<'_>,
    ui_state: &mut SettingsDrawerUiState,
    palette: &UiPalette,
    alpha: f32,
    actions: &mut Vec<UiAction>,
) {
    let profile_count = state.config.profiles.len();
    let subtitle = if profile_count == 1 {
        "1 salvo".to_string()
    } else {
        format!("{profile_count} salvos")
    };

    section_card(ui, "Perfis de Console", &subtitle, palette, alpha, |ui| {
        let active_name = state.config.active_profile.as_deref();
        let selected_label = active_name.unwrap_or("Personalizado");

        // Dropdown de troca rápida entre perfis salvos
        egui::ComboBox::from_id_salt("console_profile_combo")
            .width(ui.available_width())
            .selected_text(selected_label)
            .show_ui(ui, |ui| {
                if state.config.profiles.is_empty() {
                    ui.label(
                        RichText::new("Nenhum perfil salvo ainda")
                            .size(11.5)
                            .color(with_alpha(palette.text_secondary, alpha)),
                    );
                } else {
                    for profile in &state.config.profiles {
                        let is_sel = active_name == Some(profile.name.as_str());
                        if ui.selectable_label(is_sel, &profile.name).clicked() && !is_sel {
                            ui_state.confirm_delete_profile = None;
                            actions.push(UiAction::ApplyProfile(profile.name.clone()));
                        }
                    }
                }
            });

        // Ações do perfil ativo: Atualizar + Excluir (com confirmação simples)
        if let Some(active) = active_name {
            ui.add_space(4.0);
            let confirming = ui_state.confirm_delete_profile.as_deref() == Some(active);

            if confirming {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("Excluir '{active}'?"))
                            .size(11.5)
                            .color(with_alpha(palette.danger, alpha)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let cancel_btn =
                            egui::Button::new(RichText::new("Cancelar").size(11.5))
                                .rounding(Rounding::same(6.0));
                        if ui.add(cancel_btn).clicked() {
                            ui_state.confirm_delete_profile = None;
                        }

                        let confirm_btn = egui::Button::new(
                            RichText::new("Confirmar")
                                .size(11.5)
                                .strong()
                                .color(with_alpha(palette.danger, alpha)),
                        )
                        .fill(with_alpha(palette.danger_soft, alpha))
                        .stroke(Stroke::new(1.0_f32, with_alpha(palette.danger, alpha)))
                        .rounding(Rounding::same(6.0));
                        if ui.add(confirm_btn).clicked() {
                            actions.push(UiAction::DeleteProfile(active.to_string()));
                            ui_state.confirm_delete_profile = None;
                        }
                    });
                });
            } else {
                ui.horizontal(|ui| {
                    let update_btn = egui::Button::new(
                        RichText::new("Atualizar")
                            .size(12.0)
                            .color(with_alpha(palette.accent, alpha)),
                    )
                    .fill(with_alpha(palette.accent_soft, alpha))
                    .stroke(Stroke::new(1.0_f32, with_alpha(palette.accent, alpha)))
                    .rounding(Rounding::same(7.0));

                    if ui
                        .add(update_btn)
                        .on_hover_text("Salvar ajustes atuais de vídeo, cor, shader e áudio no perfil ativo")
                        .clicked()
                    {
                        actions.push(UiAction::UpdateActiveProfile);
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let del_btn = egui::Button::new(
                            RichText::new("Excluir")
                                .size(11.5)
                                .color(with_alpha(palette.text_secondary, alpha)),
                        )
                        .fill(with_alpha(palette.surface_subtle, alpha))
                        .stroke(Stroke::new(1.0_f32, with_alpha(palette.border, alpha)))
                        .rounding(Rounding::same(7.0));

                        if ui
                            .add(del_btn)
                            .on_hover_text("Remover perfil salvo")
                            .clicked()
                        {
                            ui_state.confirm_delete_profile = Some(active.to_string());
                        }
                    });
                });
            }
        } else {
            ui_state.confirm_delete_profile = None;
        }

        ui.add_space(6.0);

        // Campo compacto + botão "Salvar Novo"
        ui.horizontal(|ui| {
            let save_btn_w = 88.0;
            let input_w = (ui.available_width() - save_btn_w - 6.0).max(110.0);

            let edit_resp = ui.add_sized(
                [input_w, 26.0],
                egui::TextEdit::singleline(&mut ui_state.new_profile_name)
                    .hint_text("Ex.: Switch, PS2 Retrô")
                    .char_limit(36),
            );

            let trimmed = ui_state.new_profile_name.trim().to_string();
            let can_save = !trimmed.is_empty();
            let enter_submitted =
                can_save && edit_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));

            let save_btn = egui::Button::new(
                RichText::new("Salvar Novo")
                    .size(12.0)
                    .color(with_alpha(
                        if can_save {
                            palette.on_accent
                        } else {
                            palette.text_secondary
                        },
                        alpha,
                    )),
            )
            .fill(with_alpha(
                if can_save {
                    palette.accent
                } else {
                    palette.surface_subtle
                },
                alpha,
            ))
            .rounding(Rounding::same(7.0))
            .min_size(Vec2::new(save_btn_w, 26.0));

            if (ui.add_enabled(can_save, save_btn).clicked() || enter_submitted) && can_save {
                actions.push(UiAction::SaveCurrentAsProfile(trimmed));
                ui_state.new_profile_name.clear();
                ui_state.confirm_delete_profile = None;
            }
        });
    });
}

fn render_video_card(
    ui: &mut egui::Ui,
    state: &SettingsDrawerState<'_>,
    palette: &UiPalette,
    alpha: f32,
    actions: &mut Vec<UiAction>,
) {
    section_card(ui, "Vídeo & Captura", "DirectShow", palette, alpha, |ui| {
        let selected_device = find_selected_video_device(state);

        // Linha do dispositivo + botão Reescanear
        ui.label(
            RichText::new("Dispositivo de vídeo")
                .size(12.0)
                .color(with_alpha(palette.text_secondary, alpha)),
        );
        ui.horizontal(|ui| {
            let current_name = selected_device
                .map(|d| d.friendly_name.as_str())
                .or(state.active_device_friendly_name)
                .unwrap_or("Nenhum dispositivo");

            let combo_w = (ui.available_width() - 96.0).max(150.0);
            egui::ComboBox::from_id_salt("video_device_combo")
                .width(combo_w)
                .selected_text(current_name)
                .show_ui(ui, |ui| {
                    if state.video_devices.is_empty() {
                        ui.label("Nenhuma placa detectada");
                    } else {
                        for dev in state.video_devices {
                            let dev_id = preferred_dshow_device_name(dev);
                            let is_sel = selected_device.is_some_and(|cur| {
                                preferred_dshow_device_name(cur) == dev_id
                            });
                            if ui.selectable_label(is_sel, &dev.friendly_name).clicked() && !is_sel
                            {
                                if let Some(rec) = dev.recommended_capability() {
                                    let fps = if rec.max_fps > 0.0 {
                                        rec.max_fps
                                    } else {
                                        rec.default_fps.max(60.0)
                                    };
                                    actions.push(UiAction::SelectVideoFormat {
                                        device_id: dev_id,
                                        friendly_name: dev.friendly_name.clone(),
                                        width: rec.width,
                                        height: rec.height,
                                        fps,
                                        pixel_format: rec.pixel_format.clone(),
                                    });
                                } else {
                                    actions.push(UiAction::SelectVideoFormat {
                                        device_id: dev_id,
                                        friendly_name: dev.friendly_name.clone(),
                                        width: 1920,
                                        height: 1080,
                                        fps: 60.0,
                                        pixel_format: PixelFormat::Other(String::new()),
                                    });
                                }
                            }
                        }
                    }
                });

            let rescan_btn = egui::Button::new(
                RichText::new(if state.is_scanning { "..." } else { "Reescanear" }).size(12.0),
            )
            .rounding(Rounding::same(8.0));

            if ui
                .add_enabled(!state.is_scanning, rescan_btn)
                .on_hover_text("Reescanear dispositivos (F5)")
                .clicked()
            {
                actions.push(UiAction::RescanDevices);
            }
        });

        // Combinações dependentes reais de Resolução -> FPS -> Pixel Format
        if let Some(dev) = selected_device {
            if dev.capabilities.is_empty() {
                ui.label(
                    RichText::new("O driver não reportou modos de vídeo para este dispositivo.")
                        .size(11.5)
                        .color(with_alpha(palette.warning, alpha)),
                );
            } else {
                let cur_res = (state.active_width, state.active_height);
                let cur_fps = state.active_fps.round().max(1.0) as u32;

                if let Some((valid_res, valid_fps, valid_fmt)) = resolve_valid_format_for_selection(
                    &dev.capabilities,
                    cur_res,
                    cur_fps,
                    state.active_pixel_format,
                ) {
                    let dev_id = preferred_dshow_device_name(dev);
                    let resolutions = unique_resolutions(&dev.capabilities);
                    let fps_options =
                        available_fps_for_resolution(&dev.capabilities, valid_res.0, valid_res.1);
                    let fmt_options = available_pixel_formats(
                        &dev.capabilities,
                        valid_res.0,
                        valid_res.1,
                        valid_fps,
                    );

                    ui.add_space(4.0);

                    // Resolução e FPS lado a lado
                    ui.columns(2, |cols| {
                        cols[0].label(
                            RichText::new("Resolução")
                                .size(12.0)
                                .color(with_alpha(palette.text_secondary, alpha)),
                        );
                        let res_text = format!("{}x{}", valid_res.0, valid_res.1);
                        egui::ComboBox::from_id_salt("video_res_combo")
                            .width(cols[0].available_width() - 4.0)
                            .selected_text(res_text)
                            .show_ui(&mut cols[0], |ui| {
                                for &(w, h) in &resolutions {
                                    let is_sel = (w, h) == valid_res;
                                    if ui.selectable_label(is_sel, format!("{w}x{h}")).clicked()
                                        && !is_sel
                                    {
                                        if let Some((r, f, pf)) =
                                            resolve_valid_format_for_selection(
                                                &dev.capabilities,
                                                (w, h),
                                                valid_fps,
                                                Some(&valid_fmt),
                                            )
                                        {
                                            actions.push(UiAction::SelectVideoFormat {
                                                device_id: dev_id.clone(),
                                                friendly_name: dev.friendly_name.clone(),
                                                width: r.0,
                                                height: r.1,
                                                fps: f as f32,
                                                pixel_format: pf,
                                            });
                                        }
                                    }
                                }
                            });

                        cols[1].label(
                            RichText::new("FPS")
                                .size(12.0)
                                .color(with_alpha(palette.text_secondary, alpha)),
                        );
                        egui::ComboBox::from_id_salt("video_fps_combo")
                            .width(cols[1].available_width() - 4.0)
                            .selected_text(format!("{valid_fps} fps"))
                            .show_ui(&mut cols[1], |ui| {
                                for &fps in &fps_options {
                                    let is_sel = fps == valid_fps;
                                    if ui
                                        .selectable_label(is_sel, format!("{fps} fps"))
                                        .clicked()
                                        && !is_sel
                                    {
                                        if let Some((r, f, pf)) =
                                            resolve_valid_format_for_selection(
                                                &dev.capabilities,
                                                valid_res,
                                                fps,
                                                Some(&valid_fmt),
                                            )
                                        {
                                            actions.push(UiAction::SelectVideoFormat {
                                                device_id: dev_id.clone(),
                                                friendly_name: dev.friendly_name.clone(),
                                                width: r.0,
                                                height: r.1,
                                                fps: f as f32,
                                                pixel_format: pf,
                                            });
                                        }
                                    }
                                }
                            });
                    });

                    ui.add_space(4.0);

                    // Formato de Pixel filtrado por Resolução + FPS
                    let has_yuy2_option = valid_fmt == PixelFormat::Yuy2
                        || fmt_options.iter().any(|pf| *pf == PixelFormat::Yuy2);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Formato de pixel")
                                .size(12.0)
                                .color(with_alpha(palette.text_secondary, alpha)),
                        );
                        if has_yuy2_option {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new("⚠ Aviso YUY2")
                                            .size(11.0)
                                            .strong()
                                            .color(with_alpha(palette.warning, alpha)),
                                    )
                                    .on_hover_text(
                                        "YUY2 exige alta banda e energia USB 3.0 (~250 MB/s em 1080p60).\n\
                                         Em placas com HDMI passthrough alimentadas por USB (ex.: Hagibis/MS2130,\n\
                                         especialmente com Switch 2 / HDR), isso pode causar piscadas na TV.\n\
                                         Se ocorrer, troque para MJPEG, use uma porta USB 3.0 traseira ou desative o HDR.",
                                    );
                                },
                            );
                        }
                    });
                    egui::ComboBox::from_id_salt("video_pixfmt_combo")
                        .width(ui.available_width())
                        .selected_text(format_pixel_format_label(&valid_fmt))
                        .show_ui(ui, |ui| {
                            for pf in &fmt_options {
                                let is_sel = pf == &valid_fmt;
                                if ui
                                    .selectable_label(is_sel, format_pixel_format_label(pf))
                                    .clicked()
                                    && !is_sel
                                {
                                    actions.push(UiAction::SelectVideoFormat {
                                        device_id: dev_id.clone(),
                                        friendly_name: dev.friendly_name.clone(),
                                        width: valid_res.0,
                                        height: valid_res.1,
                                        fps: valid_fps as f32,
                                        pixel_format: pf.clone(),
                                    });
                                }
                            }
                        });

                    if valid_fmt == PixelFormat::Yuy2 {
                        ui.add_space(4.0);
                        egui::Frame::none()
                            .fill(with_alpha(palette.warning, alpha * 0.12))
                            .stroke(Stroke::new(
                                1.0_f32,
                                with_alpha(palette.warning, alpha * 0.35),
                            ))
                            .rounding(Rounding::same(8.0))
                            .inner_margin(egui::Margin::symmetric(8.0, 6.0))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(
                                        "⚠ YUY2 exige alta banda/energia USB 3.0 e pode causar piscadas na TV em placas com passthrough (ex.: Hagibis/MS2130 com Switch 2/HDR). Se piscar, troque para MJPEG ou use porta USB 3.0 traseira.",
                                    )
                                    .size(11.0)
                                    .color(with_alpha(palette.text_primary, alpha)),
                                );
                            });
                    }
                }
            }
        }

        ui.add_space(6.0);

        // Proporção (seletor segmentado)
        ui.label(
            RichText::new("Proporção")
                .size(12.0)
                .color(with_alpha(palette.text_secondary, alpha)),
        );
        let ratios = [
            (AspectRatio::Auto, "Auto"),
            (AspectRatio::Ratio16x9, "16:9"),
            (AspectRatio::Ratio4x3, "4:3"),
            (AspectRatio::Stretch, "Stretch"),
        ];
        if let Some(new_ratio) = segmented_selector(ui, state.aspect_ratio, &ratios, palette, alpha)
        {
            actions.push(UiAction::SetAspectRatio(new_ratio));
        }

        ui.add_space(6.0);

        // Shader / Upscaling na GPU (libmpv)
        ui.label(
            RichText::new("Upscaling / Nitidez (GPU)")
                .size(12.0)
                .color(with_alpha(palette.text_secondary, alpha)),
        );
        let current_shader = &state.config.video.shader_preset;
        egui::ComboBox::from_id_salt("video_shader_combo")
            .width(ui.available_width())
            .selected_text(current_shader.label())
            .show_ui(ui, |ui| {
                let builtins = [
                    ShaderPreset::Off,
                    ShaderPreset::FsrUpscale,
                    ShaderPreset::CasSharpen,
                ];
                for preset in builtins {
                    let is_sel = current_shader == &preset;
                    if ui.selectable_label(is_sel, preset.label()).clicked() && !is_sel {
                        actions.push(UiAction::SetShaderPreset(preset));
                    }
                }

                if !state.custom_shaders.is_empty() {
                    ui.separator();
                    for custom_name in state.custom_shaders {
                        let preset = ShaderPreset::Custom(custom_name.clone());
                        let is_sel = current_shader == &preset;
                        if ui.selectable_label(is_sel, preset.label()).clicked() && !is_sel {
                            actions.push(UiAction::SetShaderPreset(preset));
                        }
                    }
                }
            });

        ui.add_space(4.0);

        // Anti-Serrilhado (FXAA 3.11 na GPU — pode ser combinado com FSR ou AMD CAS)
        ui.horizontal(|ui| {
            let mut aa_on = state.config.video.anti_aliasing;
            if ui
                .checkbox(&mut aa_on, "Anti-Serrilhado (FXAA)")
                .on_hover_text(
                    "Suaviza bordas serrilhadas na GPU (FXAA 3.11) em tempo real.\n\
                     Pode ser usado sozinho ou combinado com FSR 1.0 / AMD CAS.",
                )
                .changed()
            {
                actions.push(UiAction::SetAntiAliasing(aa_on));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new("GPU")
                        .monospace()
                        .size(10.5)
                        .color(with_alpha(palette.text_secondary, alpha)),
                );
            });
        });

        ui.add_space(6.0);

        // Crop / Overscan em GPU (0.0..=15.0% + botões rápidos + keycap Ctrl+Scroll)
        let mut overscan = state.config.video.overscan_percent;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Crop / Overscan")
                    .size(12.0)
                    .color(with_alpha(palette.text_secondary, alpha)),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                draw_keycap_alpha(ui, "Ctrl+Scroll", palette, alpha);
                ui.label(
                    RichText::new(format!("{overscan:.1}%"))
                        .monospace()
                        .size(11.5)
                        .color(with_alpha(palette.text_secondary, alpha)),
                );
            });
        });

        let overscan_slider =
            egui::Slider::new(&mut overscan, MIN_OVERSCAN_PERCENT..=MAX_OVERSCAN_PERCENT)
                .step_by(0.5)
                .show_value(false);
        if ui
            .add_sized([ui.available_width(), 18.0], overscan_slider)
            .changed()
        {
            actions.push(UiAction::SetOverscanPercent(overscan));
        }

        ui.horizontal(|ui| {
            for &(preset_pct, label) in &[(0.0_f32, "0%"), (2.5_f32, "2.5%"), (5.0_f32, "5%")] {
                let is_active = (state.config.video.overscan_percent - preset_pct).abs() < 0.05;
                let (fill, border, fg) = if is_active {
                    (palette.accent_soft, palette.accent, palette.accent)
                } else {
                    (palette.surface_subtle, palette.border, palette.text_primary)
                };
                let btn = egui::Button::new(
                    RichText::new(label)
                        .size(11.5)
                        .color(with_alpha(fg, alpha)),
                )
                .fill(with_alpha(fill, alpha))
                .stroke(Stroke::new(1.0_f32, with_alpha(border, alpha)))
                .rounding(Rounding::same(6.0));
                if ui.add(btn).clicked() && !is_active {
                    actions.push(UiAction::SetOverscanPercent(preset_pct));
                }
            }
        });

        ui.add_space(6.0);

        // Deinterlacing em tempo real para sinais entrelaçados (480i/1080i)
        ui.label(
            RichText::new("Deinterlacing (480i / 1080i)")
                .size(12.0)
                .color(with_alpha(palette.text_secondary, alpha)),
        );
        let deint_modes = [
            (DeinterlaceMode::Off, DeinterlaceMode::Off.label()),
            (DeinterlaceMode::Bob, DeinterlaceMode::Bob.label()),
            (DeinterlaceMode::Yadif, DeinterlaceMode::Yadif.label()),
        ];
        if let Some(new_deint) = segmented_selector(
            ui,
            state.config.video.deinterlace,
            &deint_modes,
            palette,
            alpha,
        ) {
            actions.push(UiAction::SetDeinterlace(new_deint));
        }
    });
}

fn render_color_card(
    ui: &mut egui::Ui,
    state: &SettingsDrawerState<'_>,
    palette: &UiPalette,
    alpha: f32,
    actions: &mut Vec<UiAction>,
) {
    section_card(
        ui,
        "Imagem & Cor",
        "GPU em tempo real",
        palette,
        alpha,
        |ui| {
            let mut color = state.config.color;
            let mut changed = false;

            changed |= color_slider_row(ui, "Brilho", &mut color.brightness, palette, alpha);
            changed |= color_slider_row(ui, "Contraste", &mut color.contrast, palette, alpha);
            changed |= color_slider_row(ui, "Saturação", &mut color.saturation, palette, alpha);
            changed |= color_slider_row(ui, "Gama", &mut color.gamma, palette, alpha);

            ui.add_space(4.0);
            ui.label(
                RichText::new("Color Range")
                    .size(12.0)
                    .color(with_alpha(palette.text_secondary, alpha)),
            );

            let ranges = [
                (ColorRange::Auto, "Auto"),
                (ColorRange::Full, "Full (0-255)"),
                (ColorRange::Limited, "Limited (16-235)"),
            ];
            if let Some(new_range) =
                segmented_selector(ui, color.color_range, &ranges, palette, alpha)
            {
                color.color_range = new_range;
                changed = true;
            }

            if changed {
                actions.push(UiAction::UpdateColorSettings(color.sanitized()));
            }

            ui.add_space(6.0);
            let is_modified = state.config.color != ColorConfig::default();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let reset_btn = egui::Button::new(RichText::new("Resetar Cores").size(12.0))
                    .rounding(Rounding::same(8.0));
                if ui.add_enabled(is_modified, reset_btn).clicked() {
                    actions.push(UiAction::ResetColorSettings);
                }
            });
        },
    );
}

fn render_audio_card(
    ui: &mut egui::Ui,
    state: &SettingsDrawerState<'_>,
    palette: &UiPalette,
    alpha: f32,
    actions: &mut Vec<UiAction>,
) {
    section_card(ui, "Áudio", "WASAPI dedicado", palette, alpha, |ui| {
        // Toggle ativo + botão Mute rápido
        ui.horizontal(|ui| {
            let mut enabled = state.audio_enabled;
            if ui.checkbox(&mut enabled, "Áudio ativo").changed() {
                actions.push(UiAction::SetAudioEnabled(enabled));
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if keycap_button(
                    ui,
                    "drawer_btn_mute",
                    if state.audio_muted { "Mutado" } else { "Mute" },
                    Some("M"),
                    if state.audio_muted {
                        KeycapButtonTone::CrabSoft
                    } else {
                        KeycapButtonTone::Subtle
                    },
                    state.audio_enabled,
                    Vec2::ZERO,
                    palette,
                    alpha,
                )
                .clicked()
                {
                    actions.push(UiAction::ToggleMute);
                }
            });
        });

        ui.add_space(4.0);

        // Entrada WASAPI
        ui.label(
            RichText::new("Entrada (Placa)")
                .size(12.0)
                .color(with_alpha(palette.text_secondary, alpha)),
        );
        let current_input = state
            .config
            .audio
            .input_device
            .as_deref()
            .unwrap_or("(Automático / Nenhum)");
        egui::ComboBox::from_id_salt("audio_input_combo")
            .width(ui.available_width())
            .selected_text(current_input)
            .show_ui(ui, |ui| {
                if state.audio_inventory.inputs.is_empty() {
                    ui.label("Nenhuma entrada WASAPI encontrada");
                } else {
                    for dev in &state.audio_inventory.inputs {
                        let is_sel =
                            state.config.audio.input_device.as_deref() == Some(dev.name.as_str());
                        if ui.selectable_label(is_sel, &dev.name).clicked() && !is_sel {
                            actions.push(UiAction::SelectAudioDevices {
                                input: Some(dev.name.clone()),
                                output: state.config.audio.output_device.clone(),
                            });
                        }
                    }
                }
            });

        ui.add_space(4.0);

        // Saída WASAPI
        ui.label(
            RichText::new("Saída (Fone / Caixas)")
                .size(12.0)
                .color(with_alpha(palette.text_secondary, alpha)),
        );
        let current_output = state
            .config
            .audio
            .output_device
            .as_deref()
            .unwrap_or("Padrão do Sistema");
        egui::ComboBox::from_id_salt("audio_output_combo")
            .width(ui.available_width())
            .selected_text(current_output)
            .show_ui(ui, |ui| {
                let is_default_sel = state.config.audio.output_device.is_none();
                if ui
                    .selectable_label(is_default_sel, "Padrão do Sistema")
                    .clicked()
                    && !is_default_sel
                {
                    actions.push(UiAction::SelectAudioDevices {
                        input: state.config.audio.input_device.clone(),
                        output: None,
                    });
                }
                for dev in &state.audio_inventory.outputs {
                    let is_sel =
                        state.config.audio.output_device.as_deref() == Some(dev.name.as_str());
                    if ui.selectable_label(is_sel, &dev.name).clicked() && !is_sel {
                        actions.push(UiAction::SelectAudioDevices {
                            input: state.config.audio.input_device.clone(),
                            output: Some(dev.name.clone()),
                        });
                    }
                }
            });

        ui.add_space(6.0);

        // Volume 0%..=150%
        let mut vol_pct = (state.audio_volume * 100.0).round() as i32;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Volume")
                    .size(12.5)
                    .color(with_alpha(palette.text_primary, alpha)),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(format!("{vol_pct}%"))
                        .monospace()
                        .size(12.0)
                        .color(with_alpha(palette.text_secondary, alpha)),
                );
            });
        });
        let vol_slider = egui::Slider::new(
            &mut vol_pct,
            (MIN_VOLUME * 100.0) as i32..=(MAX_VOLUME * 100.0) as i32,
        )
        .show_value(false);
        if ui.add_sized([ui.available_width(), 20.0], vol_slider).changed() {
            actions.push(UiAction::SetVolume(vol_pct as f32 / 100.0));
        }

        ui.add_space(4.0);

        // Buffer alvo 10..=50 ms
        let mut buf_ms = state.audio_buffer_ms;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Buffer alvo")
                    .size(12.5)
                    .color(with_alpha(palette.text_primary, alpha)),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(format!("{buf_ms} ms"))
                        .monospace()
                        .size(12.0)
                        .color(with_alpha(palette.text_secondary, alpha)),
                );
            });
        });
        let buf_slider = egui::Slider::new(&mut buf_ms, MIN_BUFFER_MS..=MAX_BUFFER_MS)
            .show_value(false);
        if ui.add_sized([ui.available_width(), 20.0], buf_slider).changed() {
            actions.push(UiAction::SetAudioBufferMs(buf_ms));
        }

        ui.add_space(4.0);

        // Delay fino -20..=+200 ms + botões rápidos -10 / 0 / +10 ms
        let mut delay_ms = state.audio_delay_offset_ms;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Delay fino")
                    .size(12.5)
                    .color(with_alpha(palette.text_primary, alpha)),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(format!(
                        "{delay_ms:+} ms (alvo {} ms)",
                        state.audio_effective_target_ms
                    ))
                    .monospace()
                    .size(11.5)
                    .color(with_alpha(palette.text_secondary, alpha)),
                );
            });
        });
        let delay_slider =
            egui::Slider::new(&mut delay_ms, MIN_DELAY_OFFSET_MS..=MAX_DELAY_OFFSET_MS)
                .show_value(false);
        if ui
            .add_sized([ui.available_width(), 20.0], delay_slider)
            .changed()
        {
            actions.push(UiAction::SetAudioDelayOffsetMs(delay_ms));
        }

        ui.horizontal(|ui| {
            if ui
                .add(egui::Button::new(RichText::new("-10 ms").size(11.5)).rounding(Rounding::same(6.0)))
                .clicked()
            {
                actions.push(UiAction::SetAudioDelayOffsetMs(
                    state.audio_delay_offset_ms.saturating_sub(10),
                ));
            }
            if ui
                .add(egui::Button::new(RichText::new("0 ms").size(11.5)).rounding(Rounding::same(6.0)))
                .clicked()
            {
                actions.push(UiAction::SetAudioDelayOffsetMs(0));
            }
            if ui
                .add(egui::Button::new(RichText::new("+10 ms").size(11.5)).rounding(Rounding::same(6.0)))
                .clicked()
            {
                actions.push(UiAction::SetAudioDelayOffsetMs(
                    state.audio_delay_offset_ms.saturating_add(10),
                ));
            }
        });

        ui.add_space(6.0);

        // Botão de destaque secundário Resetar Áudio + linha de status
        if keycap_button(
            ui,
            "drawer_btn_reset_audio",
            "Resetar Áudio",
            Some("Ctrl+R"),
            KeycapButtonTone::AccentSoft,
            state.audio_enabled,
            Vec2::new(ui.available_width(), 30.0),
            palette,
            alpha,
        )
        .clicked()
        {
            actions.push(UiAction::ResetAudio);
        }

        ui.add_space(2.0);
        match state.audio_status {
            AudioStatus::Running {
                output_rate,
                channels,
                ..
            } => {
                ui.label(
                    RichText::new(format!(
                        "Rodando • {} kHz • {} ch",
                        output_rate / 1000,
                        channels
                    ))
                    .monospace()
                    .size(11.5)
                    .color(with_alpha(palette.success, alpha)),
                );
            }
            AudioStatus::Error(msg) => {
                ui.label(
                    RichText::new(format!("Erro: {msg}"))
                        .size(11.5)
                        .color(with_alpha(palette.danger, alpha)),
                );
            }
            AudioStatus::Stopped => {
                let status_label = if state.audio_enabled {
                    "Aguardando dispositivo de entrada"
                } else {
                    "Áudio desabilitado"
                };
                ui.label(
                    RichText::new(status_label)
                        .size(11.5)
                        .color(with_alpha(palette.text_secondary, alpha)),
                );
            }
        }
    });
}

fn render_replay_card(
    ui: &mut egui::Ui,
    state: &SettingsDrawerState<'_>,
    palette: &UiPalette,
    alpha: f32,
    actions: &mut Vec<UiAction>,
) {
    section_card(
        ui,
        "Replay Buffer (Instant Replay)",
        "H.264 GPU • MP4",
        palette,
        alpha,
        |ui| {
            let mut replay: ReplayConfig = state.config.replay.clone();
            let mut enabled = replay.enabled;
            if ui.checkbox(&mut enabled, "Ativar Replay Buffer").changed() {
                actions.push(UiAction::SetReplayEnabled(enabled));
            }
            ui.label(
                RichText::new("Grava os últimos minutos continuamente em H.264 na GPU")
                    .size(11.0)
                    .color(with_alpha(palette.text_secondary, alpha)),
            );

            ui.add_space(6.0);

            let mut config_changed = false;

            // Duração do buffer: presets rápidos + slider fino + estimativa de cache
            let est_mb = estimate_buffer_size_mb(
                replay.duration_secs,
                replay.bitrate_mbps,
                replay.include_audio,
            );
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Duração")
                        .size(12.0)
                        .color(with_alpha(palette.text_secondary, alpha)),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!(
                            "{} • ~{} MB em cache",
                            format_rec_duration(u64::from(replay.duration_secs)),
                            est_mb
                        ))
                        .monospace()
                        .size(11.5)
                        .color(with_alpha(palette.text_secondary, alpha)),
                    );
                });
            });

            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                for &(secs, label) in &[
                    (30_u32, "30s"),
                    (60_u32, "1m"),
                    (120_u32, "2m"),
                    (300_u32, "5m"),
                    (600_u32, "10m"),
                ] {
                    let is_active = replay.duration_secs == secs;
                    let (fill, border, fg) = if is_active {
                        (palette.accent_soft, palette.accent, palette.accent)
                    } else {
                        (palette.surface_subtle, palette.border, palette.text_primary)
                    };
                    let btn = egui::Button::new(
                        RichText::new(label)
                            .size(11.5)
                            .color(with_alpha(fg, alpha)),
                    )
                    .fill(with_alpha(fill, alpha))
                    .stroke(Stroke::new(1.0_f32, with_alpha(border, alpha)))
                    .rounding(Rounding::same(6.0));
                    if ui.add(btn).clicked() && !is_active {
                        replay.duration_secs = secs;
                        config_changed = true;
                    }
                }
            });

            let dur_slider = egui::Slider::new(
                &mut replay.duration_secs,
                MIN_REPLAY_DURATION_SECS..=MAX_REPLAY_DURATION_SECS,
            )
            .step_by(5.0)
            .show_value(false);
            if ui
                .add_sized([ui.available_width(), 18.0], dur_slider)
                .changed()
            {
                config_changed = true;
            }

            ui.add_space(4.0);

            // FPS do Replay Buffer (30 / 60 fps)
            ui.label(
                RichText::new("Taxa de quadros")
                    .size(12.0)
                    .color(with_alpha(palette.text_secondary, alpha)),
            );
            let fps_modes = [(30_u32, "30 fps"), (60_u32, "60 fps")];
            if let Some(new_fps) =
                segmented_selector(ui, replay.fps, &fps_modes, palette, alpha)
            {
                replay.fps = new_fps;
                config_changed = true;
            }

            ui.add_space(6.0);

            // Qualidade / Bitrate (4..=30 Mbps)
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Qualidade (Bitrate)")
                        .size(12.0)
                        .color(with_alpha(palette.text_secondary, alpha)),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("{} Mbps", replay.bitrate_mbps))
                            .monospace()
                            .size(11.5)
                            .color(with_alpha(palette.text_secondary, alpha)),
                    );
                });
            });
            let br_slider = egui::Slider::new(
                &mut replay.bitrate_mbps,
                MIN_REPLAY_BITRATE_MBPS..=MAX_REPLAY_BITRATE_MBPS,
            )
            .show_value(false);
            if ui
                .add_sized([ui.available_width(), 18.0], br_slider)
                .changed()
            {
                config_changed = true;
            }

            ui.add_space(4.0);

            // Áudio AAC nos clipes
            if ui
                .checkbox(&mut replay.include_audio, "Incluir áudio do jogo (AAC)")
                .on_hover_text(
                    "Grava o áudio WASAPI da placa (pré-mute local) junto com o vídeo no clipe .mp4",
                )
                .changed()
            {
                config_changed = true;
            }

            if config_changed {
                actions.push(UiAction::UpdateReplayConfig(replay.sanitized()));
            }

            ui.add_space(6.0);

            // Linha de status em tempo real
            let mut has_buffered_data = false;
            match state.replay_status {
                ReplayStatus::Buffering {
                    buffered_secs,
                    target_secs,
                    segment_count,
                    cache_bytes,
                    hw_accel,
                    dropped_frames,
                } => {
                    has_buffered_data = *buffered_secs > 0.0 || *segment_count > 0;
                    let shown = (*buffered_secs as u64).min(u64::from(*target_secs));
                    let enc_label = if *hw_accel {
                        "GPU H.264"
                    } else {
                        "Software H.264"
                    };
                    let cache_mb = *cache_bytes as f64 / (1024.0 * 1024.0);
                    let drops_suffix = if *dropped_frames > 0 {
                        format!(" • Drops: {dropped_frames}")
                    } else {
                        String::new()
                    };
                    let color = if *hw_accel && *dropped_frames == 0 {
                        palette.success
                    } else {
                        palette.warning
                    };
                    ui.label(
                        RichText::new(format!(
                            "Buffer: {} / {} • {enc_label} • {cache_mb:.1} MB{drops_suffix}",
                            format_rec_duration(shown),
                            format_rec_duration(u64::from(*target_secs)),
                        ))
                        .monospace()
                        .size(11.5)
                        .color(with_alpha(color, alpha)),
                    );
                }
                ReplayStatus::Error(msg) => {
                    ui.label(
                        RichText::new(format!("Erro: {msg}"))
                            .size(11.5)
                            .color(with_alpha(palette.accent_crab, alpha)),
                    );
                }
                ReplayStatus::Stopped => {
                    let msg = if state.config.replay.enabled && !state.stream_active {
                        "Aguardando vídeo ativo para iniciar buffer..."
                    } else {
                        "Desligado (zero uso de GPU/disco)"
                    };
                    ui.label(
                        RichText::new(msg)
                            .size(11.5)
                            .color(with_alpha(palette.text_secondary, alpha)),
                    );
                }
            }

            ui.add_space(6.0);

            // Botão destaque "Salvar Clipe" com keycap F10 + secundário "Abrir Pasta de Clipes"
            let can_save = state.config.replay.enabled
                && state.stream_active
                && has_buffered_data
                && !state.clip_save_in_progress;

            let save_label = if state.clip_save_in_progress {
                "Salvando clipe..."
            } else {
                "Salvar Clipe"
            };
            let save_tone = if can_save {
                KeycapButtonTone::AccentSolid
            } else {
                KeycapButtonTone::Subtle
            };

            if keycap_button(
                ui,
                "drawer_btn_save_replay_clip",
                save_label,
                if state.clip_save_in_progress {
                    None
                } else {
                    Some("F10")
                },
                save_tone,
                can_save,
                Vec2::new(ui.available_width(), 30.0),
                palette,
                alpha,
            )
            .on_hover_text("Salva os últimos minutos gravados no Replay Buffer em .mp4")
            .clicked()
            {
                actions.push(UiAction::SaveReplayClip);
            }

            ui.add_space(4.0);

            let open_folder_btn = egui::Button::new(
                RichText::new("Abrir Pasta de Clipes")
                    .size(12.0)
                    .color(with_alpha(palette.text_primary, alpha)),
            )
            .fill(with_alpha(palette.surface_subtle, alpha))
            .stroke(Stroke::new(1.0_f32, with_alpha(palette.border, alpha)))
            .rounding(Rounding::same(RADIUS_CONTROL))
            .min_size(Vec2::new(ui.available_width(), 27.0));

            if ui
                .add(open_folder_btn)
                .on_hover_text("Abrir a pasta de clipes .mp4 no Explorador de Arquivos")
                .clicked()
            {
                actions.push(UiAction::OpenClipsFolder);
            }
        },
    );
}

fn render_extras_card(
    ui: &mut egui::Ui,
    state: &SettingsDrawerState<'_>,
    palette: &UiPalette,
    alpha: f32,
    actions: &mut Vec<UiAction>,
) {
    section_card(
        ui,
        "Captura, Telemetria & Extras",
        "PNG • REC • Discord",
        palette,
        alpha,
        |ui| {
            ui.horizontal(|ui| {
                let mut fps_on = state.show_fps_counter;
                if ui
                    .checkbox(&mut fps_on, "Contador de FPS")
                    .on_hover_text(
                        "Exibe uma pílula discreta com o FPS atual no canto superior esquerdo (ocultada automaticamente enquanto o HUD completo F3 estiver aberto)",
                    )
                    .changed()
                {
                    actions.push(UiAction::SetShowFpsCounter(fps_on));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new("Compacto")
                            .size(11.0)
                            .color(with_alpha(palette.text_secondary, alpha)),
                    );
                });
            });

            ui.add_space(2.0);

            ui.horizontal(|ui| {
                let mut telemetry_on = state.show_telemetry;
                if ui.checkbox(&mut telemetry_on, "HUD de Telemetria").changed() {
                    actions.push(UiAction::ToggleTelemetry);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    draw_keycap_alpha(ui, "F3", palette, alpha);
                });
            });

            ui.add_space(6.0);

            ui.columns(2, |cols| {
                let col0_w = cols[0].available_width() - 2.0;
                if keycap_button(
                    &mut cols[0],
                    "drawer_btn_screenshot",
                    "PNG",
                    Some("F12"),
                    KeycapButtonTone::Subtle,
                    state.stream_active,
                    Vec2::new(col0_w, 28.0),
                    palette,
                    alpha,
                )
                .on_hover_text("Captura apenas o frame cru do vídeo em PNG (sem HUD)")
                .clicked()
                {
                    actions.push(UiAction::CaptureScreenshot);
                }

                let rec_enabled = state.stream_active || state.is_recording;
                let (rec_label, rec_tone) = if state.is_recording {
                    ("● Parar REC", KeycapButtonTone::CrabSoft)
                } else {
                    ("Gravar", KeycapButtonTone::Subtle)
                };

                let col1_w = cols[1].available_width() - 2.0;
                if keycap_button(
                    &mut cols[1],
                    "drawer_btn_record",
                    rec_label,
                    Some("F9"),
                    rec_tone,
                    rec_enabled,
                    Vec2::new(col1_w, 28.0),
                    palette,
                    alpha,
                )
                .on_hover_text("Despejo direto do stream de vídeo em .mkv sem re-encode na CPU")
                .clicked()
                {
                    actions.push(UiAction::ToggleRecording);
                }
            });

            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "Gravação direta (.mkv via stream-record): despejo de vídeo sem re-encode na CPU.",
                )
                .size(11.0)
                .color(with_alpha(palette.text_secondary, alpha)),
            );

            ui.add_space(6.0);
            let mut discord_title = state.discord_friendly_title;
            if ui
                .checkbox(&mut discord_title, "Título limpo para Discord")
                .on_hover_text(
                    "Mantém o título da janela fixo em \"CrabCapture\" para evitar que a captura do Discord perca o foco",
                )
                .changed()
            {
                actions.push(UiAction::SetDiscordFriendlyTitle(discord_title));
            }
        },
    );
}

fn render_window_card(
    ui: &mut egui::Ui,
    state: &SettingsDrawerState<'_>,
    palette: &UiPalette,
    alpha: f32,
    actions: &mut Vec<UiAction>,
) {
    section_card(
        ui,
        "Janela & Aparência",
        "Tema • Viewport • Win32",
        palette,
        alpha,
        |ui| {
            // Seletor visual de tema em tempo real (grade 2x3 com 3 bolinhas de preview)
            let active_theme = state.config.window.theme;
            let theme_status = if active_theme == ThemeMode::System {
                if palette.is_dark {
                    "Sistema • Escuro"
                } else {
                    "Sistema • Claro"
                }
            } else {
                active_theme.display_name()
            };

            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Tema da interface")
                        .size(12.0)
                        .color(with_alpha(palette.text_secondary, alpha)),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(theme_status)
                            .size(11.0)
                            .color(with_alpha(palette.accent, alpha)),
                    );
                });
            });

            let themes = ThemeMode::all();
            let gap = 6.0_f32;
            let chip_w = ((ui.available_width() - gap) * 0.5).max(120.0);

            for pair in themes.chunks(2) {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    for &mode in pair {
                        let is_active = active_theme == mode;
                        if render_theme_chip(ui, mode, is_active, chip_w, palette, alpha) {
                            actions.push(UiAction::SetTheme(mode));
                        }
                    }
                });
            }

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);

            ui.label(
                RichText::new("Modo de exibição")
                    .size(12.0)
                    .color(with_alpha(palette.text_secondary, alpha)),
            );

        let display_modes = [
            (DisplayMode::Windowed, DisplayMode::Windowed.label()),
            (
                DisplayMode::BorderlessWindowed,
                DisplayMode::BorderlessWindowed.label(),
            ),
            (DisplayMode::Fullscreen, DisplayMode::Fullscreen.label()),
        ];
        if let Some(new_mode) =
            segmented_selector_proportional(ui, state.display_mode, &display_modes, palette, alpha)
        {
            actions.push(UiAction::SetDisplayMode(new_mode));
        }

        let mode_hint = match state.display_mode {
            DisplayMode::Windowed => "Janela redimensionável com barra de título",
            DisplayMode::BorderlessWindowed => "Sem bordas no monitor atual — Alt+Tab instantâneo",
            DisplayMode::Fullscreen => "Tela cheia nativa do monitor",
        };
        ui.label(
            RichText::new(mode_hint)
                .size(11.0)
                .color(with_alpha(palette.text_secondary, alpha)),
        );

        ui.add_space(6.0);

        ui.horizontal(|ui| {
            let mut top = state.always_on_top;
            if ui.checkbox(&mut top, "Sempre no Topo").changed() {
                actions.push(UiAction::ToggleAlwaysOnTop);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                draw_keycap_alpha(ui, "Ctrl+T", palette, alpha);
            });
        });

        ui.horizontal(|ui| {
            let mut prevent_sleep = state.prevent_sleep;
            if ui
                .checkbox(&mut prevent_sleep, "Impedir descanso de tela (Wake Lock)")
                .changed()
            {
                actions.push(UiAction::SetPreventSleep(prevent_sleep));
            }
            if state.wake_lock_active {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new("ativo")
                            .size(11.0)
                            .strong()
                            .color(with_alpha(palette.success, alpha)),
                    );
                });
            }
        });

        let mut auto_reconnect = state.auto_reconnect;
        if ui
            .checkbox(&mut auto_reconnect, "Reconexão automática USB / sinal")
            .changed()
        {
            actions.push(UiAction::SetAutoReconnect(auto_reconnect));
        }

        ui.add_space(6.0);
        ui.separator();
        ui.add_space(4.0);

        let shortcuts = [
            ("Tab / F1", "Abrir / fechar configurações"),
            ("F3", "HUD de Telemetria (FPS / Áudio)"),
            ("F9", "Gravar / parar stream (.mkv)"),
            ("F10", "Salvar clipe (Replay Buffer)"),
            ("F12", "Screenshot PNG limpa"),
            ("Alt+Enter / F11", "Alternar Tela Cheia / Janela"),
            ("Ctrl+Scroll", "Ajustar Crop / Overscan (±0.5%)"),
            ("Ctrl+0", "Resetar Overscan (0%)"),
            ("M", "Mutar / desmutar áudio"),
            ("Ctrl+R", "Resetar apenas o áudio"),
            ("R", "Reconectar vídeo e áudio"),
            ("Ctrl+T", "Sempre no Topo"),
            ("Esc", "Fechar painel / sair Tela Cheia"),
        ];

        egui::Grid::new("shortcuts_legend_grid")
            .num_columns(2)
            .spacing([10.0, 5.0])
            .show(ui, |ui| {
                for (keys, desc) in shortcuts {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let mut parts = keys.split(" / ").peekable();
                        while let Some(part) = parts.next() {
                            draw_keycap_alpha(ui, part, palette, alpha);
                            if parts.peek().is_some() {
                                ui.label(
                                    RichText::new("/")
                                        .size(10.5)
                                        .color(with_alpha(palette.text_secondary, alpha)),
                                );
                            }
                        }
                    });
                    ui.label(
                        RichText::new(desc)
                            .size(11.5)
                            .color(with_alpha(palette.text_secondary, alpha)),
                    );
                    ui.end_row();
                }
            });
    });
}

fn render_updates_card(
    ui: &mut egui::Ui,
    state: &SettingsDrawerState<'_>,
    palette: &UiPalette,
    alpha: f32,
    actions: &mut Vec<UiAction>,
) {
    let ver_tag = format!("v{}", state.current_version);
    section_card(
        ui,
        "Sistema & Atualizações",
        &ver_tag,
        palette,
        alpha,
        |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("Versão atual: v{}", state.current_version))
                        .size(12.0)
                        .color(with_alpha(palette.text_primary, alpha)),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("libmpv: {}", state.libmpv_origin_label))
                            .monospace()
                            .size(11.0)
                            .color(with_alpha(palette.text_secondary, alpha)),
                    );
                });
            });

            ui.add_space(4.0);

            let mut auto_check = state.auto_check_updates;
            if ui
                .checkbox(&mut auto_check, "Verificar atualizações ao iniciar")
                .changed()
            {
                actions.push(UiAction::SetAutoCheckUpdates(auto_check));
            }

            ui.add_space(6.0);

            let busy = matches!(
                state.update_status,
                UpdateUiStatus::Checking
                    | UpdateUiStatus::Downloading { .. }
                    | UpdateUiStatus::Verifying
                    | UpdateUiStatus::Applying
            );

            ui.horizontal(|ui| {
                let check_btn = egui::Button::new(
                    RichText::new(if matches!(state.update_status, UpdateUiStatus::Checking) {
                        "Verificando..."
                    } else {
                        "Verificar atualizações"
                    })
                    .size(12.0),
                )
                .rounding(Rounding::same(8.0));

                if ui.add_enabled(!busy, check_btn).clicked() {
                    actions.push(UiAction::CheckForUpdates);
                }

                match state.update_status {
                    UpdateUiStatus::UpToDate => {
                        ui.label(
                            RichText::new("Atualizado")
                                .size(11.5)
                                .color(with_alpha(palette.success, alpha)),
                        );
                    }
                    UpdateUiStatus::Checking => {
                        ui.add(egui::Spinner::new().size(14.0));
                    }
                    UpdateUiStatus::Available { version, .. } => {
                        ui.label(
                            RichText::new(format!("Nova versão v{version}"))
                                .size(11.5)
                                .strong()
                                .color(with_alpha(palette.accent, alpha)),
                        );
                    }
                    _ => {}
                }
            });

            match state.update_status {
                UpdateUiStatus::Available {
                    version,
                    notes_summary,
                } => {
                    ui.add_space(6.0);
                    if !notes_summary.is_empty() {
                        ui.label(
                            RichText::new(notes_summary)
                                .size(11.0)
                                .color(with_alpha(palette.text_secondary, alpha)),
                        );
                        ui.add_space(6.0);
                    }

                    let dl_btn = egui::Button::new(
                        RichText::new(format!("Baixar e Atualizar para v{version}"))
                            .size(12.5)
                            .strong()
                            .color(with_alpha(palette.on_accent, alpha)),
                    )
                    .fill(with_alpha(palette.accent, alpha))
                    .rounding(Rounding::same(8.0))
                    .min_size(Vec2::new(ui.available_width(), 30.0));

                    if ui.add(dl_btn).clicked() {
                        actions.push(UiAction::StartUpdateDownload);
                    }
                }
                UpdateUiStatus::Downloading {
                    downloaded_bytes,
                    total_bytes,
                } => {
                    ui.add_space(6.0);
                    let dl_mb = *downloaded_bytes as f64 / (1024.0 * 1024.0);
                    let (frac, text) = match total_bytes {
                        Some(total) if *total > 0 => {
                            let tot_mb = *total as f64 / (1024.0 * 1024.0);
                            (
                                (*downloaded_bytes as f32 / *total as f32).clamp(0.0, 1.0),
                                format!("Baixando... {dl_mb:.1} / {tot_mb:.1} MB"),
                            )
                        }
                        _ => (0.0_f32, format!("Baixando... {dl_mb:.1} MB")),
                    };
                    ui.add(
                        egui::ProgressBar::new(frac)
                            .text(text)
                            .animate(total_bytes.is_none()),
                    );
                }
                UpdateUiStatus::Verifying => {
                    ui.add_space(6.0);
                    ui.add(
                        egui::ProgressBar::new(1.0)
                            .text("Verificando integridade SHA-256...")
                            .animate(true),
                    );
                }
                UpdateUiStatus::Applying => {
                    ui.add_space(6.0);
                    ui.add(
                        egui::ProgressBar::new(1.0)
                            .text("Aplicando atualização e reiniciando...")
                            .animate(true),
                    );
                }
                UpdateUiStatus::Failed(msg) => {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(msg)
                            .size(11.0)
                            .color(with_alpha(palette.danger, alpha)),
                    );
                }
                UpdateUiStatus::Idle | UpdateUiStatus::Checking | UpdateUiStatus::UpToDate => {}
            }
        },
    );
}

fn render_theme_chip(
    ui: &mut egui::Ui,
    mode: ThemeMode,
    is_active: bool,
    width: f32,
    palette: &UiPalette,
    alpha: f32,
) -> bool {
    let base_fill = if is_active {
        palette.accent_soft
    } else {
        palette.surface_subtle
    };
    let base_stroke = if is_active {
        Stroke::new(1.5_f32, with_alpha(palette.accent, alpha))
    } else {
        Stroke::new(1.0_f32, with_alpha(palette.border, alpha))
    };

    let frame = Frame::none()
        .fill(with_alpha(base_fill, alpha))
        .stroke(base_stroke)
        .rounding(Rounding::same(RADIUS_CONTROL))
        .inner_margin(egui::Margin::symmetric(8.0, 6.0));

    let swatches = mode.preview_swatches();
    let mut prepared = frame.begin(ui);
    {
        let content = &mut prepared.content_ui;
        let inner_w = (width - 16.0).max(80.0);
        content.set_width(inner_w);
        content.spacing_mut().item_spacing.y = 4.0;

        // Linha 1: 3 bolinhas de preview [panel_bg, card_bg, accent] + marcador ativo
        content.horizontal(|ui| {
            let (swatches_rect, _) =
                ui.allocate_exact_size(Vec2::new(40.0, 12.0), egui::Sense::hover());
            let painter = ui.painter();
            let ring_stroke = Stroke::new(1.0_f32, with_alpha(palette.border_strong, alpha));
            for (idx, color) in swatches.into_iter().enumerate() {
                let cx = swatches_rect.left() + 6.0 + (idx as f32) * 13.5;
                let cy = swatches_rect.center().y;
                let center = Pos2::new(cx, cy);
                painter.circle_filled(center, 5.0, with_alpha(color, alpha));
                painter.circle_stroke(center, 5.0, ring_stroke);
            }

            if is_active {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (dot_rect, _) =
                        ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
                    ui.painter().circle_filled(
                        dot_rect.center(),
                        3.4,
                        with_alpha(palette.accent, alpha),
                    );
                });
            }
        });

        // Linha 2: Nome do tema
        let mut label = RichText::new(mode.display_name())
            .size(11.5)
            .color(with_alpha(palette.text_primary, alpha));
        if is_active {
            label = label.strong();
        }
        content.label(label);
    }

    let space_resp = prepared.allocate_space(ui);
    let resp = ui.interact(
        space_resp.rect,
        ui.make_persistent_id(("theme_preset_chip", mode as u8)),
        egui::Sense::click(),
    );

    if resp.hovered() && !is_active {
        prepared.frame.fill = with_alpha(palette.surface_hover, alpha);
        prepared.frame.stroke = Stroke::new(1.0_f32, with_alpha(palette.border_strong, alpha));
    }

    prepared.paint(ui);
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.clicked() && !is_active
}

fn color_slider_row(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut i64,
    palette: &UiPalette,
    alpha: f32,
) -> bool {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(label)
                .size(12.5)
                .color(with_alpha(palette.text_primary, alpha)),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                RichText::new(format!("{:+}", *value))
                    .monospace()
                    .size(12.0)
                    .color(with_alpha(palette.text_secondary, alpha)),
            );
        });
    });

    let slider = egui::Slider::new(value, -100..=100).show_value(false);
    ui.add_sized([ui.available_width(), 18.0], slider).changed()
}

fn segmented_selector<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    current: T,
    options: &[(T, &str)],
    palette: &UiPalette,
    alpha: f32,
) -> Option<T> {
    let mut selected = None;

    Frame::none()
        .fill(with_alpha(palette.surface_subtle, alpha))
        .stroke(Stroke::new(1.0_f32, with_alpha(palette.border, alpha)))
        .rounding(Rounding::same(9.0))
        .inner_margin(egui::Margin::same(3.0))
        .show(ui, |ui| {
            let count = options.len().max(1) as f32;
            let spacing = 3.0;
            let total_spacing = spacing * (count - 1.0);
            let btn_w = ((ui.available_width() - total_spacing) / count).max(40.0);

            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = spacing;
                for &(value, label) in options {
                    let is_active = value == current;
                    let (fill, text_color) = if is_active {
                        (palette.accent, palette.on_accent)
                    } else {
                        (Color32::TRANSPARENT, palette.text_secondary)
                    };

                    let btn = egui::Button::new(
                        RichText::new(label)
                            .size(11.5)
                            .color(with_alpha(text_color, alpha)),
                    )
                    .fill(with_alpha(fill, alpha))
                    .stroke(Stroke::NONE)
                    .rounding(Rounding::same(7.0))
                    .min_size(Vec2::new(btn_w, 25.0));

                    if ui.add(btn).clicked() && !is_active {
                        selected = Some(value);
                    }
                }
            });
        });

    selected
}

fn segmented_selector_proportional<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    current: T,
    options: &[(T, &str)],
    palette: &UiPalette,
    alpha: f32,
) -> Option<T> {
    let mut selected = None;

    Frame::none()
        .fill(with_alpha(palette.surface_subtle, alpha))
        .stroke(Stroke::new(1.0_f32, with_alpha(palette.border, alpha)))
        .rounding(Rounding::same(9.0))
        .inner_margin(egui::Margin::same(3.0))
        .show(ui, |ui| {
            let count = options.len().max(1);
            let spacing = 3.0_f32;
            let total_spacing = spacing * (count.saturating_sub(1) as f32);
            let usable_w = (ui.available_width() - total_spacing).max(120.0);

            let weights: Vec<f32> = options
                .iter()
                .map(|(_, label)| (label.chars().count() as f32) + 5.0)
                .collect();
            let weight_sum: f32 = weights.iter().sum::<f32>().max(1.0);

            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = spacing;
                for (&(value, label), &weight) in options.iter().zip(weights.iter()) {
                    let is_active = value == current;
                    let (fill, text_color) = if is_active {
                        (palette.accent, palette.on_accent)
                    } else {
                        (Color32::TRANSPARENT, palette.text_secondary)
                    };

                    let btn_w = (usable_w * (weight / weight_sum)).max(44.0);
                    let btn = egui::Button::new(
                        RichText::new(label)
                            .size(11.0)
                            .color(with_alpha(text_color, alpha)),
                    )
                    .fill(with_alpha(fill, alpha))
                    .stroke(Stroke::NONE)
                    .rounding(Rounding::same(7.0))
                    .min_size(Vec2::new(btn_w, 26.0));

                    if ui.add(btn).clicked() && !is_active {
                        selected = Some(value);
                    }
                }
            });
        });

    selected
}

fn find_selected_video_device<'a>(
    state: &'a SettingsDrawerState<'a>,
) -> Option<&'a VideoDeviceInfo> {
    if let Some(id) = state.active_device_id {
        if let Some(dev) = state
            .video_devices
            .iter()
            .find(|d| preferred_dshow_device_name(d) == id)
        {
            return Some(dev);
        }
    }
    if let Some(name) = state.active_device_friendly_name {
        if let Some(dev) = state
            .video_devices
            .iter()
            .find(|d| d.friendly_name == name)
        {
            return Some(dev);
        }
    }
    state.video_devices.first()
}

fn format_pixel_format_label(fmt: &PixelFormat) -> String {
    match fmt {
        PixelFormat::Nv12 => "NV12 (sem compressão • recomendado)".to_string(),
        PixelFormat::Yuy2 => "YUY2 (sem compressão • alta banda USB)".to_string(),
        PixelFormat::Mjpeg => "MJPEG (comprimido • mais estável)".to_string(),
        PixelFormat::I420 => "I420 (sem compressão)".to_string(),
        PixelFormat::Rgb24 => "RGB24 (sem compressão)".to_string(),
        PixelFormat::Rgb32 => "RGB32 (sem compressão)".to_string(),
        PixelFormat::Other(name) if name.is_empty() => "Automático".to_string(),
        PixelFormat::Other(name) => name.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_caps() -> Vec<VideoCapability> {
        vec![
            VideoCapability {
                width: 1920,
                height: 1080,
                min_fps: 60.0,
                max_fps: 60.0,
                default_fps: 60.0,
                pixel_format: PixelFormat::Mjpeg,
            },
            VideoCapability {
                width: 1920,
                height: 1080,
                min_fps: 30.0,
                max_fps: 30.0,
                default_fps: 30.0,
                pixel_format: PixelFormat::Yuy2,
            },
            VideoCapability {
                width: 1280,
                height: 720,
                min_fps: 60.0,
                max_fps: 60.0,
                default_fps: 60.0,
                pixel_format: PixelFormat::Nv12,
            },
            VideoCapability {
                width: 1280,
                height: 720,
                min_fps: 60.0,
                max_fps: 60.0,
                default_fps: 60.0,
                pixel_format: PixelFormat::Mjpeg,
            },
        ]
    }

    #[test]
    fn dependent_capability_filtering_never_exposes_impossible_combinations() {
        let caps = sample_caps();

        // Resoluções únicas em ordem decrescente de área
        let resolutions = unique_resolutions(&caps);
        assert_eq!(resolutions, vec![(1920, 1080), (1280, 720)]);

        // FPS válidos para 1080p vs 720p
        assert_eq!(available_fps_for_resolution(&caps, 1920, 1080), vec![60, 30]);
        assert_eq!(available_fps_for_resolution(&caps, 1280, 720), vec![60]);

        // Em 1080p60 só existe MJPEG (não deve oferecer YUY2 ou NV12!)
        assert_eq!(
            available_pixel_formats(&caps, 1920, 1080, 60),
            vec![PixelFormat::Mjpeg]
        );
        // Em 1080p30 só existe YUY2
        assert_eq!(
            available_pixel_formats(&caps, 1920, 1080, 30),
            vec![PixelFormat::Yuy2]
        );
        // Em 720p60 existem NV12 e MJPEG ordenados por prioridade ADR-05
        assert_eq!(
            available_pixel_formats(&caps, 1280, 720, 60),
            vec![PixelFormat::Nv12, PixelFormat::Mjpeg]
        );

        // Resolver preferência impossível (1080p60 + NV12) cai para combinação válida (1080p60 + MJPEG)
        let resolved = resolve_valid_format_for_selection(
            &caps,
            (1920, 1080),
            60,
            Some(&PixelFormat::Nv12),
        );
        assert_eq!(resolved, Some(((1920, 1080), 60, PixelFormat::Mjpeg)));
    }
}
