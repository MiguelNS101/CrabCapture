use crate::config::schema::ThemeMode;
use eframe::egui::{
    self, Color32, FontFamily, FontId, Frame, Margin, RichText, Rounding, Sense, Stroke, Style,
    TextStyle, Theme, Vec2, Visuals,
};

/// Raio de borda padrão para painéis flutuantes (HUD, drawer lateral) e cards de seção.
pub const RADIUS_PANEL: f32 = 12.0;
pub const RADIUS_CARD: f32 = 12.0;
/// Raio de borda padrão para botões, dropdowns, inputs e seletores segmentados.
pub const RADIUS_CONTROL: f32 = 8.0;
/// Raio de borda em formato de pílula completa para badges (`● REC`, `↺ REPLAY`, `NV12`).
pub const RADIUS_PILL: f32 = 999.0;
/// Raio de borda compacto para keycaps de atalhos de teclado (`Tab`, `F10`, `Ctrl+R`).
pub const RADIUS_KEYCAP: f32 = 5.0;

/// Tokens visuais da identidade **CrabCapture** com suporte dedicado a Dark Mode e Light Mode do Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiPalette {
    pub is_dark: bool,
    pub panel_bg: Color32,
    pub hud_bg: Color32,
    pub card_bg: Color32,
    pub surface_subtle: Color32,
    pub surface_hover: Color32,
    pub border: Color32,
    pub border_strong: Color32,
    pub text_primary: Color32,
    pub text_secondary: Color32,
    pub accent: Color32,
    pub accent_hover: Color32,
    pub accent_soft: Color32,
    pub accent_crab: Color32,
    pub accent_crab_soft: Color32,
    pub on_accent: Color32,
    pub success: Color32,
    pub warning: Color32,
    pub danger: Color32,
    pub danger_soft: Color32,
    pub shadow: Color32,
}

impl UiPalette {
    /// Paleta oficial **CrabCapture Dark** (superfícies obsidian `#181825`, accent roxo `#9366F9` e crab `#F43F5E`).
    pub fn dark() -> Self {
        let crab = Color32::from_rgb(0xF4, 0x3F, 0x5E);
        let crab_soft = Color32::from_rgba_unmultiplied(0xF4, 0x3F, 0x5E, 44);
        Self {
            is_dark: true,
            // #181825 com 94% de opacidade (round(0.94 * 255) = 240)
            panel_bg: Color32::from_rgba_unmultiplied(0x18, 0x18, 0x25, 240),
            hud_bg: Color32::from_rgba_unmultiplied(0x18, 0x18, 0x25, 240),
            // #232334
            card_bg: Color32::from_rgb(0x23, 0x23, 0x34),
            surface_subtle: Color32::from_rgb(0x2C, 0x2C, 0x42),
            surface_hover: Color32::from_rgb(0x36, 0x36, 0x4F),
            // #36364F
            border: Color32::from_rgb(0x36, 0x36, 0x4F),
            border_strong: Color32::from_rgb(0x4A, 0x4A, 0x6A),
            // #ECEEF5 e #9CA3B8
            text_primary: Color32::from_rgb(0xEC, 0xEE, 0xF5),
            text_secondary: Color32::from_rgb(0x9C, 0xA3, 0xB8),
            // #9366F9 e hover #A78BFA
            accent: Color32::from_rgb(0x93, 0x66, 0xF9),
            accent_hover: Color32::from_rgb(0xA7, 0x8B, 0xFA),
            accent_soft: Color32::from_rgba_unmultiplied(0x93, 0x66, 0xF9, 44),
            // #F43F5E (Accent Crab / REC)
            accent_crab: crab,
            accent_crab_soft: crab_soft,
            on_accent: Color32::from_rgb(0xFF, 0xFF, 0xFF),
            // #34D399 e #FBBF24
            success: Color32::from_rgb(0x34, 0xD3, 0x99),
            warning: Color32::from_rgb(0xFB, 0xBF, 0x24),
            danger: crab,
            danger_soft: crab_soft,
            shadow: Color32::from_rgba_unmultiplied(0x08, 0x08, 0x10, 165),
        }
    }

    /// Paleta oficial **CrabCapture Light** (superfícies `#F4F4F8`, card `#FFFFFF`, accent `#7C3AED` e crab `#E11D48`).
    pub fn light() -> Self {
        let crab = Color32::from_rgb(0xE1, 0x1D, 0x48);
        let crab_soft = Color32::from_rgba_unmultiplied(0xE1, 0x1D, 0x48, 28);
        Self {
            is_dark: false,
            // #F4F4F8 com 95% de opacidade (round(0.95 * 255) = 242)
            panel_bg: Color32::from_rgba_unmultiplied(0xF4, 0xF4, 0xF8, 242),
            hud_bg: Color32::from_rgba_unmultiplied(0xF4, 0xF4, 0xF8, 242),
            // #FFFFFF
            card_bg: Color32::from_rgb(0xFF, 0xFF, 0xFF),
            surface_subtle: Color32::from_rgb(0xEB, 0xEB, 0xF2),
            surface_hover: Color32::from_rgb(0xE0, 0xE0, 0xEB),
            // #DCDCE6
            border: Color32::from_rgb(0xDC, 0xDC, 0xE6),
            border_strong: Color32::from_rgb(0xC5, 0xC5, 0xD6),
            // #181825 e #64687A
            text_primary: Color32::from_rgb(0x18, 0x18, 0x25),
            text_secondary: Color32::from_rgb(0x64, 0x68, 0x7A),
            // #7C3AED e hover #6D28D9
            accent: Color32::from_rgb(0x7C, 0x3A, 0xED),
            accent_hover: Color32::from_rgb(0x6D, 0x28, 0xD9),
            accent_soft: Color32::from_rgba_unmultiplied(0x7C, 0x3A, 0xED, 30),
            // #E11D48 (Accent Crab / REC)
            accent_crab: crab,
            accent_crab_soft: crab_soft,
            on_accent: Color32::from_rgb(0xFF, 0xFF, 0xFF),
            // #059669 e #D97706
            success: Color32::from_rgb(0x05, 0x96, 0x69),
            warning: Color32::from_rgb(0xD9, 0x77, 0x06),
            danger: crab,
            danger_soft: crab_soft,
            shadow: Color32::from_rgba_unmultiplied(0x18, 0x18, 0x25, 42),
        }
    }

    /// Paleta suave baseada em **Catppuccin Macchiato** (`#24273A` base, `#1E2030` painel, `#C6A0F6` mauve).
    pub fn catppuccin_macchiato() -> Self {
        let crab = Color32::from_rgb(0xED, 0x87, 0x96);
        let crab_soft = Color32::from_rgba_unmultiplied(0xED, 0x87, 0x96, 44);
        Self {
            is_dark: true,
            panel_bg: Color32::from_rgba_unmultiplied(0x1E, 0x20, 0x30, 240),
            hud_bg: Color32::from_rgba_unmultiplied(0x1E, 0x20, 0x30, 240),
            card_bg: Color32::from_rgb(0x24, 0x27, 0x3A),
            surface_subtle: Color32::from_rgb(0x36, 0x3A, 0x4F),
            surface_hover: Color32::from_rgb(0x49, 0x4D, 0x64),
            border: Color32::from_rgb(0x36, 0x3A, 0x4F),
            border_strong: Color32::from_rgb(0x5B, 0x60, 0x78),
            text_primary: Color32::from_rgb(0xCA, 0xD3, 0xF5),
            text_secondary: Color32::from_rgb(0xA5, 0xAD, 0xCB),
            accent: Color32::from_rgb(0xC6, 0xA0, 0xF6),
            accent_hover: Color32::from_rgb(0xD5, 0xB8, 0xFA),
            accent_soft: Color32::from_rgba_unmultiplied(0xC6, 0xA0, 0xF6, 42),
            accent_crab: crab,
            accent_crab_soft: crab_soft,
            on_accent: Color32::from_rgb(0x18, 0x19, 0x26),
            success: Color32::from_rgb(0xA6, 0xDA, 0x95),
            warning: Color32::from_rgb(0xEE, 0xD4, 0x9F),
            danger: crab,
            danger_soft: crab_soft,
            shadow: Color32::from_rgba_unmultiplied(0x10, 0x11, 0x1A, 165),
        }
    }

    /// Paleta **OLED Dark** com fundo preto profundo (`#0A0A0F` / `#12121A`) e alto contraste.
    pub fn oled_dark() -> Self {
        let crab = Color32::from_rgb(0xFB, 0x49, 0x69);
        let crab_soft = Color32::from_rgba_unmultiplied(0xFB, 0x49, 0x69, 44);
        Self {
            is_dark: true,
            panel_bg: Color32::from_rgba_unmultiplied(0x0A, 0x0A, 0x0F, 245),
            hud_bg: Color32::from_rgba_unmultiplied(0x0A, 0x0A, 0x0F, 242),
            card_bg: Color32::from_rgb(0x12, 0x12, 0x1A),
            surface_subtle: Color32::from_rgb(0x1B, 0x1B, 0x27),
            surface_hover: Color32::from_rgb(0x26, 0x26, 0x36),
            border: Color32::from_rgb(0x26, 0x26, 0x36),
            border_strong: Color32::from_rgb(0x3B, 0x3B, 0x54),
            text_primary: Color32::from_rgb(0xF5, 0xF6, 0xFA),
            text_secondary: Color32::from_rgb(0x9E, 0xA4, 0xBA),
            accent: Color32::from_rgb(0xA7, 0x8B, 0xFA),
            accent_hover: Color32::from_rgb(0xC4, 0xB5, 0xFD),
            accent_soft: Color32::from_rgba_unmultiplied(0xA7, 0x8B, 0xFA, 42),
            accent_crab: crab,
            accent_crab_soft: crab_soft,
            on_accent: Color32::from_rgb(0x0A, 0x0A, 0x0F),
            success: Color32::from_rgb(0x34, 0xD3, 0x99),
            warning: Color32::from_rgb(0xFB, 0xBF, 0x24),
            danger: crab,
            danger_soft: crab_soft,
            shadow: Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 210),
        }
    }

    /// Paleta **Retro Terminal** (`#0D1117` painel, `#161B22` card, destaques `#22C55E` e `#A855F7`).
    pub fn retro_terminal() -> Self {
        let purple = Color32::from_rgb(0xA8, 0x55, 0xF7);
        let purple_soft = Color32::from_rgba_unmultiplied(0xA8, 0x55, 0xF7, 44);
        let danger = Color32::from_rgb(0xF4, 0x3F, 0x5E);
        Self {
            is_dark: true,
            panel_bg: Color32::from_rgba_unmultiplied(0x0D, 0x11, 0x17, 242),
            hud_bg: Color32::from_rgba_unmultiplied(0x0D, 0x11, 0x17, 240),
            card_bg: Color32::from_rgb(0x16, 0x1B, 0x22),
            surface_subtle: Color32::from_rgb(0x21, 0x26, 0x2D),
            surface_hover: Color32::from_rgb(0x30, 0x36, 0x3D),
            border: Color32::from_rgb(0x30, 0x36, 0x3D),
            border_strong: Color32::from_rgb(0x48, 0x4F, 0x58),
            text_primary: Color32::from_rgb(0xE6, 0xED, 0xF3),
            text_secondary: Color32::from_rgb(0x8B, 0x94, 0x9E),
            accent: Color32::from_rgb(0x22, 0xC5, 0x5E),
            accent_hover: Color32::from_rgb(0x4A, 0xDE, 0x80),
            accent_soft: Color32::from_rgba_unmultiplied(0x22, 0xC5, 0x5E, 40),
            accent_crab: purple,
            accent_crab_soft: purple_soft,
            on_accent: Color32::from_rgb(0x0D, 0x11, 0x17),
            success: Color32::from_rgb(0x22, 0xC5, 0x5E),
            warning: Color32::from_rgb(0xFB, 0xBF, 0x24),
            danger,
            danger_soft: Color32::from_rgba_unmultiplied(0xF4, 0x3F, 0x5E, 44),
            shadow: Color32::from_rgba_unmultiplied(0x01, 0x04, 0x09, 190),
        }
    }

    /// Resolve a `UiPalette` correspondente ao `ThemeMode` escolhido e ao estado claro/escuro do Windows.
    pub fn resolve(mode: ThemeMode, system_dark: bool) -> Self {
        match mode {
            ThemeMode::System => {
                if system_dark {
                    Self::dark()
                } else {
                    Self::light()
                }
            }
            ThemeMode::CrabDark => Self::dark(),
            ThemeMode::CrabLight => Self::light(),
            ThemeMode::CatppuccinMacchiato => Self::catppuccin_macchiato(),
            ThemeMode::OledDark => Self::oled_dark(),
            ThemeMode::RetroTerminal => Self::retro_terminal(),
        }
    }
}

impl ThemeMode {
    /// Retorna `[panel_bg, card_bg, accent]` opacos para desenhar as 3 bolinhas de preview na UI.
    pub fn preview_swatches(&self) -> [Color32; 3] {
        let opaque = |c: Color32| {
            let [r, g, b, _] = c.to_srgba_unmultiplied();
            Color32::from_rgb(r, g, b)
        };
        match self {
            // Para "Sistema", exibe metade escura (#181825), metade clara (#F4F4F8) e accent CrabCapture (#9366F9)
            Self::System => {
                let d = UiPalette::dark();
                let l = UiPalette::light();
                [opaque(d.panel_bg), opaque(l.panel_bg), opaque(d.accent)]
            }
            other => {
                let p = UiPalette::resolve(*other, true);
                [opaque(p.panel_bg), opaque(p.card_bg), opaque(p.accent)]
            }
        }
    }
}

/// Multiplica o canal alfa de uma cor por `factor` (`0.0..=1.0`) para animações de fade suaves.
#[inline]
pub fn with_alpha(color: Color32, factor: f32) -> Color32 {
    let f = factor.clamp(0.0, 1.0);
    let [r, g, b, a] = color.to_srgba_unmultiplied();
    let scaled_a = ((f32::from(a)) * f).round().clamp(0.0, 255.0) as u8;
    Color32::from_rgba_unmultiplied(r, g, b, scaled_a)
}

/// Desenha um atalho de teclado (`Tab`, `F10`, `Ctrl+R`, `F11`) como uma tecla estilizada (keycap)
/// com fonte monospace, borda de 1 px e fundo sutil.
pub fn draw_keycap(ui: &mut egui::Ui, label: &str, palette: &UiPalette) {
    draw_keycap_alpha(ui, label, palette, 1.0);
}

/// Variante de [`draw_keycap`] com suporte a fator de transparência (`alpha`) para overlays animados.
pub fn draw_keycap_alpha(ui: &mut egui::Ui, label: &str, palette: &UiPalette, alpha: f32) {
    draw_keycap_styled(
        ui,
        label,
        palette.surface_subtle,
        palette.border_strong,
        palette.text_primary,
        alpha,
    );
}

/// Desenha uma tecla keycap com paleta customizada (ex.: sobre fundo accent ou crab).
pub fn draw_keycap_styled(
    ui: &mut egui::Ui,
    label: &str,
    bg: Color32,
    border: Color32,
    fg: Color32,
    alpha: f32,
) {
    Frame::none()
        .fill(with_alpha(bg, alpha))
        .stroke(Stroke::new(1.0_f32, with_alpha(border, alpha)))
        .rounding(Rounding::same(RADIUS_KEYCAP))
        .inner_margin(Margin::symmetric(5.0, 1.5))
        .show(ui, |ui| {
            ui.label(
                RichText::new(label)
                    .family(FontFamily::Monospace)
                    .size(10.5)
                    .strong()
                    .color(with_alpha(fg, alpha * 0.94)),
            );
        });
}

/// Estilo semântico para botões táteis com keycap embutido.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeycapButtonTone {
    Subtle,
    AccentSoft,
    AccentSolid,
    CrabSoft,
}

/// Renderiza um botão padronizado (`RADIUS_CONTROL = 8.0`) com rótulo e keycap opcional embutido.
#[allow(clippy::too_many_arguments)]
pub fn keycap_button(
    ui: &mut egui::Ui,
    id_salt: &str,
    label: &str,
    keycap: Option<&str>,
    tone: KeycapButtonTone,
    enabled: bool,
    min_size: Vec2,
    palette: &UiPalette,
    alpha: f32,
) -> egui::Response {
    let (base_bg, hover_bg, base_border, base_fg, key_bg, key_border, key_fg) = match tone {
        KeycapButtonTone::Subtle => (
            palette.surface_subtle,
            palette.surface_hover,
            palette.border,
            palette.text_primary,
            palette.card_bg,
            palette.border_strong,
            palette.text_secondary,
        ),
        KeycapButtonTone::AccentSoft => (
            palette.accent_soft,
            with_alpha(palette.accent, 0.28),
            palette.accent,
            palette.accent,
            palette.panel_bg,
            palette.accent,
            palette.accent,
        ),
        KeycapButtonTone::AccentSolid => (
            palette.accent,
            palette.accent_hover,
            palette.accent,
            palette.on_accent,
            Color32::from_rgba_unmultiplied(255, 255, 255, 34),
            Color32::from_rgba_unmultiplied(255, 255, 255, 85),
            palette.on_accent,
        ),
        KeycapButtonTone::CrabSoft => (
            palette.accent_crab_soft,
            with_alpha(palette.accent_crab, 0.28),
            palette.accent_crab,
            palette.accent_crab,
            palette.panel_bg,
            palette.accent_crab,
            palette.accent_crab,
        ),
    };

    let text_color = if enabled {
        with_alpha(base_fg, alpha)
    } else {
        with_alpha(palette.text_secondary, alpha * 0.55)
    };
    let effective_alpha = if enabled { alpha } else { alpha * 0.55 };

    let frame = Frame::none()
        .fill(with_alpha(base_bg, alpha))
        .stroke(Stroke::new(1.0_f32, with_alpha(base_border, alpha)))
        .rounding(Rounding::same(RADIUS_CONTROL))
        .inner_margin(Margin::symmetric(9.0, 4.5));

    let mut prepared = frame.begin(ui);
    {
        let content = &mut prepared.content_ui;
        let inner_min_w = (min_size.x - 18.0).max(0.0);
        let inner_min_h = (min_size.y - 9.0).max(16.0);
        if inner_min_w > 0.0 {
            content.set_min_width(inner_min_w);
        }
        content.set_min_height(inner_min_h);

        let draw_inner = |ui: &mut egui::Ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let strong = matches!(
                tone,
                KeycapButtonTone::AccentSolid
                    | KeycapButtonTone::AccentSoft
                    | KeycapButtonTone::CrabSoft
            );
            let mut rt = RichText::new(label).size(12.0).color(text_color);
            if strong {
                rt = rt.strong();
            }
            ui.label(rt);
            if let Some(key) = keycap {
                draw_keycap_styled(ui, key, key_bg, key_border, key_fg, effective_alpha);
            }
        };

        if inner_min_w > 0.0 {
            content.centered_and_justified(|ui| {
                ui.horizontal(draw_inner);
            });
        } else {
            content.horizontal(draw_inner);
        }
    }

    let space_resp = prepared.allocate_space(ui);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let resp = ui.interact(space_resp.rect, ui.make_persistent_id(id_salt), sense);

    if enabled && (resp.hovered() || resp.has_focus()) {
        prepared.frame.fill = with_alpha(hover_bg, alpha);
        if matches!(tone, KeycapButtonTone::Subtle) {
            prepared.frame.stroke = Stroke::new(1.0_f32, with_alpha(palette.border_strong, alpha));
        }
    }
    if enabled && resp.is_pointer_button_down_on() {
        prepared.frame.fill = with_alpha(hover_bg, (alpha * 0.92).min(1.0));
    }

    prepared.paint(ui);
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

/// Constrói um `egui::Style` completo a partir de uma `UiPalette`.
pub fn build_style(palette: &UiPalette) -> Style {
    let mut style = Style::default();

    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.spacing.button_padding = egui::vec2(10.0, 6.0);
    style.spacing.slider_width = 175.0;
    style.spacing.combo_width = 215.0;
    style.spacing.interact_size = egui::vec2(40.0, 26.0);
    style.spacing.scroll = egui::style::ScrollStyle {
        bar_width: 6.0,
        ..egui::style::ScrollStyle::floating()
    };

    style.text_styles.insert(
        TextStyle::Heading,
        FontId::proportional(17.5),
    );
    style.text_styles.insert(
        TextStyle::Body,
        FontId::proportional(13.0),
    );
    style.text_styles.insert(
        TextStyle::Button,
        FontId::proportional(12.5),
    );
    style.text_styles.insert(
        TextStyle::Monospace,
        FontId::monospace(12.0),
    );
    style.text_styles.insert(
        TextStyle::Small,
        FontId::proportional(11.5),
    );

    let mut visuals = if palette.is_dark {
        Visuals::dark()
    } else {
        Visuals::light()
    };

    let control_rounding = Rounding::same(RADIUS_CONTROL);
    visuals.window_rounding = Rounding::same(RADIUS_PANEL);
    visuals.menu_rounding = Rounding::same(RADIUS_CONTROL);
    visuals.window_fill = palette.panel_bg;
    visuals.panel_fill = palette.panel_bg;
    visuals.extreme_bg_color = palette.surface_subtle;
    visuals.faint_bg_color = palette.card_bg;
    visuals.override_text_color = Some(palette.text_primary);
    visuals.window_stroke = Stroke::new(1.0_f32, palette.border);
    visuals.selection.bg_fill = palette.accent;
    visuals.selection.stroke = Stroke::new(1.0_f32, palette.on_accent);
    visuals.hyperlink_color = palette.accent;
    visuals.slider_trailing_fill = true;

    visuals.widgets.noninteractive.bg_fill = palette.card_bg;
    visuals.widgets.noninteractive.weak_bg_fill = palette.surface_subtle;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, palette.border);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, palette.text_primary);
    visuals.widgets.noninteractive.rounding = control_rounding;

    visuals.widgets.inactive.bg_fill = palette.surface_subtle;
    visuals.widgets.inactive.weak_bg_fill = palette.surface_subtle;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, palette.border);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, palette.text_primary);
    visuals.widgets.inactive.rounding = control_rounding;

    visuals.widgets.hovered.bg_fill = palette.surface_hover;
    visuals.widgets.hovered.weak_bg_fill = palette.surface_hover;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, palette.border_strong);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, palette.text_primary);
    visuals.widgets.hovered.rounding = control_rounding;

    visuals.widgets.active.bg_fill = palette.accent;
    visuals.widgets.active.weak_bg_fill = palette.accent_hover;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, palette.accent);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, palette.on_accent);
    visuals.widgets.active.rounding = control_rounding;

    visuals.widgets.open.bg_fill = palette.surface_hover;
    visuals.widgets.open.weak_bg_fill = palette.surface_hover;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0_f32, palette.accent);
    visuals.widgets.open.fg_stroke = Stroke::new(1.0_f32, palette.text_primary);
    visuals.widgets.open.rounding = control_rounding;

    style.visuals = visuals;
    style
}

/// Detecta se o Windows/SO está atualmente em modo escuro (com fallback seguro para `true`).
pub fn system_is_dark(ctx: &egui::Context) -> bool {
    ctx.system_theme()
        .map(|theme| theme == Theme::Dark)
        .unwrap_or(true)
}

/// Aplica instantaneamente uma `UiPalette` no `egui::Context`, selecionando `Visuals::dark()` ou
/// `Visuals::light()` como base conforme `palette.is_dark` antes de sobrescrever as cores.
pub fn apply_theme(ctx: &egui::Context, palette: &UiPalette) {
    let target_theme = if palette.is_dark {
        Theme::Dark
    } else {
        Theme::Light
    };
    let style = build_style(palette);
    ctx.set_style_of(target_theme, style);
    ctx.set_theme(target_theme);
}

/// Instala os estilos iniciais e aplica o tema escolhido já no primeiro frame.
pub fn install_initial_theme(ctx: &egui::Context, mode: ThemeMode) -> UiPalette {
    ctx.set_style_of(Theme::Dark, build_style(&UiPalette::dark()));
    ctx.set_style_of(Theme::Light, build_style(&UiPalette::light()));
    let palette = UiPalette::resolve(mode, system_is_dark(ctx));
    apply_theme(ctx, &palette);
    palette
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relative_luminance(color: Color32) -> f32 {
        let [r, g, b, _] = color.to_srgba_unmultiplied();
        let linear = |c: u8| {
            let v = f32::from(c) / 255.0;
            if v <= 0.03928 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
    }

    fn contrast_ratio(a: Color32, b: Color32) -> f32 {
        let l1 = relative_luminance(a);
        let l2 = relative_luminance(b);
        let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn dark_and_light_palettes_match_exact_crabcapture_brand_hex_tokens() {
        let dark = UiPalette::dark();
        assert_eq!(dark.panel_bg, Color32::from_rgba_unmultiplied(0x18, 0x18, 0x25, 240));
        assert_eq!(dark.card_bg, Color32::from_rgb(0x23, 0x23, 0x34));
        assert_eq!(dark.border, Color32::from_rgb(0x36, 0x36, 0x4F));
        assert_eq!(dark.accent, Color32::from_rgb(0x93, 0x66, 0xF9));
        assert_eq!(dark.accent_hover, Color32::from_rgb(0xA7, 0x8B, 0xFA));
        assert_eq!(dark.accent_crab, Color32::from_rgb(0xF4, 0x3F, 0x5E));
        assert_eq!(dark.success, Color32::from_rgb(0x34, 0xD3, 0x99));
        assert_eq!(dark.warning, Color32::from_rgb(0xFB, 0xBF, 0x24));
        assert_eq!(dark.text_primary, Color32::from_rgb(0xEC, 0xEE, 0xF5));
        assert_eq!(dark.text_secondary, Color32::from_rgb(0x9C, 0xA3, 0xB8));

        let light = UiPalette::light();
        assert_eq!(light.panel_bg, Color32::from_rgba_unmultiplied(0xF4, 0xF4, 0xF8, 242));
        assert_eq!(light.card_bg, Color32::from_rgb(0xFF, 0xFF, 0xFF));
        assert_eq!(light.border, Color32::from_rgb(0xDC, 0xDC, 0xE6));
        assert_eq!(light.accent, Color32::from_rgb(0x7C, 0x3A, 0xED));
        assert_eq!(light.accent_hover, Color32::from_rgb(0x6D, 0x28, 0xD9));
        assert_eq!(light.accent_crab, Color32::from_rgb(0xE1, 0x1D, 0x48));
        assert_eq!(light.success, Color32::from_rgb(0x05, 0x96, 0x69));
        assert_eq!(light.warning, Color32::from_rgb(0xD9, 0x77, 0x06));
        assert_eq!(light.text_primary, Color32::from_rgb(0x18, 0x18, 0x25));
        assert_eq!(light.text_secondary, Color32::from_rgb(0x64, 0x68, 0x7A));

        assert_eq!(RADIUS_PANEL, 12.0);
        assert_eq!(RADIUS_CARD, 12.0);
        assert_eq!(RADIUS_CONTROL, 8.0);
        assert_eq!(RADIUS_PILL, 999.0);
    }

    #[test]
    fn dark_and_light_palettes_have_distinct_surfaces_and_strong_wcag_contrast() {
        let dark = UiPalette::dark();
        let light = UiPalette::light();

        assert!(dark.is_dark);
        assert!(!light.is_dark);
        assert_ne!(dark.panel_bg, light.panel_bg);
        assert_ne!(dark.card_bg, light.card_bg);
        assert_ne!(dark.text_primary, light.text_primary);

        // Texto primário sobre card deve exceder WCAG AAA (>= 7.0 para alta legibilidade)
        assert!(contrast_ratio(dark.text_primary, dark.card_bg) >= 7.0);
        assert!(contrast_ratio(light.text_primary, light.card_bg) >= 7.0);

        // Texto secundário sobre card deve atender WCAG AA (>= 4.5)
        assert!(contrast_ratio(dark.text_secondary, dark.card_bg) >= 4.5);
        assert!(contrast_ratio(light.text_secondary, light.card_bg) >= 4.5);

        // Texto sobre cor de destaque (botões ativos) deve ter bom contraste
        assert!(contrast_ratio(dark.on_accent, dark.accent) >= 3.5);
        assert!(contrast_ratio(light.on_accent, light.accent) >= 4.5);
    }

    #[test]
    fn with_alpha_scales_transparency_cleanly() {
        let c = Color32::from_rgba_unmultiplied(100, 120, 140, 200);
        assert_eq!(with_alpha(c, 0.0).a(), 0);
        assert_eq!(with_alpha(c, 0.5).a(), 100);
        assert_eq!(with_alpha(c, 1.0).a(), 200);
    }

    #[test]
    fn resolve_respects_system_dark_flag_and_all_presets_have_valid_swatches_and_contrast() {
        // System segue dinamicamente o modo escuro/claro do Windows
        let sys_dark = UiPalette::resolve(ThemeMode::System, true);
        let sys_light = UiPalette::resolve(ThemeMode::System, false);
        assert!(sys_dark.is_dark);
        assert!(!sys_light.is_dark);
        assert_eq!(sys_dark, UiPalette::dark());
        assert_eq!(sys_light, UiPalette::light());

        // Presets fixos ignoram `system_dark`
        assert!(UiPalette::resolve(ThemeMode::CrabDark, false).is_dark);
        assert!(!UiPalette::resolve(ThemeMode::CrabLight, true).is_dark);
        assert!(UiPalette::resolve(ThemeMode::CatppuccinMacchiato, false).is_dark);
        assert!(UiPalette::resolve(ThemeMode::OledDark, false).is_dark);
        assert!(UiPalette::resolve(ThemeMode::RetroTerminal, false).is_dark);

        // Tokens específicos do Catppuccin Macchiato, OLED Dark e Retro Terminal
        let cat = UiPalette::resolve(ThemeMode::CatppuccinMacchiato, true);
        assert_eq!(cat.card_bg, Color32::from_rgb(0x24, 0x27, 0x3A));
        assert_eq!(cat.accent, Color32::from_rgb(0xC6, 0xA0, 0xF6));
        assert_eq!(cat.accent_crab, Color32::from_rgb(0xED, 0x87, 0x96));
        assert_eq!(cat.success, Color32::from_rgb(0xA6, 0xDA, 0x95));
        assert_eq!(cat.warning, Color32::from_rgb(0xEE, 0xD4, 0x9F));
        assert_eq!(cat.text_primary, Color32::from_rgb(0xCA, 0xD3, 0xF5));

        let oled = UiPalette::resolve(ThemeMode::OledDark, true);
        assert_eq!(oled.panel_bg, Color32::from_rgba_unmultiplied(0x0A, 0x0A, 0x0F, 245));
        assert_eq!(oled.card_bg, Color32::from_rgb(0x12, 0x12, 0x1A));

        let retro = UiPalette::resolve(ThemeMode::RetroTerminal, true);
        assert_eq!(retro.panel_bg, Color32::from_rgba_unmultiplied(0x0D, 0x11, 0x17, 242));
        assert_eq!(retro.card_bg, Color32::from_rgb(0x16, 0x1B, 0x22));
        assert_eq!(retro.accent, Color32::from_rgb(0x22, 0xC5, 0x5E));
        assert_eq!(retro.accent_crab, Color32::from_rgb(0xA8, 0x55, 0xF7));

        // Todos os presets possuem swatches opacos válidos e forte contraste WCAG
        for &mode in ThemeMode::all() {
            let swatches = mode.preview_swatches();
            assert_eq!(swatches.len(), 3);
            for swatch in swatches {
                assert_eq!(swatch.a(), 255, "swatch de preview de {mode:?} deve ser opaco");
            }
            assert_ne!(
                swatches[0], swatches[2],
                "cor de painel e accent de {mode:?} devem ser distintas"
            );

            let pal = UiPalette::resolve(mode, true);
            assert!(
                contrast_ratio(pal.text_primary, pal.card_bg) >= 7.0,
                "contraste de texto primário insuficiente em {mode:?}"
            );
            assert!(
                contrast_ratio(pal.text_secondary, pal.card_bg) >= 4.5,
                "contraste de texto secundário insuficiente em {mode:?}"
            );
            assert!(
                contrast_ratio(pal.on_accent, pal.accent) >= 3.5,
                "contraste de texto sobre accent insuficiente em {mode:?}"
            );
        }
    }
}
