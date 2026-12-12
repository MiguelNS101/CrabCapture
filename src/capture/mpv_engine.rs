use crate::capture::device_enum::{PixelFormat, VideoCapability, VideoDeviceInfo};
use crate::config::schema::{clamp_overscan_percent, DeinterlaceMode, ShaderPreset};
use crate::platform::runtime_bootstrap::{
    managed_shaders_dir, resolve_libmpv_with_origin, LibmpvOrigin,
};
use crate::replay::{ReplayFrameSink, ReplayVideoFrame};
use anyhow::{anyhow, bail, Context, Result};
use glow::HasContext;
use libmpv2::events::Event;
use libmpv2::mpv_end_file_reason;
use libmpv2::render::{
    mpv_render_update, OpenGLInitParams, RenderContext, RenderParam, RenderParamApiType,
};
use libmpv2::Mpv;
use serde::{Deserialize, Serialize};
use std::ffi::c_void;
use std::fmt;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

const SHADER_CAS_SHARPEN: &str = include_str!("../../shaders/cas_sharpen.glsl");
const SHADER_FSR_UPSCALE: &str = include_str!("../../shaders/fsr_upscale.glsl");
const SHADER_FXAA_ANTIALIAS: &str = include_str!("../../shaders/fxaa_antialias.glsl");

const FXAA_SHADER_FILENAME: &str = "fxaa_antialias.glsl";

const BUILT_IN_SHADER_FILES: &[(&str, &str)] = &[
    ("cas_sharpen.glsl", SHADER_CAS_SHARPEN),
    ("fsr_upscale.glsl", SHADER_FSR_UPSCALE),
    (FXAA_SHADER_FILENAME, SHADER_FXAA_ANTIALIAS),
];

/// Arquivos embutidos (incluindo `crt_scanlines.glsl` legado) ignorados na listagem de shaders customizados.
const BUILT_IN_SHADERS: &[&str] = &[
    "cas_sharpen.glsl",
    "fsr_upscale.glsl",
    FXAA_SHADER_FILENAME,
    "crt_scanlines.glsl",
];

static PRELOADED_DLL_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Modo de trava de proporção aplicado ao retângulo de vídeo dentro do canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum AspectRatio {
    #[default]
    Auto,
    Ratio16x9,
    Ratio4x3,
    Stretch,
}

impl AspectRatio {
    /// Alterna ciclicamente entre os modos (`Auto` → `16:9` → `4:3` → `Stretch` → `Auto`).
    pub fn next(self) -> Self {
        match self {
            Self::Auto => Self::Ratio16x9,
            Self::Ratio16x9 => Self::Ratio4x3,
            Self::Ratio4x3 => Self::Stretch,
            Self::Stretch => Self::Auto,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Ratio16x9 => "16:9",
            Self::Ratio4x3 => "4:3",
            Self::Stretch => "Stretch",
        }
    }
}

impl fmt::Display for AspectRatio {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Calcula o retângulo centralizado `(x, y, width, height)` de destino do vídeo no canvas.
///
/// - Aplica letterbox (barras horizontais) ou pillarbox (barras verticais) preservando a proporção.
/// - No modo `Stretch`, ocupa 100% do canvas sem barras.
/// - Protegido contra dimensões zero, negativas ou não finitas (nunca divide por zero ou gera `NaN`).
#[allow(dead_code)]
pub fn compute_video_rect(
    canvas_w: f32,
    canvas_h: f32,
    video_w: u32,
    video_h: u32,
    mode: AspectRatio,
) -> (f32, f32, f32, f32) {
    compute_video_rect_ex(canvas_w, canvas_h, video_w, video_h, mode, false)
}

/// Versão estendida de `compute_video_rect` com suporte a **Integer Scaling** (pixel art sem
/// distorção subpixel).
///
/// Quando `integer_scaling == true`, `mode != AspectRatio::Stretch` e o vídeo (`video_w x video_h`)
/// couber ao menos `1x` dentro do canvas, calcula o maior fator inteiro
/// `k = floor(min(canvas_w / video_w, canvas_h / video_h)).max(1)` e centraliza `(video_w * k, video_h * k)`.
pub fn compute_video_rect_ex(
    canvas_w: f32,
    canvas_h: f32,
    video_w: u32,
    video_h: u32,
    mode: AspectRatio,
    integer_scaling: bool,
) -> (f32, f32, f32, f32) {
    if !canvas_w.is_finite() || !canvas_h.is_finite() || canvas_w <= 0.0 || canvas_h <= 0.0 {
        return (0.0, 0.0, 0.0, 0.0);
    }

    if integer_scaling && mode != AspectRatio::Stretch && video_w > 0 && video_h > 0 {
        let vw = video_w as f32;
        let vh = video_h as f32;
        if canvas_w >= vw && canvas_h >= vh {
            let k = (canvas_w / vw).min(canvas_h / vh).floor().max(1.0);
            let width = vw * k;
            let height = vh * k;
            let x = ((canvas_w - width) * 0.5).floor();
            let y = ((canvas_h - height) * 0.5).floor();
            return (x, y, width, height);
        }
    }

    let target_aspect = match mode {
        AspectRatio::Stretch => return (0.0, 0.0, canvas_w, canvas_h),
        AspectRatio::Ratio16x9 => 16.0_f32 / 9.0_f32,
        AspectRatio::Ratio4x3 => 4.0_f32 / 3.0_f32,
        AspectRatio::Auto => {
            if video_w == 0 || video_h == 0 {
                return (0.0, 0.0, canvas_w, canvas_h);
            }
            (video_w as f32) / (video_h as f32)
        }
    };

    if !target_aspect.is_finite() || target_aspect <= 0.0 {
        return (0.0, 0.0, canvas_w, canvas_h);
    }

    let canvas_aspect = canvas_w / canvas_h;
    let (width, height) = if canvas_aspect > target_aspect {
        // Canvas mais largo que o alvo -> pillarbox (barras laterais pretas)
        let h = canvas_h;
        let w = (h * target_aspect).min(canvas_w);
        (w, h)
    } else {
        // Canvas mais alto que o alvo -> letterbox (barras superior/inferior pretas)
        let w = canvas_w;
        let h = (w / target_aspect).min(canvas_h);
        (w, h)
    };

    let x = (canvas_w - width) * 0.5;
    let y = (canvas_h - height) * 0.5;
    (x, y, width, height)
}

/// Converte porcentagem de Crop/Overscan (`0.0..=15.0%`) no valor logarítmico `video-zoom` do `libmpv`.
///
/// Fórmula: `log2(1.0 / (1.0 - 2.0 * (pct / 100.0)))`, retornando `0.0` para `0%`.
pub fn overscan_percent_to_mpv_zoom(pct: f32) -> f64 {
    let clamped = clamp_overscan_percent(pct);
    if clamped <= 0.0 {
        return 0.0;
    }
    let visible_ratio = 1.0_f64 - 2.0_f64 * (f64::from(clamped) / 100.0_f64);
    (1.0_f64 / visible_ratio).log2()
}

/// Garante que os shaders embutidos (`cas_sharpen`, `fsr_upscale`, `fxaa_antialias`) estejam
/// extraídos e atualizados em `%LOCALAPPDATA%\capture-viewer\shaders\`, sem nunca tocar em
/// arquivos `.glsl` customizados do usuário.
pub fn ensure_builtin_shaders_extracted() -> Result<PathBuf> {
    let dir = managed_shaders_dir();
    std::fs::create_dir_all(&dir).with_context(|| {
        format!(
            "falha ao criar diretório de shaders gerenciados '{}'",
            dir.display()
        )
    })?;

    for &(filename, contents) in BUILT_IN_SHADER_FILES {
        let target = dir.join(filename);
        let needs_write = match std::fs::read_to_string(&target) {
            Ok(existing) => existing != contents,
            Err(_) => true,
        };
        if needs_write {
            std::fs::write(&target, contents).with_context(|| {
                format!("falha ao extrair shader embutido '{}'", target.display())
            })?;
            tracing::debug!(path = %target.display(), "Shader embutido extraído/atualizado.");
        }
    }

    Ok(dir)
}

/// Resolve a pasta `shaders/` na ordem de prioridade:
/// 1. `<exe_dir>\shaders` (override local / pacote portátil)
/// 2. `./shaders` (desenvolvimento local com `cargo run`)
/// 3. `%LOCALAPPDATA%\capture-viewer\shaders` (modo executável standalone)
pub fn resolve_shaders_dir() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            let exe_shaders = parent.join("shaders");
            if exe_shaders.is_dir() {
                return Some(exe_shaders);
            }
        }
    }

    let cwd_shaders = std::env::current_dir()
        .map(|cwd| cwd.join("shaders"))
        .unwrap_or_else(|_| PathBuf::from("shaders"));
    if cwd_shaders.is_dir() {
        return Some(cwd_shaders);
    }

    let managed = managed_shaders_dir();
    if managed.is_dir() {
        return Some(managed);
    }

    None
}

/// Resolve o caminho da `libmpv-2.dll`: `<exe_dir>\libmpv-2.dll` -> `%LOCALAPPDATA%\capture-viewer\runtime\libmpv-2.dll`.
pub fn resolve_libmpv_path() -> Option<PathBuf> {
    resolve_libmpv_with_origin().map(|(path, _)| path)
}

/// Resolve a `libmpv-2.dll` junto com sua origem (`AppDirectory` ou `ManagedRuntime`).
pub fn resolve_libmpv_path_and_origin() -> Option<(PathBuf, LibmpvOrigin)> {
    resolve_libmpv_with_origin()
}

/// Lista nomes de arquivos `.glsl` customizados presentes em `shaders/` (excluindo os 3 built-ins).
pub fn list_custom_shaders() -> Vec<String> {
    let Some(dir) = resolve_shaders_dir() else {
        return Vec::new();
    };
    list_custom_shaders_in_dir(&dir)
}

fn list_custom_shaders_in_dir(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };

    let mut custom = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lower = name.to_lowercase();
        if !lower.ends_with(".glsl") {
            continue;
        }
        if BUILT_IN_SHADERS.iter().any(|b| *b == lower) {
            continue;
        }
        custom.push(name.to_string());
    }

    custom.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()));
    custom
}

/// Snapshot de telemetria de vídeo lido de forma segura do `libmpv` (polling throttled 4 Hz).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoTelemetrySnapshot {
    pub estimated_fps: f64,
    pub container_fps: f64,
    pub width: u32,
    pub height: u32,
    pub pixel_format: String,
    pub dropped_frames: i64,
    pub is_recording: bool,
    pub recording_elapsed_secs: Option<u64>,
}

/// Componentes de data/hora local para nomes de arquivos de screenshot e gravação.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalDateTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

/// Obtém data/hora local do sistema via Win32 `GetLocalTime` (sem dependências extras).
#[cfg(target_os = "windows")]
pub fn current_local_datetime() -> LocalDateTime {
    use windows::Win32::System::SystemInformation::GetLocalTime;

    let st = unsafe { GetLocalTime() };
    LocalDateTime {
        year: st.wYear,
        month: st.wMonth as u8,
        day: st.wDay as u8,
        hour: st.wHour as u8,
        minute: st.wMinute as u8,
        second: st.wSecond as u8,
    }
}

#[cfg(not(target_os = "windows"))]
pub fn current_local_datetime() -> LocalDateTime {
    use std::time::{SystemTime, UNIX_EPOCH};

    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = (rem / 3_600) as u8;
    let minute = ((rem % 3_600) / 60) as u8;
    let second = (rem % 60) as u8;

    // Algoritmo civil_from_days (Howard Hinnant) em UTC
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (y + if m <= 2 { 1 } else { 0 }).clamp(1970, 9999) as u16;

    LocalDateTime {
        year,
        month: m as u8,
        day: d as u8,
        hour,
        minute,
        second,
    }
}

/// Gera nome de arquivo limpo para screenshot PNG (`capture_YYYYMMDD_HHMMSS.png`).
pub fn format_screenshot_filename(dt: LocalDateTime) -> String {
    format!(
        "capture_{:04}{:02}{:02}_{:02}{:02}{:02}.png",
        dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second
    )
}

/// Gera nome de arquivo limpo para gravação direta Matroska (`record_YYYYMMDD_HHMMSS.mkv`).
pub fn format_recording_filename(dt: LocalDateTime) -> String {
    format!(
        "record_{:04}{:02}{:02}_{:02}{:02}{:02}.mkv",
        dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second
    )
}

/// Resolve pasta de saída de mídia (override manual > `%USERPROFILE%\<subdir>\CaptureViewer` > `<exe_dir>\<fallback>`).
pub fn resolve_media_dir_with(
    custom_dir: Option<&str>,
    user_profile: Option<&Path>,
    user_subdir: &str,
    exe_dir: Option<&Path>,
    fallback_subdir: &str,
) -> PathBuf {
    if let Some(custom) = custom_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(custom);
    }
    if let Some(profile) = user_profile {
        return profile.join(user_subdir).join("CaptureViewer");
    }
    if let Some(dir) = exe_dir {
        return dir.join(fallback_subdir);
    }
    PathBuf::from(fallback_subdir)
}

fn resolve_media_dir(custom_dir: Option<&str>, user_subdir: &str, fallback_subdir: &str) -> PathBuf {
    let user_profile = std::env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));

    resolve_media_dir_with(
        custom_dir,
        user_profile.as_deref(),
        user_subdir,
        exe_dir.as_deref(),
        fallback_subdir,
    )
}

fn unique_output_path(dir: &Path, filename: &str) -> PathBuf {
    let candidate = dir.join(filename);
    if !candidate.exists() {
        return candidate;
    }
    let stem = Path::new(filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("capture");
    let ext = Path::new(filename)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    for idx in 1..=999_u32 {
        let name = if ext.is_empty() {
            format!("{stem}_{idx}")
        } else {
            format!("{stem}_{idx}.{ext}")
        };
        let next = dir.join(name);
        if !next.exists() {
            return next;
        }
    }
    candidate
}

/// Resolve o próximo caminho completo de screenshot PNG (evitando sobrescrita no mesmo segundo).
pub fn next_screenshot_path(custom_dir: Option<&str>) -> PathBuf {
    let dir = resolve_media_dir(custom_dir, "Pictures", "captures");
    let filename = format_screenshot_filename(current_local_datetime());
    unique_output_path(&dir, &filename)
}

/// Resolve o próximo caminho completo de gravação `.mkv` (evitando sobrescrita no mesmo segundo).
pub fn next_recording_path(custom_dir: Option<&str>) -> PathBuf {
    let dir = resolve_media_dir(custom_dir, "Videos", "recordings");
    let filename = format_recording_filename(current_local_datetime());
    unique_output_path(&dir, &filename)
}

/// Resumo de eventos de ciclo de vida recebidos da fila não-bloqueante do `libmpv`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MpvEventSummary {
    /// `libmpv` iniciou a abertura do stream/dispositivo (`MPV_EVENT_START_FILE`).
    StartFile,
    /// Stream carregado ou reconfigurado (`MPV_EVENT_FILE_LOADED` / `MPV_EVENT_VIDEO_RECONFIG`).
    VideoReady { width: u32, height: u32 },
    /// Stream encerrado, desconectado ou falhou ao abrir (`MPV_EVENT_END_FILE`).
    EndFile { reason: String, is_error: bool },
}

/// Espaço de níveis de cor de saída na GPU (`video-output-levels`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ColorRange {
    #[default]
    Auto,
    Full,
    Limited,
}

impl ColorRange {
    /// Valor aceito pela propriedade `video-output-levels` do `libmpv`.
    pub fn as_mpv_levels(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Full => "full",
            Self::Limited => "limited",
        }
    }
}

/// Parâmetros de ajuste de imagem em tempo real executados exclusivamente na GPU via `libmpv`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[allow(dead_code)]
pub struct VideoColorSettings {
    pub brightness: i64,
    pub contrast: i64,
    pub saturation: i64,
    pub gamma: i64,
    pub color_range: ColorRange,
}

impl Default for VideoColorSettings {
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

impl VideoColorSettings {
    /// Retorna os ajustes com `brightness`, `contrast`, `saturation` e `gamma` clampados em `-100..=100`.
    #[allow(dead_code)]
    pub fn clamped(self) -> Self {
        Self {
            brightness: self.brightness.clamp(-100, 100),
            contrast: self.contrast.clamp(-100, 100),
            saturation: self.saturation.clamp(-100, 100),
            gamma: self.gamma.clamp(-100, 100),
            color_range: self.color_range,
        }
    }
}

/// Configuração de abertura de um dispositivo de captura DirectShow no `libmpv`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MpvVideoConfig {
    /// Nome do dispositivo passado ao `dshow` (priorizando `dshow_alt_name` sobre `friendly_name`).
    pub device_name: String,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub pixel_format: PixelFormat,
    pub color_range: ColorRange,
}

impl MpvVideoConfig {
    /// Constrói a configuração a partir de um dispositivo e capacidade descobertos via DirectShow,
    /// priorizando `dshow_alt_name` quando disponível e usando `friendly_name` como fallback.
    pub fn from_device_and_capability(
        device: &VideoDeviceInfo,
        cap: &VideoCapability,
        color_range: ColorRange,
    ) -> Self {
        let device_name = preferred_dshow_device_name(device);

        let fps = if cap.max_fps.is_finite() && cap.max_fps > 0.0 {
            cap.max_fps
        } else if cap.default_fps.is_finite() && cap.default_fps > 0.0 {
            cap.default_fps
        } else {
            60.0
        };

        Self {
            device_name,
            width: cap.width,
            height: cap.height,
            fps,
            pixel_format: cap.pixel_format.clone(),
            color_range,
        }
    }
}

/// Seleciona o identificador preferido do dispositivo DirectShow (`dshow_alt_name` > `friendly_name`).
pub fn preferred_dshow_device_name(device: &VideoDeviceInfo) -> String {
    device
        .dshow_alt_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&device.friendly_name)
        .to_string()
}

/// Gera a URL `av://dshow:video=...` esperada pelo demuxer DirectShow do `libmpv`.
pub fn build_dshow_url(device_name: &str) -> String {
    format!("av://dshow:video={device_name}")
}

/// Monta a string de opções `demuxer-lavf-o` conforme o ADR-05.
///
/// - Sempre inclui `video_size=<W>x<H>`, `framerate=<FPS>` (quando válido) e `rtbufsize=64M`.
/// - Para `PixelFormat::Mjpeg`, inclui `vcodec=mjpeg` (nunca `pixel_format=mjpeg`).
/// - Para formatos crus suportados (`Nv12`, `Yuy2`, `I420`, `Rgb24`, `Rgb32`), inclui `pixel_format=<fmt>`.
pub fn build_dshow_lavf_opts(cfg: &MpvVideoConfig) -> String {
    let mut opts = Vec::with_capacity(4);
    opts.push(format!("video_size={}x{}", cfg.width, cfg.height));

    if let Some(fps_str) = format_dshow_framerate(cfg.fps) {
        opts.push(format!("framerate={fps_str}"));
    }

    if let Some((key, value)) = cfg.pixel_format.dshow_ffmpeg_arg() {
        opts.push(format!("{key}={value}"));
    }

    opts.push("rtbufsize=64M".to_string());
    opts.join(",")
}

fn format_dshow_framerate(fps: f32) -> Option<String> {
    if !fps.is_finite() || fps <= 0.0 {
        return None;
    }
    let rounded = fps.round();
    if (fps - rounded).abs() < 0.05 {
        Some(format!("{}", rounded as u32))
    } else {
        Some(format!("{fps:.2}"))
    }
}

/// Pré-carrega `libmpv-2.dll` a partir de `path` chamando `SetDllDirectoryW` no diretório pai
/// e `LoadLibraryW` no caminho completo, **mantendo o módulo residente no processo** (sem chamar
/// `FreeLibrary`) para que o `/DELAYLOAD:libmpv-2.dll` do MSVC resolva todos os símbolos direto
/// para a DLL gerenciada em `%LOCALAPPDATA%` (ou na pasta do app).
#[cfg(target_os = "windows")]
pub fn preload_libmpv_dll(path: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::System::LibraryLoader::{LoadLibraryW, SetDllDirectoryW};

    if !path.is_file() {
        bail!("Arquivo libmpv-2.dll não encontrado em '{}'", path.display());
    }

    if let Ok(guard) = PRELOADED_DLL_PATH.lock() {
        if guard.as_deref() == Some(path) {
            return Ok(());
        }
    }

    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let mut dir_wide: Vec<u16> = parent.as_os_str().encode_wide().collect();
        dir_wide.push(0);
        if let Err(err) = unsafe { SetDllDirectoryW(PCWSTR::from_raw(dir_wide.as_ptr())) } {
            tracing::warn!(
                dir = %parent.display(),
                error = %err,
                "SetDllDirectoryW retornou erro; seguindo com LoadLibraryW direto."
            );
        }
    }

    let mut path_wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    path_wide.push(0);

    // Intencionalmente NÃO chamamos FreeLibrary: manter a DLL carregada garante que o delay-load
    // do MSVC resolva `libmpv-2.dll` a partir do módulo já carregado no processo.
    let _module = unsafe { LoadLibraryW(PCWSTR::from_raw(path_wide.as_ptr())) }.map_err(|err| {
        anyhow!(
            "falha ao pré-carregar libmpv-2.dll em '{}': {err}",
            path.display()
        )
    })?;

    if let Ok(mut guard) = PRELOADED_DLL_PATH.lock() {
        *guard = Some(path.to_path_buf());
    }

    tracing::info!(path = %path.display(), "libmpv-2.dll pré-carregada com sucesso.");
    Ok(())
}

/// Stub para compilação fora do Windows.
#[cfg(not(target_os = "windows"))]
pub fn preload_libmpv_dll(_path: &Path) -> Result<()> {
    bail!("preload_libmpv_dll só é suportado no Windows")
}

/// Resolve ponteiros de função OpenGL para o `RenderContext` do `libmpv` no Windows:
/// consulta `wglGetProcAddress` (filtrando ponteiros sentinela `0, 1, 2, 3, -1`) e faz
/// fallback para `GetProcAddress` no módulo `opengl32.dll`.
#[cfg(target_os = "windows")]
fn get_gl_proc_address(_ctx: &(), name: &str) -> *mut c_void {
    use std::ffi::CString;
    use std::ptr;
    use windows::core::{s, PCSTR};
    use windows::Win32::Graphics::OpenGL::wglGetProcAddress;
    use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};

    let Ok(c_name) = CString::new(name) else {
        return ptr::null_mut();
    };
    let pcstr = PCSTR::from_raw(c_name.as_ptr() as *const u8);

    if let Some(proc_fn) = unsafe { wglGetProcAddress(pcstr) } {
        let addr = proc_fn as usize;
        if addr != 0 && addr != 1 && addr != 2 && addr != 3 && addr != usize::MAX {
            return addr as *mut c_void;
        }
    }

    if let Ok(gl_module) = unsafe { GetModuleHandleA(s!("opengl32.dll")) } {
        if let Some(proc_fn) = unsafe { GetProcAddress(gl_module, pcstr) } {
            return (proc_fn as usize) as *mut c_void;
        }
    }

    ptr::null_mut()
}

#[cfg(not(target_os = "windows"))]
fn get_gl_proc_address(_ctx: &(), _name: &str) -> *mut c_void {
    std::ptr::null_mut()
}

const PBO_COUNT: usize = 3;

/// Leitor assíncrono OpenGL com 3 PBOs (`GL_PIXEL_PACK_BUFFER`, `GL_STREAM_READ`) em anel.
///
/// Quando o Replay Buffer está desligado, nenhum buffer OpenGL é alocado (custo zero de VRAM e GPU).
/// Quando ligado, dispara `glReadPixels` no PBO `write_idx` e mapeia o PBO `read_idx` (2 frames atrás)
/// para evitar stalls no pipeline da GPU.
#[derive(Default)]
struct AsyncPboReader {
    pbos: [Option<glow::Buffer>; PBO_COUNT],
    pending: [bool; PBO_COUNT],
    pending_timestamps: [Option<Instant>; PBO_COUNT],
    size: (u32, u32),
    write_idx: usize,
}

impl AsyncPboReader {
    fn ensure_pbos(&mut self, gl: &glow::Context, width: u32, height: u32) -> Result<usize> {
        let byte_len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| anyhow!("dimensões do PBO excedem capacidade: {width}x{height}"))?;

        let byte_len_i32 = i32::try_from(byte_len)
            .map_err(|_| anyhow!("tamanho do PBO excede limite i32: {byte_len}"))?;

        if self.size == (width, height) && self.pbos.iter().all(Option::is_some) {
            return Ok(byte_len);
        }

        self.destroy(gl);

        let prev_pack_pbo = unsafe { gl.get_parameter_i32(glow::PIXEL_PACK_BUFFER_BINDING) };
        let mut created: [Option<glow::Buffer>; PBO_COUNT] = [None; PBO_COUNT];

        let init_res: Result<()> = (|| {
            for slot in &mut created {
                let buf = unsafe {
                    gl.create_buffer()
                        .map_err(|err| anyhow!("falha ao criar PBO OpenGL: {err}"))?
                };
                unsafe {
                    gl.bind_buffer(glow::PIXEL_PACK_BUFFER, Some(buf));
                    gl.buffer_data_size(glow::PIXEL_PACK_BUFFER, byte_len_i32, glow::STREAM_READ);
                }
                *slot = Some(buf);
            }
            Ok(())
        })();

        unsafe {
            gl.bind_buffer(glow::PIXEL_PACK_BUFFER, buffer_from_i32(prev_pack_pbo));
        }

        if let Err(err) = init_res {
            for buf in created.into_iter().flatten() {
                unsafe {
                    gl.delete_buffer(buf);
                }
            }
            return Err(err);
        }

        self.pbos = created;
        self.pending = [false; PBO_COUNT];
        self.pending_timestamps = [None; PBO_COUNT];
        self.size = (width, height);
        self.write_idx = 0;

        tracing::debug!(
            width,
            height,
            pbo_count = PBO_COUNT,
            bytes_per_pbo = byte_len,
            "PBOs triplos OpenGL alocados para Replay Buffer."
        );
        Ok(byte_len)
    }

    fn destroy(&mut self, gl: &glow::Context) {
        let mut deleted = 0_usize;
        for slot in &mut self.pbos {
            if let Some(buf) = slot.take() {
                unsafe {
                    gl.delete_buffer(buf);
                }
                deleted += 1;
            }
        }
        self.pending = [false; PBO_COUNT];
        self.pending_timestamps = [None; PBO_COUNT];
        self.size = (0, 0);
        self.write_idx = 0;

        if deleted > 0 {
            tracing::debug!(deleted, "PBOs OpenGL do Replay Buffer liberados da VRAM.");
        }
    }
}

/// Motor de captura e renderização GPU baseado em `libmpv` + OpenGL RenderContext (FBO).
///
/// Mantém estritamente `audio=no` (áudio é gerenciado pela thread WASAPI dedicada) e
/// executa toda conversão de espaço de cor, ajustes de imagem e pós-processamento na GPU.
pub struct MpvEngine {
    render_ctx: Option<RenderContext>,
    mpv: Option<Mpv>,
    gl: Arc<glow::Context>,
    fbo: Option<glow::Framebuffer>,
    texture: Option<glow::Texture>,
    fbo_size: (u32, u32),
    frame_ready: Arc<AtomicBool>,
    has_rendered_frame: bool,
    integer_scaling_active: bool,
    recording_started_at: Option<Instant>,
    recording_path: Option<PathBuf>,
    replay_sink: Option<ReplayFrameSink>,
    pbo_reader: AsyncPboReader,
}

// SAFETY: O `MpvEngine` é protegido por `Mutex` e todos os métodos que tocam OpenGL
// (`new`, `ensure_fbo`, `render_to_fbo_if_needed`, `blit_to_current_framebuffer`, `shutdown`)
// são invocados exclusivamente na thread principal de renderização OpenGL do `eframe`.
unsafe impl Send for MpvEngine {}

impl MpvEngine {
    /// Inicializa `libmpv` em perfil de baixa latência (ADR-05) e cria o `RenderContext` OpenGL.
    ///
    /// Deve ser chamado com o contexto OpenGL ativo na thread atual (UI/render thread do `eframe`).
    pub fn new(
        gl: Arc<glow::Context>,
        on_update: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        let dll_path = resolve_libmpv_path().ok_or_else(|| {
            anyhow!(
                "Biblioteca libmpv-2.dll não encontrada na pasta do executável nem em %LOCALAPPDATA%\\capture-viewer\\runtime\\."
            )
        })?;
        preload_libmpv_dll(&dll_path)?;

        let mut mpv = Mpv::with_initializer(|init| {
            init.set_option("vo", "libmpv")?;
            init.set_option("profile", "low-latency")?;
            init.set_option("untimed", "yes")?;
            init.set_option("cache", "no")?;
            init.set_option("demuxer-readahead-secs", 0.0_f64)?;
            init.set_option("audio", "no")?;
            init.set_option("demuxer-lavf-format", "dshow")?;
            init.set_option("keep-open", "no")?;
            init.set_option("idle", "yes")?;
            // A proporção exata (Auto / 16:9 / 4:3 / Stretch) é controlada pelo FBO e
            // `compute_video_rect`, evitando barras duplicadas dentro do FBO.
            init.set_option("keepaspect", "no")?;
            // Screenshot limpa em PNG sem perdas (F12)
            init.set_option("screenshot-format", "png")?;
            init.set_option("screenshot-png-compression", 1_i64)?;
            init.set_option("screenshot-high-bit-depth", "no")?;
            Ok(())
        })
        .map_err(|err| anyhow!("falha ao inicializar instância libmpv: {err}"))?;

        let event_wakeup = Arc::clone(&on_update);
        mpv.set_wakeup_callback(move || {
            event_wakeup();
        });

        let mut render_ctx = RenderContext::new(
            unsafe { mpv.ctx.as_mut() },
            vec![
                RenderParam::ApiType(RenderParamApiType::OpenGl),
                RenderParam::InitParams(OpenGLInitParams {
                    get_proc_address: get_gl_proc_address,
                    ctx: (),
                }),
            ],
        )
        .map_err(|err| anyhow!("falha ao criar RenderContext OpenGL do libmpv: {err}"))?;

        let frame_ready = Arc::new(AtomicBool::new(false));
        let callback_flag = Arc::clone(&frame_ready);
        render_ctx.set_update_callback(move || {
            callback_flag.store(true, Ordering::Release);
            on_update();
        });

        tracing::info!("MpvEngine inicializado com RenderContext OpenGL (audio=no, low-latency).");

        Ok(Self {
            render_ctx: Some(render_ctx),
            mpv: Some(mpv),
            gl,
            fbo: None,
            texture: None,
            fbo_size: (0, 0),
            frame_ready,
            has_rendered_frame: false,
            integer_scaling_active: false,
            recording_started_at: None,
            recording_path: None,
            replay_sink: None,
            pbo_reader: AsyncPboReader::default(),
        })
    }

    /// Abre um dispositivo de captura DirectShow com os parâmetros de vídeo especificados.
    pub fn open_device(&mut self, cfg: &MpvVideoConfig) -> Result<()> {
        if cfg.device_name.trim().is_empty() {
            bail!("nome de dispositivo DirectShow vazio");
        }
        if cfg.width == 0 || cfg.height == 0 {
            bail!(
                "dimensões de vídeo inválidas: {}x{}",
                cfg.width,
                cfg.height
            );
        }

        let mpv = self
            .mpv
            .as_ref()
            .ok_or_else(|| anyhow!("instância libmpv não inicializada"))?;

        let lavf_opts = build_dshow_lavf_opts(cfg);
        let url = build_dshow_url(&cfg.device_name);

        mpv.set_property("demuxer-lavf-format", "dshow")
            .map_err(|err| anyhow!("falha ao definir demuxer-lavf-format=dshow: {err}"))?;
        mpv.set_property("demuxer-lavf-o", lavf_opts.as_str())
            .map_err(|err| anyhow!("falha ao definir demuxer-lavf-o ({lavf_opts}): {err}"))?;
        mpv.set_property("video-output-levels", cfg.color_range.as_mpv_levels())
            .map_err(|err| anyhow!("falha ao definir video-output-levels: {err}"))?;

        self.has_rendered_frame = false;
        self.frame_ready.store(false, Ordering::Release);

        mpv.command("loadfile", &[url.as_str(), "replace"])
            .map_err(|err| anyhow!("falha ao executar loadfile para '{url}': {err}"))?;

        tracing::info!(
            url = %url,
            lavf_opts = %lavf_opts,
            color_range = ?cfg.color_range,
            "Stream DirectShow solicitado ao libmpv."
        );

        Ok(())
    }

    /// Drena eventos pendentes do `libmpv` de forma não-bloqueante (`timeout = 0.0`).
    pub fn poll_events(&mut self) -> Vec<MpvEventSummary> {
        const MAX_EVENTS_PER_POLL: usize = 64;

        let Some(mpv) = self.mpv.as_mut() else {
            return Vec::new();
        };

        let mut events = Vec::new();

        for _ in 0..MAX_EVENTS_PER_POLL {
            let Some(ev_res) = mpv.wait_event(0.0) else {
                break;
            };

            match ev_res {
                Ok(Event::StartFile) => {
                    events.push(MpvEventSummary::StartFile);
                }
                Ok(Event::FileLoaded | Event::VideoReconfig) => {
                    let (width, height) = read_video_dimensions(mpv);
                    events.push(MpvEventSummary::VideoReady { width, height });
                }
                Ok(Event::EndFile(reason_code)) => {
                    let (reason, is_error) = describe_end_file_reason(reason_code);
                    events.push(MpvEventSummary::EndFile { reason, is_error });
                }
                Ok(Event::Shutdown) => {
                    events.push(MpvEventSummary::EndFile {
                        reason: "Core libmpv encerrado.".to_string(),
                        is_error: false,
                    });
                }
                Ok(_) => {}
                Err(err) => {
                    events.push(MpvEventSummary::EndFile {
                        reason: format!("Falha ao abrir ou reproduzir stream no libmpv: {err}"),
                        is_error: true,
                    });
                }
            }
        }

        events
    }

    /// Interrompe a reprodução/captura atual no `libmpv` mantendo o motor pronto (idle).
    #[allow(dead_code)]
    pub fn stop(&mut self) -> Result<()> {
        let _ = self.stop_recording();

        let mpv = self
            .mpv
            .as_ref()
            .ok_or_else(|| anyhow!("instância libmpv não inicializada"))?;

        mpv.command("stop", &[])
            .map_err(|err| anyhow!("falha ao executar comando stop no libmpv: {err}"))?;
        self.frame_ready.store(false, Ordering::Release);
        self.has_rendered_frame = false;
        tracing::info!("Stream libmpv interrompido.");
        Ok(())
    }

    /// Aplica ajustes de cor e color range em tempo real na GPU sem reiniciar o stream.
    #[allow(dead_code)]
    pub fn set_color_settings(&mut self, settings: &VideoColorSettings) -> Result<()> {
        let mpv = self
            .mpv
            .as_ref()
            .ok_or_else(|| anyhow!("instância libmpv não inicializada"))?;

        let clamped = settings.clamped();
        mpv.set_property("brightness", clamped.brightness)
            .map_err(|err| anyhow!("falha ao definir brightness: {err}"))?;
        mpv.set_property("contrast", clamped.contrast)
            .map_err(|err| anyhow!("falha ao definir contrast: {err}"))?;
        mpv.set_property("saturation", clamped.saturation)
            .map_err(|err| anyhow!("falha ao definir saturation: {err}"))?;
        mpv.set_property("gamma", clamped.gamma)
            .map_err(|err| anyhow!("falha ao definir gamma: {err}"))?;
        mpv.set_property("video-output-levels", clamped.color_range.as_mpv_levels())
            .map_err(|err| anyhow!("falha ao definir video-output-levels: {err}"))?;

        Ok(())
    }

    /// Aplica em tempo real a cadeia de pós-processamento GPU (`FXAA` + preset de shader/upscaling)
    /// sem reiniciar o stream.
    ///
    /// Sempre usa o comando `change-list` do `libmpv` para evitar problemas com caminhos Windows
    /// contendo `:` (ex.: `C:\...`). Quando `anti_aliasing == true`, o `fxaa_antialias.glsl` é
    /// encadeado **antes** do upscaler/nitidez (`FSR 1.0` ou `AMD CAS`) para suavizar serrilhados
    /// na resolução nativa antes de realçar detalhes.
    pub fn set_post_processing(
        &mut self,
        preset: &ShaderPreset,
        anti_aliasing: bool,
    ) -> Result<()> {
        let mpv = self
            .mpv
            .as_ref()
            .ok_or_else(|| anyhow!("instância libmpv não inicializada"))?;

        // Limpa qualquer shader anterior antes de aplicar o novo estado
        mpv.command("change-list", &["glsl-shaders", "clr", ""])
            .map_err(|err| anyhow!("falha ao limpar glsl-shaders: {err}"))?;

        // Mantém escaladores suaves padrão na GPU
        mpv.set_property("scale", "spline36")
            .map_err(|err| anyhow!("falha ao definir scale=spline36: {err}"))?;
        mpv.set_property("cscale", "bilinear")
            .map_err(|err| anyhow!("falha ao definir cscale=bilinear: {err}"))?;
        mpv.set_property("dscale", "mitchell")
            .map_err(|err| anyhow!("falha ao definir dscale=mitchell: {err}"))?;
        self.integer_scaling_active = false;

        let clean_preset = preset.clone().sanitized();
        let mut requested_files: Vec<&str> = Vec::with_capacity(2);
        if anti_aliasing {
            requested_files.push(FXAA_SHADER_FILENAME);
        }
        if let Some(filename) = clean_preset.shader_filename() {
            requested_files.push(filename);
        }

        if requested_files.is_empty() {
            tracing::info!("Pós-processamento GPU aplicado: Desligado.");
            return Ok(());
        }

        let Some(shaders_dir) = resolve_shaders_dir() else {
            tracing::warn!(
                shaders = ?requested_files,
                "Pasta shaders/ não encontrada; mantendo pós-processamento desligado."
            );
            return Ok(());
        };

        let mut applied_paths: Vec<String> = Vec::with_capacity(requested_files.len());
        for filename in requested_files {
            let shader_path = shaders_dir.join(filename);
            if !shader_path.is_file() {
                tracing::warn!(
                    path = %shader_path.display(),
                    "Arquivo de shader GLSL ausente; pulando shader na cadeia GPU."
                );
                continue;
            }
            let normalized_path = shader_path.to_string_lossy().replace('\\', "/");
            mpv.command("change-list", &["glsl-shaders", "append", &normalized_path])
                .map_err(|err| {
                    anyhow!(
                        "falha ao carregar shader GLSL '{}': {err}",
                        shader_path.display()
                    )
                })?;
            applied_paths.push(normalized_path);
        }

        tracing::info!(
            preset = ?clean_preset,
            anti_aliasing,
            shaders = ?applied_paths,
            "Cadeia de shaders GLSL aplicada em tempo real na GPU."
        );
        Ok(())
    }

    /// Aplica recorte de bordas (Crop/Overscan `0.0..=15.0%`) em tempo real na GPU via `video-zoom`.
    pub fn set_overscan_percent(&mut self, pct: f32) -> Result<()> {
        let mpv = self
            .mpv
            .as_ref()
            .ok_or_else(|| anyhow!("instância libmpv não inicializada"))?;

        let zoom = overscan_percent_to_mpv_zoom(pct);
        mpv.set_property("video-zoom", zoom)
            .map_err(|err| anyhow!("falha ao definir video-zoom ({zoom:.4}): {err}"))?;

        tracing::debug!(
            overscan_percent = clamp_overscan_percent(pct),
            video_zoom = zoom,
            "Overscan GPU atualizado."
        );
        Ok(())
    }

    /// Aplica desentrelaçamento em tempo real (`Off`, `Bob`, `Yadif`) sem reiniciar o stream.
    pub fn set_deinterlace(&mut self, mode: DeinterlaceMode) -> Result<()> {
        let mpv = self
            .mpv
            .as_ref()
            .ok_or_else(|| anyhow!("instância libmpv não inicializada"))?;

        // Remove primeiro qualquer filtro `@deint` anterior (ignora erro caso não exista)
        let _ = mpv.command("vf", &["remove", "@deint"]);

        match mode {
            DeinterlaceMode::Off => {
                mpv.set_property("deinterlace", "no")
                    .map_err(|err| anyhow!("falha ao definir deinterlace=no: {err}"))?;
            }
            DeinterlaceMode::Yadif => {
                mpv.set_property("deinterlace", "yes")
                    .map_err(|err| anyhow!("falha ao definir deinterlace=yes: {err}"))?;
            }
            DeinterlaceMode::Bob => {
                mpv.set_property("deinterlace", "no")
                    .map_err(|err| anyhow!("falha ao limpar deinterlace antes de bob: {err}"))?;
                if let Err(err) = mpv.command("vf", &["add", "@deint:lavfi=[yadif=mode=send_field]"])
                {
                    tracing::warn!(
                        error = %err,
                        "Filtro lavfi yadif=mode=send_field indisponível nesta build do libmpv; usando fallback deinterlace=yes."
                    );
                    mpv.set_property("deinterlace", "yes")
                        .map_err(|fb_err| anyhow!("falha no fallback deinterlace=yes: {fb_err}"))?;
                }
            }
        }

        tracing::info!(mode = %mode, "Modo de deinterlacing atualizado em tempo real.");
        Ok(())
    }

    /// Captura screenshot limpa (apenas o frame do vídeo, sem HUD nem overlay) em PNG via `libmpv`.
    pub fn capture_screenshot(&self, output_path: &Path) -> Result<()> {
        let mpv = self
            .mpv
            .as_ref()
            .ok_or_else(|| anyhow!("instância libmpv não inicializada"))?;

        if let Some(parent) = output_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "falha ao criar diretório de screenshots '{}'",
                    parent.display()
                )
            })?;
        }

        let normalized = output_path.to_string_lossy().replace('\\', "/");
        mpv.command("screenshot-to-file", &[&normalized, "video"])
            .map_err(|err| {
                anyhow!(
                    "falha ao capturar screenshot para '{}': {err}",
                    output_path.display()
                )
            })?;

        tracing::info!(path = %output_path.display(), "Screenshot PNG capturada (video-only).");
        Ok(())
    }

    /// Inicia gravação direta do fluxo bruto de vídeo via `stream-record` (.mkv) sem re-encode na CPU.
    ///
    /// Mantém `audio=no` rigorosamente (Regra 3).
    pub fn start_recording(&mut self, output_path: &Path) -> Result<()> {
        if self.is_recording() {
            bail!("uma gravação já está em andamento");
        }

        let mpv = self
            .mpv
            .as_ref()
            .ok_or_else(|| anyhow!("instância libmpv não inicializada"))?;

        if let Some(parent) = output_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "falha ao criar diretório de gravações '{}'",
                    parent.display()
                )
            })?;
        }

        let normalized = output_path.to_string_lossy().replace('\\', "/");
        mpv.set_property("stream-record", normalized.as_str())
            .map_err(|err| {
                anyhow!(
                    "falha ao iniciar gravação direta (stream-record) em '{}': {err}",
                    output_path.display()
                )
            })?;

        self.recording_started_at = Some(Instant::now());
        self.recording_path = Some(output_path.to_path_buf());
        tracing::info!(path = %output_path.display(), "Gravação direta (stream-record) iniciada.");
        Ok(())
    }

    /// Encerra a gravação `stream-record` ativa, finalizando o contêiner `.mkv` em disco.
    pub fn stop_recording(&mut self) -> Result<Option<PathBuf>> {
        let was_recording = self.recording_started_at.take().is_some();
        let saved_path = self.recording_path.take();

        if !was_recording && saved_path.is_none() {
            return Ok(None);
        }

        if let Some(mpv) = self.mpv.as_ref() {
            mpv.set_property("stream-record", "")
                .map_err(|err| anyhow!("falha ao encerrar stream-record no libmpv: {err}"))?;
        }

        if let Some(path) = &saved_path {
            tracing::info!(path = %path.display(), "Gravação direta (stream-record) finalizada.");
        }
        Ok(saved_path)
    }

    /// Indica se uma gravação `stream-record` está em andamento.
    pub fn is_recording(&self) -> bool {
        self.recording_started_at.is_some()
    }

    /// Lê snapshot de telemetria de vídeo de forma segura (zero `unwrap()`).
    pub fn read_telemetry(&self) -> VideoTelemetrySnapshot {
        let is_recording = self.is_recording();
        let recording_elapsed_secs = self.recording_started_at.map(|t| t.elapsed().as_secs());

        let Some(mpv) = self.mpv.as_ref() else {
            return VideoTelemetrySnapshot {
                is_recording,
                recording_elapsed_secs,
                ..Default::default()
            };
        };

        let estimated_fps = mpv
            .get_property::<f64>("estimated-vf-fps")
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(0.0);
        let container_fps = mpv
            .get_property::<f64>("container-fps")
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(0.0);
        let (width, height) = read_video_dimensions(mpv);
        let pixel_format = mpv
            .get_property::<String>("video-params/pixelformat")
            .unwrap_or_default();
        let vo_drops = mpv.get_property::<i64>("frame-drop-count").unwrap_or(0).max(0);
        let dec_drops = mpv
            .get_property::<i64>("decoder-frame-drop-count")
            .unwrap_or(0)
            .max(0);

        VideoTelemetrySnapshot {
            estimated_fps,
            container_fps,
            width,
            height,
            pixel_format,
            dropped_frames: vo_drops.saturating_add(dec_drops),
            is_recording,
            recording_elapsed_secs,
        }
    }

    /// Garante a existência da textura `RGBA8` e do FBO OpenGL nas dimensões solicitadas.
    ///
    /// Ignora dimensões `0x0` e evita realocações quando o tamanho não mudou.
    pub fn ensure_fbo(&mut self, width: u32, height: u32) -> Result<()> {
        if width == 0 || height == 0 {
            return Ok(());
        }
        if self.fbo.is_some() && self.texture.is_some() && self.fbo_size == (width, height) {
            return Ok(());
        }

        let width_i32 = i32::try_from(width)
            .map_err(|_| anyhow!("largura de FBO excede limite i32: {width}"))?;
        let height_i32 = i32::try_from(height)
            .map_err(|_| anyhow!("altura de FBO excede limite i32: {height}"))?;

        let prev_draw_fbo = unsafe { self.gl.get_parameter_i32(glow::DRAW_FRAMEBUFFER_BINDING) };
        let prev_read_fbo = unsafe { self.gl.get_parameter_i32(glow::READ_FRAMEBUFFER_BINDING) };
        let prev_tex = unsafe { self.gl.get_parameter_i32(glow::TEXTURE_BINDING_2D) };

        self.destroy_gl_resources();

        let create_result = unsafe {
            let texture = self
                .gl
                .create_texture()
                .map_err(|err| anyhow!("falha ao criar textura OpenGL RGBA8: {err}"))?;

            self.gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            self.gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::LINEAR as i32,
            );
            self.gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MAG_FILTER,
                glow::LINEAR as i32,
            );
            self.gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_S,
                glow::CLAMP_TO_EDGE as i32,
            );
            self.gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_T,
                glow::CLAMP_TO_EDGE as i32,
            );
            self.gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                width_i32,
                height_i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                None,
            );

            let fbo = match self.gl.create_framebuffer() {
                Ok(fbo) => fbo,
                Err(err) => {
                    self.gl.delete_texture(texture);
                    return Err(anyhow!("falha ao criar FBO OpenGL: {err}"));
                }
            };

            self.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            self.gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(texture),
                0,
            );

            let status = self.gl.check_framebuffer_status(glow::FRAMEBUFFER);
            if status != glow::FRAMEBUFFER_COMPLETE {
                self.gl.delete_framebuffer(fbo);
                self.gl.delete_texture(texture);
                Err(anyhow!(
                    "FBO OpenGL incompleto para {width}x{height} (status=0x{status:X})"
                ))
            } else {
                Ok((fbo, texture))
            }
        };

        restore_gl_bindings(&self.gl, prev_draw_fbo, prev_read_fbo, prev_tex);

        let (fbo, texture) = create_result?;
        self.fbo = Some(fbo);
        self.texture = Some(texture);
        self.fbo_size = (width, height);

        tracing::debug!(width, height, "FBO OpenGL RGBA8 alocado para libmpv.");
        Ok(())
    }

    /// Renderiza um novo quadro do `libmpv` no FBO compartilhado quando sinalizado ou redimensionado.
    ///
    /// Salva e restaura `GL_DRAW_FRAMEBUFFER_BINDING`, `GL_READ_FRAMEBUFFER_BINDING` e
    /// `GL_SCISSOR_TEST` para não corromper o estado OpenGL do `eframe`.
    pub fn render_to_fbo_if_needed(&mut self, width: u32, height: u32) -> Result<bool> {
        if width == 0 || height == 0 {
            return Ok(false);
        }

        let needs_resize =
            self.fbo.is_none() || self.texture.is_none() || self.fbo_size != (width, height);
        let signaled = self.frame_ready.swap(false, Ordering::AcqRel);

        let has_new_frame = if signaled {
            let render_ctx = self
                .render_ctx
                .as_ref()
                .ok_or_else(|| anyhow!("RenderContext OpenGL do libmpv não inicializado"))?;
            match render_ctx.update() {
                Ok(flags) => (flags & mpv_render_update::Frame) != 0,
                Err(err) => {
                    tracing::debug!(error = %err, "RenderContext::update retornou erro transitório.");
                    false
                }
            }
        } else {
            false
        };

        // Se ainda não existe nenhum quadro pronto nem novo frame sinalizado, evita
        // desenhar um FBO vazio antes do primeiro quadro decodificado chegar.
        if !has_new_frame && !(needs_resize && self.has_rendered_frame) {
            return Ok(false);
        }

        self.ensure_fbo(width, height)?;

        let Some(fbo) = self.fbo else {
            return Ok(false);
        };
        let render_ctx = self
            .render_ctx
            .as_ref()
            .ok_or_else(|| anyhow!("RenderContext OpenGL do libmpv não inicializado"))?;

        let width_i32 = i32::try_from(width)
            .map_err(|_| anyhow!("largura de renderização excede limite i32: {width}"))?;
        let height_i32 = i32::try_from(height)
            .map_err(|_| anyhow!("altura de renderização excede limite i32: {height}"))?;
        let fbo_id = i32::try_from(fbo.0.get())
            .map_err(|_| anyhow!("ID de FBO OpenGL excede limite i32"))?;

        let prev_draw_fbo = unsafe { self.gl.get_parameter_i32(glow::DRAW_FRAMEBUFFER_BINDING) };
        let prev_read_fbo = unsafe { self.gl.get_parameter_i32(glow::READ_FRAMEBUFFER_BINDING) };
        let scissor_was_enabled = unsafe { self.gl.is_enabled(glow::SCISSOR_TEST) };

        // flip_y = true: grava o FBO em orientação OpenGL bottom-up (y=0 embaixo, y=h em cima),
        // permitindo `glBlitFramebuffer` direto 1:1 para o backbuffer OpenGL do `eframe`
        // sem inversão vertical.
        let render_res = render_ctx.render::<()>(fbo_id, width_i32, height_i32, true);

        unsafe {
            self.gl
                .bind_framebuffer(glow::DRAW_FRAMEBUFFER, fbo_from_i32(prev_draw_fbo));
            self.gl
                .bind_framebuffer(glow::READ_FRAMEBUFFER, fbo_from_i32(prev_read_fbo));
            if scissor_was_enabled {
                self.gl.enable(glow::SCISSOR_TEST);
            } else {
                self.gl.disable(glow::SCISSOR_TEST);
            }
        }

        render_res.map_err(|err| anyhow!("falha ao renderizar quadro do libmpv no FBO: {err}"))?;
        self.has_rendered_frame = true;
        Ok(true)
    }

    /// Faz blit (`glBlitFramebuffer` com `GL_LINEAR`) do FBO interno do `MpvEngine` para o
    /// framebuffer atualmente ativo (`GL_DRAW_FRAMEBUFFER_BINDING`) no retângulo em pixels físicos
    /// OpenGL (`dst_y` medido a partir da borda inferior da janela).
    ///
    /// Salva e restaura `GL_DRAW_FRAMEBUFFER_BINDING`, `GL_READ_FRAMEBUFFER_BINDING` e
    /// `GL_SCISSOR_TEST` para preservar integralmente o estado OpenGL do `egui`.
    pub fn blit_to_current_framebuffer(
        &self,
        dst_x: i32,
        dst_y: i32,
        dst_w: i32,
        dst_h: i32,
    ) -> Result<()> {
        if !self.has_rendered_frame || dst_w <= 0 || dst_h <= 0 {
            return Ok(());
        }
        let Some(src_fbo) = self.fbo else {
            return Ok(());
        };
        let (src_w, src_h) = self.fbo_size;
        if src_w == 0 || src_h == 0 {
            return Ok(());
        }

        let src_w_i32 = i32::try_from(src_w)
            .map_err(|_| anyhow!("largura de FBO excede limite i32: {src_w}"))?;
        let src_h_i32 = i32::try_from(src_h)
            .map_err(|_| anyhow!("altura de FBO excede limite i32: {src_h}"))?;

        let prev_draw_fbo = unsafe { self.gl.get_parameter_i32(glow::DRAW_FRAMEBUFFER_BINDING) };
        let prev_read_fbo = unsafe { self.gl.get_parameter_i32(glow::READ_FRAMEBUFFER_BINDING) };
        let scissor_was_enabled = unsafe { self.gl.is_enabled(glow::SCISSOR_TEST) };

        unsafe {
            if scissor_was_enabled {
                self.gl.disable(glow::SCISSOR_TEST);
            }

            self.gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(src_fbo));
            self.gl
                .bind_framebuffer(glow::DRAW_FRAMEBUFFER, fbo_from_i32(prev_draw_fbo));

            let blit_filter = if self.integer_scaling_active {
                glow::NEAREST
            } else {
                glow::LINEAR
            };

            self.gl.blit_framebuffer(
                0,
                0,
                src_w_i32,
                src_h_i32,
                dst_x,
                dst_y,
                dst_x.saturating_add(dst_w),
                dst_y.saturating_add(dst_h),
                glow::COLOR_BUFFER_BIT,
                blit_filter,
            );

            self.gl
                .bind_framebuffer(glow::READ_FRAMEBUFFER, fbo_from_i32(prev_read_fbo));
            self.gl
                .bind_framebuffer(glow::DRAW_FRAMEBUFFER, fbo_from_i32(prev_draw_fbo));
            if scissor_was_enabled {
                self.gl.enable(glow::SCISSOR_TEST);
            }
        }

        Ok(())
    }

    /// Acopla ou desacopla o sink de frames BGRA8 do Replay Buffer.
    ///
    /// Ao passar `None`, libera imediatamente quaisquer PBOs OpenGL alocados na VRAM (custo zero).
    #[allow(dead_code)]
    pub fn set_replay_sink(&mut self, sink: Option<ReplayFrameSink>) {
        self.replay_sink = sink;
        if self.replay_sink.is_none() {
            self.pbo_reader.destroy(&self.gl);
        }
    }

    /// Dispara leitura assíncrona via OpenGL PBO triplo (`BGRA8`) e envia o quadro concluído
    /// (2 frames atrás) ao `ReplayFrameSink` sem bloquear a GPU nem a UI thread.
    ///
    /// Quando o Replay Buffer está desligado (`replay_sink.is_none()`), retorna imediatamente
    /// com custo zero (sem chamadas OpenGL e sem alocação de PBOs).
    pub fn capture_replay_frame_if_enabled(&mut self) {
        let Some(sink) = self.replay_sink.as_mut() else {
            return;
        };
        if !self.has_rendered_frame {
            return;
        }
        let Some(fbo) = self.fbo else {
            return;
        };
        let (w, h) = self.fbo_size;
        if w == 0 || h == 0 {
            return;
        }

        let now = Instant::now();
        if !sink.should_capture_at(now) {
            return;
        }

        let Ok(w_i32) = i32::try_from(w) else {
            return;
        };
        let Ok(h_i32) = i32::try_from(h) else {
            return;
        };

        let byte_len = match self.pbo_reader.ensure_pbos(&self.gl, w, h) {
            Ok(len) => len,
            Err(err) => {
                tracing::warn!(
                    error = %format!("{err:#}"),
                    "Falha ao alocar PBOs OpenGL para Replay Buffer; pulando quadro."
                );
                return;
            }
        };

        let Ok(byte_len_i32) = i32::try_from(byte_len) else {
            return;
        };

        let write_idx = self.pbo_reader.write_idx;
        let read_idx = (write_idx + 1) % PBO_COUNT;
        let Some(write_pbo) = self.pbo_reader.pbos[write_idx] else {
            return;
        };

        // Salva estado OpenGL para preservar integralmente o pipeline do eframe/egui
        let prev_read_fbo = unsafe { self.gl.get_parameter_i32(glow::READ_FRAMEBUFFER_BINDING) };
        let prev_pack_pbo = unsafe { self.gl.get_parameter_i32(glow::PIXEL_PACK_BUFFER_BINDING) };
        let prev_pack_align = unsafe { self.gl.get_parameter_i32(glow::PACK_ALIGNMENT) };

        unsafe {
            self.gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(fbo));
            self.gl.pixel_store_i32(glow::PACK_ALIGNMENT, 4);

            // 1. Dispara DMA assíncrona do FBO atual para o PBO `write_idx`
            self.gl
                .bind_buffer(glow::PIXEL_PACK_BUFFER, Some(write_pbo));
            self.gl.read_pixels(
                0,
                0,
                w_i32,
                h_i32,
                glow::BGRA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::BufferOffset(0),
            );
        }

        self.pbo_reader.pending[write_idx] = true;
        self.pbo_reader.pending_timestamps[write_idx] = Some(now);
        sink.mark_capture_scheduled(now);

        // 2. Mapeia e lê o PBO mais antigo já concluído (`read_idx`, 2 frames atrás)
        if self.pbo_reader.pending[read_idx] {
            if let Some(read_pbo) = self.pbo_reader.pbos[read_idx] {
                let frame_ts = self.pbo_reader.pending_timestamps[read_idx].unwrap_or(now);

                let mapped_ptr = unsafe {
                    self.gl.bind_buffer(glow::PIXEL_PACK_BUFFER, Some(read_pbo));
                    self.gl.map_buffer_range(
                        glow::PIXEL_PACK_BUFFER,
                        0,
                        byte_len_i32,
                        glow::MAP_READ_BIT,
                    )
                };

                if !mapped_ptr.is_null() {
                    let mut pixels = sink.acquire_buffer(byte_len);
                    unsafe {
                        std::ptr::copy_nonoverlapping(mapped_ptr, pixels.as_mut_ptr(), byte_len);
                        self.gl.unmap_buffer(glow::PIXEL_PACK_BUFFER);
                    }
                    let _ = sink.try_submit(ReplayVideoFrame {
                        width: w,
                        height: h,
                        timestamp: frame_ts,
                        bgra_pixels: pixels,
                    });
                }
            }
            self.pbo_reader.pending[read_idx] = false;
            self.pbo_reader.pending_timestamps[read_idx] = None;
        }

        // Restaura integralmente o estado OpenGL anterior
        unsafe {
            self.gl
                .pixel_store_i32(glow::PACK_ALIGNMENT, prev_pack_align);
            self.gl
                .bind_buffer(glow::PIXEL_PACK_BUFFER, buffer_from_i32(prev_pack_pbo));
            self.gl
                .bind_framebuffer(glow::READ_FRAMEBUFFER, fbo_from_i32(prev_read_fbo));
        }

        self.pbo_reader.write_idx = (write_idx + 1) % PBO_COUNT;
    }

    /// Indica se ao menos um frame já foi renderizado no FBO desde a abertura do stream atual.
    pub fn has_rendered_frame(&self) -> bool {
        self.has_rendered_frame
    }

    /// Retorna o handle da textura OpenGL RGBA8 associada ao FBO atual.
    #[allow(dead_code)]
    pub fn texture(&self) -> Option<glow::Texture> {
        self.texture
    }

    /// Retorna as dimensões atuais `(width, height)` do FBO alocado.
    #[allow(dead_code)]
    pub fn fbo_size(&self) -> (u32, u32) {
        self.fbo_size
    }

    /// Destrói explicitamente `RenderContext`, `Mpv` e recursos OpenGL enquanto o contexto GL
    /// ainda está ativo (chamado em `eframe::App::on_exit` e no `Drop`). Operação idempotente.
    pub fn shutdown(&mut self) {
        // Garante que qualquer gravação stream-record ativa finalize o contêiner .mkv antes de encerrar.
        if let Err(err) = self.stop_recording() {
            tracing::warn!(
                error = %format!("{err:#}"),
                "Falha ao finalizar stream-record durante shutdown do MpvEngine."
            );
        }

        // Ordem obrigatória de destruição:
        // 1. PBOs do Replay Buffer (enquanto o contexto GL ainda está ativo)
        // 2. RenderContext (libera recursos OpenGL do libmpv enquanto o contexto GL existe)
        // 3. Mpv (encerra core e demuxer)
        // 4. FBO e textura OpenGL alocados no glow::Context
        self.replay_sink = None;
        self.pbo_reader.destroy(&self.gl);
        drop(self.render_ctx.take());
        drop(self.mpv.take());
        self.destroy_gl_resources();
        self.has_rendered_frame = false;
        self.frame_ready.store(false, Ordering::Release);
    }

    fn destroy_gl_resources(&mut self) {
        if let Some(fbo) = self.fbo.take() {
            unsafe {
                self.gl.delete_framebuffer(fbo);
            }
        }
        if let Some(texture) = self.texture.take() {
            unsafe {
                self.gl.delete_texture(texture);
            }
        }
        self.fbo_size = (0, 0);
    }
}

impl Drop for MpvEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn read_video_dimensions(mpv: &Mpv) -> (u32, u32) {
    let w = mpv
        .get_property::<i64>("video-params/w")
        .or_else(|_| mpv.get_property::<i64>("width"))
        .ok()
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    let h = mpv
        .get_property::<i64>("video-params/h")
        .or_else(|_| mpv.get_property::<i64>("height"))
        .ok()
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    (w, h)
}

fn describe_end_file_reason(reason: libmpv2::EndFileReason) -> (String, bool) {
    match reason {
        mpv_end_file_reason::Eof => (
            "Sinal interrompido (EOF / dispositivo desconectado).".to_string(),
            true,
        ),
        mpv_end_file_reason::Stop => ("Stream parado.".to_string(), false),
        mpv_end_file_reason::Quit => ("Player encerrado.".to_string(), false),
        mpv_end_file_reason::Error => (
            "Erro ao abrir ou decodificar o sinal da placa de captura.".to_string(),
            true,
        ),
        mpv_end_file_reason::Redirect => ("Stream redirecionado.".to_string(), false),
        other => (format!("Stream encerrado (código {other})."), false),
    }
}

fn fbo_from_i32(id: i32) -> Option<glow::Framebuffer> {
    u32::try_from(id)
        .ok()
        .and_then(NonZeroU32::new)
        .map(glow::NativeFramebuffer)
}

fn buffer_from_i32(id: i32) -> Option<glow::Buffer> {
    u32::try_from(id)
        .ok()
        .and_then(NonZeroU32::new)
        .map(glow::NativeBuffer)
}

fn restore_gl_bindings(
    gl: &glow::Context,
    prev_draw_fbo: i32,
    prev_read_fbo: i32,
    prev_tex: i32,
) {
    let prev_tex_handle = u32::try_from(prev_tex)
        .ok()
        .and_then(NonZeroU32::new)
        .map(glow::NativeTexture);

    unsafe {
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, fbo_from_i32(prev_draw_fbo));
        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, fbo_from_i32(prev_read_fbo));
        gl.bind_texture(glow::TEXTURE_2D, prev_tex_handle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_rect_approx(actual: (f32, f32, f32, f32), expected: (f32, f32, f32, f32)) {
        let eps = 0.01;
        assert!(
            (actual.0 - expected.0).abs() < eps
                && (actual.1 - expected.1).abs() < eps
                && (actual.2 - expected.2).abs() < eps
                && (actual.3 - expected.3).abs() < eps,
            "esperado {expected:?}, obtido {actual:?}"
        );
    }

    #[test]
    fn compute_video_rect_handles_all_aspect_ratio_modes() {
        // Letterbox: janela 4:3 (1280x960) exibindo vídeo 16:9 (1920x1080) -> barras superior/inferior
        assert_rect_approx(
            compute_video_rect(1280.0, 960.0, 1920, 1080, AspectRatio::Auto),
            (0.0, 120.0, 1280.0, 720.0),
        );

        // Pillarbox: janela ultrawide (2560x1080) exibindo vídeo 16:9 (1920x1080) -> barras laterais
        assert_rect_approx(
            compute_video_rect(2560.0, 1080.0, 1920, 1080, AspectRatio::Auto),
            (320.0, 0.0, 1920.0, 1080.0),
        );

        // Forçar 16:9 mesmo com vídeo 4:3 (640x480) em janela 1280x960
        assert_rect_approx(
            compute_video_rect(1280.0, 960.0, 640, 480, AspectRatio::Ratio16x9),
            (0.0, 120.0, 1280.0, 720.0),
        );

        // Forçar 4:3 em janela 16:9 (1920x1080) -> pillarbox centralizado 1440x1080
        assert_rect_approx(
            compute_video_rect(1920.0, 1080.0, 1920, 1080, AspectRatio::Ratio4x3),
            (240.0, 0.0, 1440.0, 1080.0),
        );

        // Stretch: ocupa 100% da janela sem barras
        assert_rect_approx(
            compute_video_rect(2560.0, 1080.0, 640, 480, AspectRatio::Stretch),
            (0.0, 0.0, 2560.0, 1080.0),
        );
    }

    #[test]
    fn compute_video_rect_handles_zero_dimensions_safely() {
        assert_eq!(
            compute_video_rect(0.0, 720.0, 1920, 1080, AspectRatio::Auto),
            (0.0, 0.0, 0.0, 0.0)
        );
        assert_eq!(
            compute_video_rect(1280.0, 0.0, 1920, 1080, AspectRatio::Ratio16x9),
            (0.0, 0.0, 0.0, 0.0)
        );
        assert_eq!(
            compute_video_rect(0.0, 0.0, 0, 0, AspectRatio::Stretch),
            (0.0, 0.0, 0.0, 0.0)
        );
        // Vídeo ainda sem dimensões reportadas em modo Auto cai para o canvas completo sem NaN
        assert_rect_approx(
            compute_video_rect(1280.0, 720.0, 0, 0, AspectRatio::Auto),
            (0.0, 0.0, 1280.0, 720.0),
        );
    }

    #[test]
    fn aspect_ratio_cycles_in_expected_order() {
        assert_eq!(AspectRatio::Auto.next(), AspectRatio::Ratio16x9);
        assert_eq!(AspectRatio::Ratio16x9.next(), AspectRatio::Ratio4x3);
        assert_eq!(AspectRatio::Ratio4x3.next(), AspectRatio::Stretch);
        assert_eq!(AspectRatio::Stretch.next(), AspectRatio::Auto);
    }

    #[test]
    fn builds_dshow_url_for_friendly_and_alt_names() {
        assert_eq!(build_dshow_url("USB Video"), "av://dshow:video=USB Video");

        let alt = r"@device_pnp_\\?\usb#vid_534d&pid_2109&mi_00#7&1234&0&0000#{65e8773d-8f56-11d0-a3b9-00a0c9223196}\global";
        assert_eq!(build_dshow_url(alt), format!("av://dshow:video={alt}"));
    }

    #[test]
    fn builds_dshow_lavf_opts_for_nv12_yuy2_and_mjpeg() {
        let nv12 = MpvVideoConfig {
            device_name: "Capture".to_string(),
            width: 1920,
            height: 1080,
            fps: 60.0,
            pixel_format: PixelFormat::Nv12,
            color_range: ColorRange::Full,
        };
        assert_eq!(
            build_dshow_lavf_opts(&nv12),
            "video_size=1920x1080,framerate=60,pixel_format=nv12,rtbufsize=64M"
        );

        let yuy2 = MpvVideoConfig {
            device_name: "Capture".to_string(),
            width: 1920,
            height: 1080,
            fps: 59.94,
            pixel_format: PixelFormat::Yuy2,
            color_range: ColorRange::Auto,
        };
        assert_eq!(
            build_dshow_lavf_opts(&yuy2),
            "video_size=1920x1080,framerate=59.94,pixel_format=yuyv422,rtbufsize=64M"
        );

        let mjpeg = MpvVideoConfig {
            device_name: "Capture".to_string(),
            width: 1920,
            height: 1080,
            fps: 60.0,
            pixel_format: PixelFormat::Mjpeg,
            color_range: ColorRange::Limited,
        };
        let mjpeg_opts = build_dshow_lavf_opts(&mjpeg);
        assert_eq!(
            mjpeg_opts,
            "video_size=1920x1080,framerate=60,vcodec=mjpeg,rtbufsize=64M"
        );
        assert!(!mjpeg_opts.contains("pixel_format=mjpeg"));
    }

    #[test]
    fn clamps_video_color_settings_to_valid_range() {
        let raw = VideoColorSettings {
            brightness: -250,
            contrast: 180,
            saturation: 42,
            gamma: -100,
            color_range: ColorRange::Full,
        };
        let clamped = raw.clamped();
        assert_eq!(clamped.brightness, -100);
        assert_eq!(clamped.contrast, 100);
        assert_eq!(clamped.saturation, 42);
        assert_eq!(clamped.gamma, -100);
        assert_eq!(clamped.color_range, ColorRange::Full);
        assert_eq!(clamped.color_range.as_mpv_levels(), "full");
        assert_eq!(ColorRange::Auto.as_mpv_levels(), "auto");
        assert_eq!(ColorRange::Limited.as_mpv_levels(), "limited");
    }

    #[test]
    fn video_config_prefers_dshow_alt_name_with_friendly_fallback() {
        let cap = VideoCapability {
            width: 1920,
            height: 1080,
            min_fps: 30.0,
            max_fps: 60.0,
            default_fps: 60.0,
            pixel_format: PixelFormat::Nv12,
        };

        let with_alt = VideoDeviceInfo {
            friendly_name: "USB Video".to_string(),
            device_path: None,
            dshow_alt_name: Some("@device_pnp_test".to_string()),
            capabilities: vec![cap.clone()],
        };
        let cfg_alt = MpvVideoConfig::from_device_and_capability(&with_alt, &cap, ColorRange::Auto);
        assert_eq!(cfg_alt.device_name, "@device_pnp_test");

        let without_alt = VideoDeviceInfo {
            friendly_name: "USB Video".to_string(),
            device_path: None,
            dshow_alt_name: None,
            capabilities: vec![cap.clone()],
        };
        let cfg_friendly =
            MpvVideoConfig::from_device_and_capability(&without_alt, &cap, ColorRange::Full);
        assert_eq!(cfg_friendly.device_name, "USB Video");
    }

    #[test]
    fn overscan_percent_converts_to_expected_mpv_zoom_with_clamping() {
        assert!((overscan_percent_to_mpv_zoom(0.0) - 0.0).abs() < 1e-9);
        assert!((overscan_percent_to_mpv_zoom(-5.0) - 0.0).abs() < 1e-9);
        assert!((overscan_percent_to_mpv_zoom(f32::NAN) - 0.0).abs() < 1e-9);

        let expected_5 = (1.0_f64 / 0.9_f64).log2();
        assert!(
            (overscan_percent_to_mpv_zoom(5.0) - expected_5).abs() < 1e-6,
            "5% deve corresponder a log2(1/0.9)"
        );

        let expected_15 = (1.0_f64 / 0.7_f64).log2();
        assert!((overscan_percent_to_mpv_zoom(15.0) - expected_15).abs() < 1e-6);
        // Acima de 15% é clampado em 15%
        assert!((overscan_percent_to_mpv_zoom(30.0) - expected_15).abs() < 1e-6);
    }

    #[test]
    fn compute_video_rect_ex_supports_integer_scaling_without_subpixel_distortion() {
        // 640x480 em tela 1920x1080 -> fator inteiro 2x = 1280x960 centralizado em (320, 60)
        assert_rect_approx(
            compute_video_rect_ex(1920.0, 1080.0, 640, 480, AspectRatio::Auto, true),
            (320.0, 60.0, 1280.0, 960.0),
        );

        // 320x240 em tela 1920x1080 -> fator inteiro 4x = 1280x960 centralizado em (320, 60)
        assert_rect_approx(
            compute_video_rect_ex(1920.0, 1080.0, 320, 240, AspectRatio::Ratio4x3, true),
            (320.0, 60.0, 1280.0, 960.0),
        );

        // Quando o vídeo não cabe em 1x (1920x1080 em janela 1280x720), faz fallback limpo para letterbox/fit
        assert_rect_approx(
            compute_video_rect_ex(1280.0, 720.0, 1920, 1080, AspectRatio::Auto, true),
            (0.0, 0.0, 1280.0, 720.0),
        );

        // Em modo Stretch, integer scaling é ignorado e ocupa 100% do canvas
        assert_rect_approx(
            compute_video_rect_ex(1920.0, 1080.0, 640, 480, AspectRatio::Stretch, true),
            (0.0, 0.0, 1920.0, 1080.0),
        );
    }

    #[test]
    fn media_filenames_and_dirs_are_windows_safe() {
        let dt = LocalDateTime {
            year: 2026,
            month: 11,
            day: 30,
            hour: 9,
            minute: 5,
            second: 7,
        };
        let shot = format_screenshot_filename(dt);
        let rec = format_recording_filename(dt);

        assert_eq!(shot, "capture_20261130_090507.png");
        assert_eq!(rec, "record_20261130_090507.mkv");

        let invalid_chars = ['<', '>', ':', '"', '/', '\\', '|', '?', '*'];
        for name in [&shot, &rec] {
            assert!(
                !name.chars().any(|c| invalid_chars.contains(&c)),
                "nome '{name}' não pode conter caracteres inválidos no Windows"
            );
        }

        let user = Path::new(r"C:\Users\Player");
        let exe = Path::new(r"C:\Apps\CaptureViewer");
        assert_eq!(
            resolve_media_dir_with(Some(" D:\\Shots "), Some(user), "Pictures", Some(exe), "captures"),
            PathBuf::from("D:\\Shots")
        );
        assert_eq!(
            resolve_media_dir_with(None, Some(user), "Pictures", Some(exe), "captures"),
            PathBuf::from(r"C:\Users\Player\Pictures\CaptureViewer")
        );
        assert_eq!(
            resolve_media_dir_with(None, None, "Videos", Some(exe), "recordings"),
            PathBuf::from(r"C:\Apps\CaptureViewer\recordings")
        );
    }
}
