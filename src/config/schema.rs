use crate::audio::passthrough::{
    clamp_buffer_ms, clamp_delay_offset_ms, clamp_volume, DEFAULT_BUFFER_MS, DEFAULT_VOLUME,
};
use crate::capture::device_enum::PixelFormat;
use crate::capture::mpv_engine::{AspectRatio, ColorRange, VideoColorSettings};
use serde::{Deserialize, Serialize};

pub const CURRENT_SCHEMA_VERSION: u32 = 1;
pub const MIN_OVERSCAN_PERCENT: f32 = 0.0;
pub const MAX_OVERSCAN_PERCENT: f32 = 15.0;
pub const MIN_REPLAY_DURATION_SECS: u32 = 15;
pub const MAX_REPLAY_DURATION_SECS: u32 = 600;
pub const DEFAULT_REPLAY_DURATION_SECS: u32 = 120;
pub const MIN_REPLAY_BITRATE_MBPS: u32 = 4;
pub const MAX_REPLAY_BITRATE_MBPS: u32 = 30;
pub const DEFAULT_REPLAY_BITRATE_MBPS: u32 = 14;
pub const DEFAULT_REPLAY_FPS: u32 = 60;

/// Normaliza o FPS do Replay Buffer exclusivamente para `30` ou `60` (mais próximo).
pub fn normalize_replay_fps(fps: u32) -> u32 {
    if fps < 45 {
        30
    } else {
        60
    }
}

/// Clampa a porcentagem de Crop/Overscan na faixa segura `0.0..=15.0%`.
pub fn clamp_overscan_percent(pct: f32) -> f32 {
    if !pct.is_finite() {
        return MIN_OVERSCAN_PERCENT;
    }
    pct.clamp(MIN_OVERSCAN_PERCENT, MAX_OVERSCAN_PERCENT)
}

/// Presets de shader e upscaling executados exclusivamente na GPU via `libmpv`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ShaderPreset {
    #[default]
    Off,
    CasSharpen,
    FsrUpscale,
    CrtScanlines,
    IntegerScaling,
    /// Nome de arquivo `.glsl` extra colocado pelo usuário na pasta `shaders/`.
    Custom(String),
}

impl ShaderPreset {
    /// Nome do arquivo `.glsl` embutido na pasta `shaders/`, quando aplicável.
    pub fn built_in_filename(&self) -> Option<&'static str> {
        match self {
            Self::CasSharpen => Some("cas_sharpen.glsl"),
            Self::FsrUpscale => Some("fsr_upscale.glsl"),
            Self::Off | Self::CrtScanlines | Self::IntegerScaling | Self::Custom(_) => None,
        }
    }

    /// Nome do arquivo `.glsl` associado ao preset (embutido ou customizado).
    pub fn shader_filename(&self) -> Option<&str> {
        if let Some(builtin) = self.built_in_filename() {
            return Some(builtin);
        }
        match self {
            Self::Custom(name) => {
                let trimmed = name.trim();
                (!trimmed.is_empty()).then_some(trimmed)
            }
            _ => None,
        }
    }

    pub fn is_active(&self) -> bool {
        !matches!(self, Self::Off)
    }

    pub fn is_integer_scaling(&self) -> bool {
        matches!(self, Self::IntegerScaling)
    }

    /// Rótulo completo exibido no seletor do painel lateral.
    pub fn label(&self) -> String {
        match self {
            Self::Off => "Desligado".to_string(),
            Self::CasSharpen => "AMD CAS (Nitidez)".to_string(),
            Self::FsrUpscale => "FSR 1.0 (Upscale + Nitidez)".to_string(),
            Self::CrtScanlines | Self::IntegerScaling => "Desligado".to_string(),
            Self::Custom(name) => format!("Custom: {name}"),
        }
    }

    /// Rótulo compacto exibido em badges no HUD.
    pub fn short_label(&self) -> String {
        match self {
            Self::Off | Self::CrtScanlines | Self::IntegerScaling => "Off".to_string(),
            Self::CasSharpen => "CAS".to_string(),
            Self::FsrUpscale => "FSR".to_string(),
            Self::Custom(name) => name
                .strip_suffix(".glsl")
                .or_else(|| name.strip_suffix(".GLSL"))
                .unwrap_or(name)
                .to_string(),
        }
    }

    /// Sanitiza nomes customizados impedindo traversal de diretório ou strings vazias,
    /// e migra modos legados removidos (`CrtScanlines`, `IntegerScaling`) para `Off`.
    pub fn sanitized(self) -> Self {
        match self {
            Self::CrtScanlines | Self::IntegerScaling => Self::Off,
            Self::Custom(raw) => {
                let trimmed = raw.trim();
                let safe_name = std::path::Path::new(trimmed)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                match safe_name {
                    Some(name) => Self::Custom(name.to_string()),
                    None => Self::Off,
                }
            }
            other => other,
        }
    }
}

/// Modo de desentrelaçamento em tempo real na GPU/lavfi para sinais entrelaçados (480i/1080i).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum DeinterlaceMode {
    #[default]
    Off,
    /// Dobro de taxa de quadros por campo (`yadif=mode=send_field`), ideal para 480i/1080i.
    Bob,
    /// Desentrelaçamento progressivo equilibrado (`deinterlace=yes`).
    Yadif,
}

impl DeinterlaceMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Desligado",
            Self::Bob => "Bob",
            Self::Yadif => "Yadif",
        }
    }
}

impl std::fmt::Display for DeinterlaceMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// Diretórios personalizados para screenshots PNG e gravações diretas em disco.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaConfig {
    /// Pasta de screenshots PNG (`None` → `%USERPROFILE%\Pictures\CaptureViewer` com fallback `<exe_dir>\captures`).
    pub screenshots_dir: Option<String>,
    /// Pasta de gravações `.mkv` (`None` → `%USERPROFILE%\Videos\CaptureViewer` com fallback `<exe_dir>\recordings`).
    pub recordings_dir: Option<String>,
}

impl MediaConfig {
    pub fn sanitized(self) -> Self {
        Self {
            screenshots_dir: sanitize_optional_string(self.screenshots_dir),
            recordings_dir: sanitize_optional_string(self.recordings_dir),
        }
    }
}

/// Preferências opcionais do Replay Buffer (Instant Replay — desligado por padrão).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReplayConfig {
    pub enabled: bool,
    /// Duração do buffer circular em segundos (`15..=600`, padrão `120` = 2 min).
    pub duration_secs: u32,
    /// Bitrate alvo de codificação em Mbps (`4..=30`, padrão `14`).
    pub bitrate_mbps: u32,
    /// Taxa de quadros do replay (`30` ou `60`, padrão `60`).
    pub fps: u32,
    /// Inclui áudio WASAPI normalizado (pré-mute local) nos clipes salvos.
    pub include_audio: bool,
    /// Pasta de saída dos clipes (`None` → `%USERPROFILE%\Videos\CaptureViewer\Clips`, fallback `<exe_dir>\clips`).
    pub clips_dir: Option<String>,
}

impl Default for ReplayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            duration_secs: DEFAULT_REPLAY_DURATION_SECS,
            bitrate_mbps: DEFAULT_REPLAY_BITRATE_MBPS,
            fps: DEFAULT_REPLAY_FPS,
            include_audio: true,
            clips_dir: None,
        }
    }
}

impl ReplayConfig {
    pub fn sanitized(self) -> Self {
        Self {
            enabled: self.enabled,
            duration_secs: self
                .duration_secs
                .clamp(MIN_REPLAY_DURATION_SECS, MAX_REPLAY_DURATION_SECS),
            bitrate_mbps: self
                .bitrate_mbps
                .clamp(MIN_REPLAY_BITRATE_MBPS, MAX_REPLAY_BITRATE_MBPS),
            fps: normalize_replay_fps(self.fps),
            include_audio: self.include_audio,
            clips_dir: sanitize_optional_string(self.clips_dir),
        }
    }
}

/// Diferença resultante da aplicação de um `ConsoleProfile`, usada para evitar reinícios
/// desnecessários de hardware quando apenas ajustes em tempo real foram alterados.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProfileDiff {
    pub video_stream_changed: bool,
    pub audio_devices_changed: bool,
    pub audio_enabled_changed: bool,
}

/// Configuração raiz persistida em `config.json` (portátil ou `%APPDATA%/capture-viewer/config.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub schema_version: u32,
    pub active_profile: Option<String>,
    pub video: VideoConfig,
    pub color: ColorConfig,
    pub audio: AudioConfig,
    pub window: WindowConfig,
    pub media: MediaConfig,
    pub replay: ReplayConfig,
    pub profiles: Vec<ConsoleProfile>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            active_profile: None,
            video: VideoConfig::default(),
            color: ColorConfig::default(),
            audio: AudioConfig::default(),
            window: WindowConfig::default(),
            media: MediaConfig::default(),
            replay: ReplayConfig::default(),
            profiles: Vec::new(),
        }
    }
}

impl AppConfig {
    /// Normaliza todos os campos para faixas seguras caso o JSON tenha sido editado manualmente.
    pub fn sanitized(self) -> Self {
        let schema_version = if self.schema_version == 0 {
            CURRENT_SCHEMA_VERSION
        } else {
            self.schema_version
        };

        let profiles: Vec<ConsoleProfile> = self
            .profiles
            .into_iter()
            .filter_map(ConsoleProfile::sanitized)
            .collect();

        let active_profile = sanitize_optional_string(self.active_profile).filter(|active| {
            profiles
                .iter()
                .any(|p| p.name.eq_ignore_ascii_case(active))
        });

        Self {
            schema_version,
            active_profile,
            video: self.video.sanitized(),
            color: self.color.sanitized(),
            audio: self.audio.sanitized(),
            window: self.window.sanitized(),
            media: self.media.sanitized(),
            replay: self.replay.sanitized(),
            profiles,
        }
    }

    /// Salva um novo perfil ou atualiza o existente com mesmo nome, preservando a ordem.
    pub fn upsert_profile(&mut self, profile: ConsoleProfile) {
        let Some(clean) = profile.sanitized() else {
            return;
        };

        if let Some(existing) = self
            .profiles
            .iter_mut()
            .find(|p| p.name == clean.name || p.name.eq_ignore_ascii_case(&clean.name))
        {
            *existing = clean;
        } else {
            self.profiles.push(clean);
        }
    }

    /// Remove o perfil pelo nome; limpa `active_profile` caso o perfil removido fosse o ativo.
    pub fn delete_profile(&mut self, name: &str) -> bool {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return false;
        }

        let pos = self
            .profiles
            .iter()
            .position(|p| p.name == trimmed)
            .or_else(|| {
                self.profiles
                    .iter()
                    .position(|p| p.name.eq_ignore_ascii_case(trimmed))
            });

        let Some(idx) = pos else {
            return false;
        };

        let removed = self.profiles.remove(idx);
        if self
            .active_profile
            .as_deref()
            .is_some_and(|active| active.eq_ignore_ascii_case(&removed.name))
        {
            self.active_profile = None;
        }
        true
    }

    /// Aplica um perfil salvo sobre `video`, `color` e `audio`, retornando o `ProfileDiff`
    /// que indica se o stream de vídeo ou os dispositivos de áudio precisam ser reiniciados.
    pub fn apply_profile(&mut self, name: &str) -> Option<ProfileDiff> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return None;
        }

        let target = self
            .profiles
            .iter()
            .find(|p| p.name == trimmed)
            .or_else(|| {
                self.profiles
                    .iter()
                    .find(|p| p.name.eq_ignore_ascii_case(trimmed))
            })?
            .clone()
            .sanitized()?;

        let video_stream_changed = self.video.device_id != target.video.device_id
            || self.video.device_friendly_name != target.video.device_friendly_name
            || self.video.width != target.video.width
            || self.video.height != target.video.height
            || !opt_f32_approx_eq(self.video.fps, target.video.fps)
            || self.video.pixel_format != target.video.pixel_format;

        let audio_devices_changed = self.audio.input_device != target.audio.input_device
            || self.audio.output_device != target.audio.output_device;

        let audio_enabled_changed = self.audio.enabled != target.audio.enabled;

        self.video = target.video;
        self.color = target.color;
        self.audio = target.audio;
        self.active_profile = Some(target.name);

        Some(ProfileDiff {
            video_stream_changed,
            audio_devices_changed,
            audio_enabled_changed,
        })
    }
}

fn opt_f32_approx_eq(a: Option<f32>, b: Option<f32>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => (x - y).abs() < 0.05,
        _ => false,
    }
}

/// Preferências persistidas de captura e exibição de vídeo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoConfig {
    /// Preferencialmente `dshow_alt_name` (`@device_pnp_...`).
    pub device_id: Option<String>,
    /// Fallback caso o dispositivo mude de porta USB e altere o `dshow_alt_name`.
    pub device_friendly_name: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f32>,
    pub pixel_format: Option<PixelFormat>,
    pub aspect_ratio: AspectRatio,
    /// Preset de shader / upscaling GPU (`Off`, `FsrUpscale`, `CasSharpen`, `Custom`).
    pub shader_preset: ShaderPreset,
    /// Aplica filtro de anti-serrilhado FXAA 3.11 na GPU (pode ser combinado com FSR ou CAS).
    pub anti_aliasing: bool,
    /// Recorte de bordas (Crop/Overscan) em porcentagem (`0.0..=15.0%`), aplicado via GPU.
    pub overscan_percent: f32,
    /// Desentrelaçamento em tempo real (`Off`, `Bob`, `Yadif`) para sinais 480i/1080i.
    pub deinterlace: DeinterlaceMode,
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            device_id: None,
            device_friendly_name: None,
            width: None,
            height: None,
            fps: None,
            pixel_format: None,
            aspect_ratio: AspectRatio::Auto,
            shader_preset: ShaderPreset::Off,
            anti_aliasing: false,
            overscan_percent: MIN_OVERSCAN_PERCENT,
            deinterlace: DeinterlaceMode::Off,
        }
    }
}

impl VideoConfig {
    pub fn sanitized(self) -> Self {
        Self {
            device_id: sanitize_optional_string(self.device_id),
            device_friendly_name: sanitize_optional_string(self.device_friendly_name),
            width: self.width.filter(|w| *w > 0),
            height: self.height.filter(|h| *h > 0),
            fps: self.fps.filter(|f| f.is_finite() && *f > 0.0),
            pixel_format: self.pixel_format,
            aspect_ratio: self.aspect_ratio,
            shader_preset: self.shader_preset.sanitized(),
            anti_aliasing: self.anti_aliasing,
            overscan_percent: clamp_overscan_percent(self.overscan_percent),
            deinterlace: self.deinterlace,
        }
    }
}

/// Preferências persistidas de cor e range executadas na GPU pelo `libmpv`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ColorConfig {
    pub brightness: i64,
    pub contrast: i64,
    pub saturation: i64,
    pub gamma: i64,
    pub color_range: ColorRange,
}

impl Default for ColorConfig {
    fn default() -> Self {
        Self {
            brightness: 0,
            contrast: 0,
            saturation: 0,
            gamma: 0,
            color_range: ColorRange::Auto,
        }
    }
}

impl ColorConfig {
    /// Clampa brilho, contraste, saturação e gama para `-100..=100`.
    pub fn sanitized(&self) -> Self {
        Self {
            brightness: self.brightness.clamp(-100, 100),
            contrast: self.contrast.clamp(-100, 100),
            saturation: self.saturation.clamp(-100, 100),
            gamma: self.gamma.clamp(-100, 100),
            color_range: self.color_range,
        }
    }

    /// Converte para `VideoColorSettings` pronto para aplicação direta no `MpvEngine`.
    pub fn to_video_color_settings(&self) -> VideoColorSettings {
        let clean = self.sanitized();
        VideoColorSettings {
            brightness: clean.brightness,
            contrast: clean.contrast,
            saturation: clean.saturation,
            gamma: clean.gamma,
            color_range: clean.color_range,
        }
    }
}

/// Preferências persistidas do pipeline de áudio WASAPI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    pub enabled: bool,
    pub input_device: Option<String>,
    /// `None` seleciona a saída padrão WASAPI.
    pub output_device: Option<String>,
    pub volume: f32,
    pub muted: bool,
    pub buffer_ms: u32,
    pub delay_offset_ms: i32,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            input_device: None,
            output_device: None,
            volume: DEFAULT_VOLUME,
            muted: false,
            buffer_ms: DEFAULT_BUFFER_MS,
            delay_offset_ms: 0,
        }
    }
}

impl AudioConfig {
    pub fn sanitized(self) -> Self {
        Self {
            enabled: self.enabled,
            input_device: sanitize_optional_string(self.input_device),
            output_device: sanitize_optional_string(self.output_device),
            volume: clamp_volume(self.volume),
            muted: self.muted,
            buffer_ms: clamp_buffer_ms(self.buffer_ms),
            delay_offset_ms: clamp_delay_offset_ms(self.delay_offset_ms),
        }
    }
}

/// Modo de exibição da janela principal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum DisplayMode {
    /// Janela comum redimensionável com barra de título e bordas do Windows.
    #[default]
    Windowed,
    /// Tela cheia em janela sem bordas ocupando exatamente o monitor atual (Alt+Tab instantâneo).
    BorderlessWindowed,
    /// Tela cheia nativa do SO/monitor.
    Fullscreen,
}

impl DisplayMode {
    /// Retorna `true` para modos que ocupam o monitor inteiro (`BorderlessWindowed` ou `Fullscreen`).
    pub fn is_fullscreen_like(self) -> bool {
        matches!(self, Self::BorderlessWindowed | Self::Fullscreen)
    }

    /// Rótulo amigável em português exibido na UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::Windowed => "Janela",
            Self::BorderlessWindowed => "Tela Cheia em Janela",
            Self::Fullscreen => "Tela Cheia",
        }
    }
}

impl std::fmt::Display for DisplayMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// Tema visual da interface CrabCapture (persistido em `config.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ThemeMode {
    /// Acompanha automaticamente o modo Claro/Escuro do Windows (CrabCapture Dark / Light).
    #[default]
    System,
    /// CrabCapture Dark (padrão escuro).
    CrabDark,
    /// CrabCapture Light (padrão claro).
    CrabLight,
    /// Paleta escura suave baseada em Catppuccin Macchiato.
    CatppuccinMacchiato,
    /// Fundo preto puro de alto contraste para monitores OLED.
    OledDark,
    /// Estética terminal/hacker escura com destaques verde fósforo e roxo neon.
    RetroTerminal,
}

const ALL_THEME_MODES: [ThemeMode; 6] = [
    ThemeMode::System,
    ThemeMode::CrabDark,
    ThemeMode::CrabLight,
    ThemeMode::CatppuccinMacchiato,
    ThemeMode::OledDark,
    ThemeMode::RetroTerminal,
];

impl ThemeMode {
    /// Lista ordenada de todos os modos de tema exibidos no seletor da UI.
    pub fn all() -> &'static [ThemeMode] {
        &ALL_THEME_MODES
    }

    /// Nome amigável do tema exibido na interface.
    pub fn display_name(&self) -> &'static str {
        match self {
            Self::System => "Sistema (Auto)",
            Self::CrabDark => "CrabCapture Dark",
            Self::CrabLight => "CrabCapture Light",
            Self::CatppuccinMacchiato => "Catppuccin Macchiato",
            Self::OledDark => "OLED Dark",
            Self::RetroTerminal => "Retro Terminal",
        }
    }
}

impl std::fmt::Display for ThemeMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.display_name())
    }
}

/// Estado persistido da janela, aparência, modo de exibição, Wake Lock, auto-reconnect e modo Discord.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct WindowConfig {
    pub theme: ThemeMode,
    pub display_mode: DisplayMode,
    pub preferred_fullscreen_mode: DisplayMode,
    pub last_window_size: Option<[f32; 2]>,
    pub always_on_top: bool,
    pub prevent_sleep: bool,
    pub auto_reconnect: bool,
    pub show_telemetry: bool,
    /// Exibe um contador compacto de FPS no canto superior esquerdo (mais discreto que o HUD completo `F3`).
    pub show_fps_counter: bool,
    /// Mantém o título da janela fixo em `"CrabCapture"` para evitar perda de foco na captura do Discord.
    pub discord_friendly_title: bool,
    /// Verifica silenciosamente novas versões no GitHub Releases ~2s após abrir o aplicativo.
    pub auto_check_updates: bool,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            theme: ThemeMode::System,
            display_mode: DisplayMode::Windowed,
            preferred_fullscreen_mode: DisplayMode::BorderlessWindowed,
            last_window_size: None,
            always_on_top: false,
            prevent_sleep: true,
            auto_reconnect: true,
            show_telemetry: false,
            show_fps_counter: false,
            discord_friendly_title: true,
            auto_check_updates: true,
        }
    }
}

impl WindowConfig {
    /// Garante valores válidos para `preferred_fullscreen_mode` e `last_window_size`.
    pub fn sanitized(self) -> Self {
        let preferred_fullscreen_mode = if self.preferred_fullscreen_mode.is_fullscreen_like() {
            self.preferred_fullscreen_mode
        } else {
            DisplayMode::BorderlessWindowed
        };

        let last_window_size = self.last_window_size.filter(|[w, h]| {
            w.is_finite()
                && h.is_finite()
                && *w >= 640.0
                && *h >= 360.0
                && *w <= 16_384.0
                && *h <= 16_384.0
        });

        Self {
            theme: self.theme,
            display_mode: self.display_mode,
            preferred_fullscreen_mode,
            last_window_size,
            always_on_top: self.always_on_top,
            prevent_sleep: self.prevent_sleep,
            auto_reconnect: self.auto_reconnect,
            show_telemetry: self.show_telemetry,
            show_fps_counter: self.show_fps_counter,
            discord_friendly_title: self.discord_friendly_title,
            auto_check_updates: self.auto_check_updates,
        }
    }
}

#[derive(Deserialize)]
#[serde(default)]
struct RawWindowConfig {
    theme: ThemeMode,
    display_mode: Option<DisplayMode>,
    /// Campo legado de versões anteriores (M4F1/M4F2); migrado silenciosamente para `display_mode`.
    fullscreen: Option<bool>,
    preferred_fullscreen_mode: Option<DisplayMode>,
    last_window_size: Option<[f32; 2]>,
    always_on_top: bool,
    prevent_sleep: bool,
    auto_reconnect: bool,
    show_telemetry: bool,
    show_fps_counter: bool,
    discord_friendly_title: bool,
    auto_check_updates: bool,
}

impl Default for RawWindowConfig {
    fn default() -> Self {
        let defaults = WindowConfig::default();
        Self {
            theme: defaults.theme,
            display_mode: None,
            fullscreen: None,
            preferred_fullscreen_mode: None,
            last_window_size: defaults.last_window_size,
            always_on_top: defaults.always_on_top,
            prevent_sleep: defaults.prevent_sleep,
            auto_reconnect: defaults.auto_reconnect,
            show_telemetry: defaults.show_telemetry,
            show_fps_counter: defaults.show_fps_counter,
            discord_friendly_title: defaults.discord_friendly_title,
            auto_check_updates: defaults.auto_check_updates,
        }
    }
}

impl<'de> Deserialize<'de> for WindowConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawWindowConfig::deserialize(deserializer)?;
        let display_mode = match raw.display_mode {
            Some(mode) => mode,
            None => match raw.fullscreen {
                Some(true) => DisplayMode::Fullscreen,
                Some(false) | None => DisplayMode::Windowed,
            },
        };
        let preferred_fullscreen_mode = raw
            .preferred_fullscreen_mode
            .unwrap_or(DisplayMode::BorderlessWindowed);

        Ok(Self {
            theme: raw.theme,
            display_mode,
            preferred_fullscreen_mode,
            last_window_size: raw.last_window_size,
            always_on_top: raw.always_on_top,
            prevent_sleep: raw.prevent_sleep,
            auto_reconnect: raw.auto_reconnect,
            show_telemetry: raw.show_telemetry,
            show_fps_counter: raw.show_fps_counter,
            discord_friendly_title: raw.discord_friendly_title,
            auto_check_updates: raw.auto_check_updates,
        })
    }
}

/// Perfil salvo por console ou jogo (preparado para M5F1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ConsoleProfile {
    pub name: String,
    pub video: VideoConfig,
    pub color: ColorConfig,
    pub audio: AudioConfig,
}

impl ConsoleProfile {
    fn sanitized(self) -> Option<Self> {
        let name = self.name.trim().to_string();
        if name.is_empty() {
            return None;
        }
        Some(Self {
            name,
            video: self.video.sanitized(),
            color: self.color.sanitized(),
            audio: self.audio.sanitized(),
        })
    }
}

fn sanitize_optional_string(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_json_deserializes_with_defaults_and_sanitizes_bounds() {
        let partial_json = r#"{
            "video": {
                "device_friendly_name": "  USB3.0 Capture  ",
                "width": 0,
                "height": 1080,
                "fps": -60.0
            },
            "color": {
                "brightness": -500,
                "contrast": 250,
                "color_range": "Full"
            },
            "audio": {
                "volume": 9.5,
                "buffer_ms": 2,
                "delay_offset_ms": 999
            },
            "profiles": [
                { "name": "   " },
                { "name": "Switch", "color": { "gamma": 150 } }
            ]
        }"#;

        let parsed: Result<AppConfig, _> = serde_json::from_str(partial_json);
        assert!(parsed.is_ok(), "JSON parcial deveria desserializar sem erro");

        if let Ok(raw) = parsed {
            let clean = raw.sanitized();
            assert_eq!(clean.schema_version, CURRENT_SCHEMA_VERSION);
            assert_eq!(clean.active_profile, None);

            // Vídeo sanitizado + defaults preservados
            assert_eq!(
                clean.video.device_friendly_name.as_deref(),
                Some("USB3.0 Capture")
            );
            assert_eq!(clean.video.width, None);
            assert_eq!(clean.video.height, Some(1080));
            assert_eq!(clean.video.fps, None);
            assert_eq!(clean.video.aspect_ratio, AspectRatio::Auto);
            assert_eq!(clean.video.shader_preset, ShaderPreset::Off);
            assert!((clean.video.overscan_percent - 0.0).abs() < 1e-6);

            // Cor clampada em -100..=100
            assert_eq!(clean.color.brightness, -100);
            assert_eq!(clean.color.contrast, 100);
            assert_eq!(clean.color.saturation, 0);
            assert_eq!(clean.color.gamma, 0);
            assert_eq!(clean.color.color_range, ColorRange::Full);

            let mpv_color = clean.color.to_video_color_settings();
            assert_eq!(mpv_color.brightness, -100);
            assert_eq!(mpv_color.contrast, 100);
            assert_eq!(mpv_color.color_range, ColorRange::Full);

            // Áudio clampado + default `enabled = true` mantido
            assert!(clean.audio.enabled);
            assert!((clean.audio.volume - 1.5).abs() < 1e-6);
            assert_eq!(clean.audio.buffer_ms, 10);
            assert_eq!(clean.audio.delay_offset_ms, 200);
            assert!(!clean.audio.muted);

            // Janela com defaults
            assert_eq!(clean.window.display_mode, DisplayMode::Windowed);
            assert_eq!(
                clean.window.preferred_fullscreen_mode,
                DisplayMode::BorderlessWindowed
            );
            assert_eq!(clean.window.last_window_size, None);
            assert!(!clean.window.always_on_top);
            assert!(clean.window.prevent_sleep);
            assert!(clean.window.auto_reconnect);
            assert!(!clean.window.show_telemetry);

            // Perfil sem nome descartado e perfil válido sanitizado
            assert_eq!(clean.profiles.len(), 1);
            assert_eq!(clean.profiles[0].name, "Switch");
            assert_eq!(clean.profiles[0].color.gamma, 100);
        }
    }

    #[test]
    fn empty_json_object_deserializes_to_exact_default() {
        let parsed: Result<AppConfig, _> = serde_json::from_str("{}");
        assert!(parsed.is_ok());
        if let Ok(cfg) = parsed {
            assert_eq!(cfg.sanitized(), AppConfig::default());
        }
    }

    #[test]
    fn display_mode_roundtrips_and_migrates_legacy_fullscreen() {
        // 1. Roundtrip de todos os 3 modos de exibição
        for mode in [
            DisplayMode::Windowed,
            DisplayMode::BorderlessWindowed,
            DisplayMode::Fullscreen,
        ] {
            let mut cfg = AppConfig::default();
            cfg.window.display_mode = mode;
            cfg.window.preferred_fullscreen_mode = if mode.is_fullscreen_like() {
                mode
            } else {
                DisplayMode::BorderlessWindowed
            };
            cfg.window.last_window_size = Some([1600.0, 900.0]);

            let json = serde_json::to_string(&cfg);
            assert!(json.is_ok());
            if let Ok(text) = json {
                assert!(
                    !text.contains("\"fullscreen\""),
                    "campo legado fullscreen não deve ser reemitido: {text}"
                );
                let loaded: Result<AppConfig, _> = serde_json::from_str(&text);
                assert!(loaded.is_ok());
                if let Ok(roundtripped) = loaded {
                    assert_eq!(roundtripped.sanitized(), cfg);
                }
            }
        }

        // 2. Migração silenciosa do campo legado `fullscreen: true`
        let legacy_true = r#"{ "window": { "fullscreen": true, "always_on_top": true } }"#;
        let parsed_legacy: Result<AppConfig, _> = serde_json::from_str(legacy_true);
        assert!(parsed_legacy.is_ok());
        if let Ok(cfg) = parsed_legacy {
            let clean = cfg.sanitized();
            assert_eq!(clean.window.display_mode, DisplayMode::Fullscreen);
            assert_eq!(
                clean.window.preferred_fullscreen_mode,
                DisplayMode::BorderlessWindowed
            );
            assert!(clean.window.always_on_top);
            assert!(clean.window.prevent_sleep);
            assert!(clean.window.auto_reconnect);
        }

        // 3. `display_mode` explícito tem precedência sobre `fullscreen` legado e sanitização corrige inválidos
        let explicit_and_invalid = r#"{
            "window": {
                "fullscreen": true,
                "display_mode": "BorderlessWindowed",
                "preferred_fullscreen_mode": "Windowed",
                "last_window_size": [320.0, 200.0],
                "prevent_sleep": false,
                "auto_reconnect": false
            }
        }"#;
        let parsed_explicit: Result<AppConfig, _> = serde_json::from_str(explicit_and_invalid);
        assert!(parsed_explicit.is_ok());
        if let Ok(cfg) = parsed_explicit {
            let clean = cfg.sanitized();
            assert_eq!(clean.window.display_mode, DisplayMode::BorderlessWindowed);
            assert_eq!(
                clean.window.preferred_fullscreen_mode,
                DisplayMode::BorderlessWindowed
            );
            assert_eq!(clean.window.last_window_size, None);
            assert!(!clean.window.prevent_sleep);
            assert!(!clean.window.auto_reconnect);
        }
    }

    #[test]
    fn overscan_percent_clamps_bounds_and_handles_non_finite() {
        assert_eq!(clamp_overscan_percent(-3.5), 0.0);
        assert_eq!(clamp_overscan_percent(0.0), 0.0);
        assert_eq!(clamp_overscan_percent(2.5), 2.5);
        assert_eq!(clamp_overscan_percent(15.0), 15.0);
        assert_eq!(clamp_overscan_percent(42.0), 15.0);
        assert_eq!(clamp_overscan_percent(f32::NAN), 0.0);
        assert_eq!(clamp_overscan_percent(f32::INFINITY), 0.0);

        let mut cfg = AppConfig::default();
        cfg.video.overscan_percent = 25.0;
        cfg.video.shader_preset = ShaderPreset::Custom("../evil/custom.glsl".to_string());
        let clean = cfg.sanitized();
        assert_eq!(clean.video.overscan_percent, 15.0);
        assert_eq!(
            clean.video.shader_preset,
            ShaderPreset::Custom("custom.glsl".to_string())
        );
    }

    #[test]
    fn profile_upsert_apply_diff_and_delete_work_cleanly() {
        let mut cfg = AppConfig::default();
        cfg.video.device_id = Some("@device_pnp_cap".to_string());
        cfg.video.device_friendly_name = Some("USB3.0 Capture".to_string());
        cfg.video.width = Some(1920);
        cfg.video.height = Some(1080);
        cfg.video.fps = Some(60.0);
        cfg.video.pixel_format = Some(PixelFormat::Nv12);
        cfg.audio.input_device = Some("Capture Audio".to_string());

        // Perfil 1: mesmo hardware/resolução, muda apenas shader/cor/overscan/volume
        let mut switch_profile = ConsoleProfile {
            name: "Switch".to_string(),
            video: cfg.video.clone(),
            color: ColorConfig {
                saturation: 12,
                color_range: ColorRange::Full,
                ..ColorConfig::default()
            },
            audio: cfg.audio.clone(),
        };
        switch_profile.video.shader_preset = ShaderPreset::CasSharpen;
        switch_profile.video.overscan_percent = 2.5;
        switch_profile.audio.volume = 0.85;

        // Perfil 2: muda resolução (480p) + FSR + FXAA + 4:3
        let mut ps2_profile = ConsoleProfile {
            name: "PS2 Retrô".to_string(),
            video: cfg.video.clone(),
            color: ColorConfig::default(),
            audio: cfg.audio.clone(),
        };
        ps2_profile.video.width = Some(720);
        ps2_profile.video.height = Some(480);
        ps2_profile.video.aspect_ratio = AspectRatio::Ratio4x3;
        ps2_profile.video.shader_preset = ShaderPreset::FsrUpscale;
        ps2_profile.video.anti_aliasing = true;
        ps2_profile.video.overscan_percent = 5.0;

        cfg.upsert_profile(switch_profile.clone());
        cfg.upsert_profile(ps2_profile);
        assert_eq!(cfg.profiles.len(), 2);
        assert_eq!(cfg.profiles[0].name, "Switch");
        assert_eq!(cfg.profiles[1].name, "PS2 Retrô");

        // Upsert no perfil existente preserva ordem e atualiza valores
        switch_profile.video.overscan_percent = 3.0;
        cfg.upsert_profile(switch_profile);
        assert_eq!(cfg.profiles.len(), 2);
        assert_eq!(cfg.profiles[0].name, "Switch");
        assert!((cfg.profiles[0].video.overscan_percent - 3.0).abs() < 1e-6);

        // Aplicar Switch: mesma resolução/hardware -> video_stream_changed == false
        let diff_switch = cfg.apply_profile("Switch");
        assert_eq!(
            diff_switch,
            Some(ProfileDiff {
                video_stream_changed: false,
                audio_devices_changed: false,
                audio_enabled_changed: false,
            })
        );
        assert_eq!(cfg.active_profile.as_deref(), Some("Switch"));
        assert_eq!(cfg.video.shader_preset, ShaderPreset::CasSharpen);
        assert_eq!(cfg.color.saturation, 12);
        assert!((cfg.video.overscan_percent - 3.0).abs() < 1e-6);

        // Aplicar PS2 Retrô: resolução mudou 1920x1080 -> 720x480 -> video_stream_changed == true
        let diff_ps2 = cfg.apply_profile("PS2 Retrô");
        assert_eq!(
            diff_ps2,
            Some(ProfileDiff {
                video_stream_changed: true,
                audio_devices_changed: false,
                audio_enabled_changed: false,
            })
        );
        assert_eq!(cfg.active_profile.as_deref(), Some("PS2 Retrô"));
        assert_eq!(cfg.video.width, Some(720));
        assert_eq!(cfg.video.height, Some(480));
        assert_eq!(cfg.video.aspect_ratio, AspectRatio::Ratio4x3);
        assert_eq!(cfg.video.shader_preset, ShaderPreset::FsrUpscale);
        assert!(cfg.video.anti_aliasing);

        // Modos legados removidos (CRT / IntegerScaling) migram com segurança para Off
        assert_eq!(ShaderPreset::CrtScanlines.sanitized(), ShaderPreset::Off);
        assert_eq!(ShaderPreset::IntegerScaling.sanitized(), ShaderPreset::Off);

        // Deletar perfil ativo limpa active_profile
        assert!(cfg.delete_profile("PS2 Retrô"));
        assert_eq!(cfg.active_profile, None);
        assert_eq!(cfg.profiles.len(), 1);
        assert!(!cfg.delete_profile("Inexistente"));
    }

    #[test]
    fn deinterlace_media_config_discord_title_and_profile_diff() {
        // 1. Defaults e serialização de DeinterlaceMode + MediaConfig + discord_friendly_title
        let default_cfg = AppConfig::default();
        assert_eq!(default_cfg.video.deinterlace, DeinterlaceMode::Off);
        assert!(default_cfg.window.discord_friendly_title);
        assert_eq!(default_cfg.media, MediaConfig::default());

        for mode in [
            DeinterlaceMode::Off,
            DeinterlaceMode::Bob,
            DeinterlaceMode::Yadif,
        ] {
            let mut cfg = AppConfig::default();
            cfg.video.deinterlace = mode;
            cfg.window.discord_friendly_title = false;
            cfg.media.screenshots_dir = Some("  C:\\Captures\\PNG  ".to_string());
            cfg.media.recordings_dir = Some("   ".to_string());

            let json = serde_json::to_string(&cfg);
            assert!(json.is_ok());
            if let Ok(text) = json {
                let parsed: Result<AppConfig, _> = serde_json::from_str(&text);
                assert!(parsed.is_ok());
                if let Ok(loaded) = parsed {
                    let clean = loaded.sanitized();
                    assert_eq!(clean.video.deinterlace, mode);
                    assert!(!clean.window.discord_friendly_title);
                    assert_eq!(
                        clean.media.screenshots_dir.as_deref(),
                        Some("C:\\Captures\\PNG")
                    );
                    assert_eq!(clean.media.recordings_dir, None);
                }
            }
        }

        // 2. Alterar apenas `deinterlace` num perfil NÃO solicita reinício do stream de vídeo
        let mut cfg = AppConfig::default();
        cfg.video.device_id = Some("@device_pnp_cap".to_string());
        cfg.video.width = Some(720);
        cfg.video.height = Some(480);
        cfg.video.fps = Some(60.0);
        cfg.video.pixel_format = Some(PixelFormat::Yuy2);

        let mut retro = ConsoleProfile {
            name: "PS2 480i".to_string(),
            video: cfg.video.clone(),
            color: cfg.color,
            audio: cfg.audio.clone(),
        };
        retro.video.deinterlace = DeinterlaceMode::Bob;
        cfg.upsert_profile(retro);

        let diff = cfg.apply_profile("PS2 480i");
        assert_eq!(
            diff,
            Some(ProfileDiff {
                video_stream_changed: false,
                audio_devices_changed: false,
                audio_enabled_changed: false,
            })
        );
        assert_eq!(cfg.video.deinterlace, DeinterlaceMode::Bob);
    }

    #[test]
    fn replay_config_defaults_clamping_fps_normalization_and_backcompat() {
        // 1. JSON antigo sem o campo `replay` carrega com defaults seguros (desligado)
        let legacy_json = r#"{ "schema_version": 1 }"#;
        let parsed_legacy: Result<AppConfig, _> = serde_json::from_str(legacy_json);
        assert!(parsed_legacy.is_ok());
        if let Ok(cfg) = parsed_legacy {
            let clean = cfg.sanitized();
            assert!(!clean.replay.enabled);
            assert_eq!(clean.replay.duration_secs, 120);
            assert_eq!(clean.replay.bitrate_mbps, 14);
            assert_eq!(clean.replay.fps, 60);
            assert!(clean.replay.include_audio);
            assert_eq!(clean.replay.clips_dir, None);
        }

        // 2. Sanitização clampa duration_secs (15..=600), bitrate_mbps (4..=30) e normaliza fps (30/60)
        let low_raw = ReplayConfig {
            enabled: true,
            duration_secs: 3,
            bitrate_mbps: 1,
            fps: 24,
            include_audio: false,
            clips_dir: Some("  D:\\Clips\\Switch  ".to_string()),
        }
        .sanitized();
        assert!(low_raw.enabled);
        assert_eq!(low_raw.duration_secs, 15);
        assert_eq!(low_raw.bitrate_mbps, 4);
        assert_eq!(low_raw.fps, 30);
        assert!(!low_raw.include_audio);
        assert_eq!(low_raw.clips_dir.as_deref(), Some("D:\\Clips\\Switch"));

        let high_raw = ReplayConfig {
            enabled: true,
            duration_secs: 3_600,
            bitrate_mbps: 80,
            fps: 120,
            include_audio: true,
            clips_dir: Some("   ".to_string()),
        }
        .sanitized();
        assert_eq!(high_raw.duration_secs, 600);
        assert_eq!(high_raw.bitrate_mbps, 30);
        assert_eq!(high_raw.fps, 60);
        assert_eq!(high_raw.clips_dir, None);

        assert_eq!(normalize_replay_fps(0), 30);
        assert_eq!(normalize_replay_fps(30), 30);
        assert_eq!(normalize_replay_fps(44), 30);
        assert_eq!(normalize_replay_fps(45), 60);
        assert_eq!(normalize_replay_fps(50), 60);
        assert_eq!(normalize_replay_fps(60), 60);
    }

    #[test]
    fn theme_mode_roundtrips_all_variants_and_defaults_to_system_for_legacy_json() {
        // 1. JSON antigo sem o campo `theme` deve fazer fallback seguro para ThemeMode::System
        let legacy_json = r#"{ "schema_version": 1, "window": { "always_on_top": true } }"#;
        let parsed_legacy: Result<AppConfig, _> = serde_json::from_str(legacy_json);
        assert!(parsed_legacy.is_ok());
        if let Ok(cfg) = parsed_legacy {
            assert_eq!(cfg.window.theme, ThemeMode::System);
            assert!(cfg.window.always_on_top);
        }

        // 2. Roundtrip JSON de todos os 6 presets de ThemeMode
        assert_eq!(ThemeMode::all().len(), 6);
        for &mode in ThemeMode::all() {
            let mut cfg = AppConfig::default();
            cfg.window.theme = mode;
            let json = serde_json::to_string(&cfg);
            assert!(json.is_ok(), "falha ao serializar ThemeMode::{mode:?}");
            if let Ok(text) = json {
                let decoded: Result<AppConfig, _> = serde_json::from_str(&text);
                assert!(decoded.is_ok(), "falha ao desserializar ThemeMode::{mode:?}");
                if let Ok(restored) = decoded {
                    assert_eq!(restored.window.theme, mode);
                }
            }
            assert!(!mode.display_name().is_empty());
        }
    }
}
