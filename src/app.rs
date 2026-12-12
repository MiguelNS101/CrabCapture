use crate::audio::devices::{
    enumerate_audio_devices_preserving, suggest_audio_input_for_video, AudioDeviceInfo,
    AudioDeviceInventory,
};
use crate::audio::passthrough::{
    clamp_buffer_ms, clamp_delay_offset_ms, clamp_volume, effective_target_ms, AudioEngine,
    AudioPassthroughConfig, AudioStatus, AudioTelemetrySnapshot,
};
use crate::capture::device_enum::{
    enumerate_video_devices_preserving, PixelFormat, VideoCapability, VideoDeviceInfo,
};
use crate::capture::mpv_engine::{
    compute_video_rect_ex, ensure_builtin_shaders_extracted, list_custom_shaders,
    next_recording_path, next_screenshot_path, preferred_dshow_device_name, preload_libmpv_dll,
    resolve_libmpv_path_and_origin, AspectRatio, ColorRange, MpvEngine, MpvEventSummary,
    MpvVideoConfig, VideoTelemetrySnapshot,
};
use crate::config::schema::{
    clamp_overscan_percent, AppConfig, ColorConfig, ConsoleProfile, DisplayMode, ProfileDiff,
};
use crate::config::storage::{save_config_atomic, ConfigMode, ConfigSaver};
use crate::platform::runtime_bootstrap::{
    is_dll_update_needed, LibmpvOrigin, RuntimeDownloadEvent, RuntimeDownloader,
};
use crate::platform::updater::{
    apply_update_async, check_for_update_async, ReleaseInfo, UpdateApplyEvent, UpdateCheckResult,
};
use crate::platform::usb_monitor::{ReconnectController, UsbChangeEvent, UsbMonitor};
use crate::platform::wakelock::WakeLock;
use crate::platform::{current_monitor_rect_logical, MonitorRect};
use crate::replay::engine::{ReplayEngine, ReplayStatus};
use crate::replay::stitcher::{
    next_clip_path, resolve_clips_dir, stitch_segments_to_mp4, ClipSaveSummary,
};
use crate::ui::brand::{load_brand_texture, APP_NAME};
use crate::ui::hud::{render_hud, HudState};
use crate::ui::settings_drawer::{
    render_settings_drawer, SettingsDrawerState, SettingsDrawerUiState, UpdateUiStatus,
};
use crate::ui::telemetry::{
    format_rec_duration, render_fps_counter, render_recording_badge, render_replay_badge,
    render_telemetry_hud, TelemetryHudInput, ToastState,
};
use crate::ui::theme::{
    apply_theme, draw_keycap, install_initial_theme, keycap_button, system_is_dark,
    KeycapButtonTone, UiPalette, RADIUS_CONTROL, RADIUS_PANEL,
};
use crate::ui::{UiAction, OVERLAY_ANIMATION_SECS};
use eframe::egui;
use eframe::glow::{self, HasContext};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BASE_WINDOW_TITLE: &str = APP_NAME;
const VOLUME_STEP: f32 = 0.05;
const DELAY_NUDGE_STEP_MS: i32 = 10;
const OVERSCAN_SCROLL_STEP: f32 = 0.5;
const CURSOR_AUTO_HIDE_DELAY: Duration = Duration::from_secs(2);
const TELEMETRY_POLL_INTERVAL: Duration = Duration::from_millis(250);
const REPLAY_STATUS_POLL_INTERVAL: Duration = Duration::from_millis(500);
const REPLAY_CONFIG_RESTART_DEBOUNCE: Duration = Duration::from_millis(400);
const STARTUP_UPDATE_CHECK_DELAY: Duration = Duration::from_secs(2);

/// Overrides opcionais fornecidos via CLI (sempre têm precedência sobre o `config.json` na sessão).
#[derive(Debug, Clone, Default)]
pub struct LaunchOverrides {
    pub device_filter: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f32>,
    pub audio_in_filter: Option<String>,
    pub audio_out_filter: Option<String>,
    pub audio_buffer_ms: Option<u32>,
    pub no_audio: bool,
}

/// Estado do pipeline de stream de vídeo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamState {
    Idle,
    Connecting,
    Active,
    Error(String),
}

struct HardwareScanResult {
    video_devices: Result<Vec<VideoDeviceInfo>, String>,
    audio_inventory: Result<AudioDeviceInventory, String>,
}

enum HardwareScanState {
    Scanning,
    Ready {
        video_devices: Vec<VideoDeviceInfo>,
        audio_inventory: AudioDeviceInventory,
        video_error: Option<String>,
        audio_error: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
enum VideoResolutionOutcome {
    Selected {
        friendly_name: String,
        dshow_alt_name: Option<String>,
        config: MpvVideoConfig,
        should_persist: bool,
    },
    SavedDeviceMissing {
        saved_label: String,
    },
    NoDevicesAvailable,
    FilterNotMatched {
        filter: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanReason {
    Startup,
    Manual,
    UsbEvent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AudioSelection {
    config: AudioPassthroughConfig,
    should_persist_input: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RuntimeBootstrapState {
    Ready,
    Downloading {
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
    },
    Verifying,
    Failed(String),
}

/// Estado principal da aplicação desktop `eframe` / `egui`.
pub struct CaptureViewerApp {
    gl_ready: bool,
    gl_context: Option<Arc<glow::Context>>,
    gl_renderer_info: Option<String>,
    mpv_engine: Arc<Mutex<Option<MpvEngine>>>,
    mpv_init_error: Option<String>,
    libmpv_origin: Option<LibmpvOrigin>,
    runtime_bootstrap: RuntimeBootstrapState,
    runtime_downloader: Option<RuntimeDownloader>,
    // Auto-updater via GitHub Releases (M5F3)
    startup_update_check_at: Option<Instant>,
    update_check_rx: Option<(Receiver<UpdateCheckResult>, bool)>,
    update_apply_rx: Option<Receiver<UpdateApplyEvent>>,
    available_release: Option<ReleaseInfo>,
    update_ui_status: UpdateUiStatus,
    audio_engine: Option<AudioEngine>,
    audio_status: AudioStatus,
    audio_started: bool,
    audio_has_session: bool,
    audio_active_input_name: Option<String>,
    audio_session_enabled: bool,
    config: AppConfig,
    config_path: PathBuf,
    config_mode: ConfigMode,
    config_saver: Option<ConfigSaver>,
    launch_overrides: LaunchOverrides,
    active_device_label: Option<String>,
    active_config: Option<MpvVideoConfig>,
    idle_message: Option<String>,
    video_size: (u32, u32),
    aspect_ratio: AspectRatio,
    stream_state: StreamState,
    scan_state: HardwareScanState,
    scan_rx: Option<Receiver<HardwareScanResult>>,
    active_scan_reason: ScanReason,
    display_mode: DisplayMode,
    borderless_apply_frames: u8,
    last_observed_os_fullscreen: Option<bool>,
    last_observed_windowed_size: Option<[f32; 2]>,
    last_window_outer_pos: Option<[f32; 2]>,
    always_on_top: bool,
    // Wake Lock, Monitor USB e Reconexão Automática (M4F3)
    wake_lock: WakeLock,
    usb_monitor: Option<UsbMonitor>,
    pending_usb_rescan: bool,
    video_reconnect: ReconnectController,
    audio_reconnect: ReconnectController,
    // Overlay unificado (HUD + Painel Slide-In) ativado por Tab / F1
    overlay_open: bool,
    overlay_progress: f32,
    drawer_ui_state: SettingsDrawerUiState,
    custom_shaders: Vec<String>,
    last_frame_instant: Instant,
    // Telemetria (F3), Gravação direta (F9) e Toast flutuante (M5F2)
    video_telemetry: VideoTelemetrySnapshot,
    audio_telemetry: AudioTelemetrySnapshot,
    last_telemetry_poll: Option<Instant>,
    is_recording: bool,
    toast: ToastState,
    // Replay Buffer — Instant Replay (M6)
    replay_engine: ReplayEngine,
    replay_status: ReplayStatus,
    replay_active: bool,
    replay_start_failed: bool,
    replay_restart_due: Option<Instant>,
    last_replay_status_poll: Option<Instant>,
    clip_save_in_progress: bool,
    clip_save_rx: Option<Receiver<Result<ClipSaveSummary, String>>>,
    // Ocultação automática do cursor durante jogatina
    last_mouse_activity: Instant,
    last_pointer_pos: Option<egui::Pos2>,
    cursor_visible: bool,
    // Logo embutida CrabCapture (cabeçalho e tela de estado vazio) e tema aplicado
    brand_logo: Option<egui::TextureHandle>,
    applied_palette: Option<UiPalette>,
}

impl CaptureViewerApp {
    /// Inicializa o estado da UI a partir de `AppConfig`, aplica overrides da CLI, instala
    /// temas Dark/Light do sistema, sobe `MpvEngine`/`AudioEngine`/`ConfigSaver` e dispara scan.
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        app_config: AppConfig,
        config_path: PathBuf,
        config_mode: ConfigMode,
        launch_overrides: LaunchOverrides,
    ) -> Self {
        let initial_palette = install_initial_theme(&cc.egui_ctx, app_config.window.theme);
        // Desabilita zoom de UI via teclado no egui para que `Ctrl+0` resete apenas o Overscan do vídeo.
        cc.egui_ctx.options_mut(|opts| {
            opts.zoom_with_keyboard = false;
        });

        // Garante extração dos 3 shaders embutidos em %LOCALAPPDATA%\capture-viewer\shaders\
        if let Err(err) = ensure_builtin_shaders_extracted() {
            tracing::warn!(
                error = %format!("{err:#}"),
                "Falha ao extrair shaders embutidos para %LOCALAPPDATA%."
            );
        }

        let gl_context = cc.gl.clone();
        let gl_ready = gl_context.is_some();

        let mut mpv_engine: Option<MpvEngine> = None;
        let mut mpv_init_error: Option<String> = None;
        let mut libmpv_origin: Option<LibmpvOrigin> = None;
        let mut runtime_bootstrap = RuntimeBootstrapState::Ready;
        let mut runtime_downloader: Option<RuntimeDownloader> = None;

        let dll_update_needed = is_dll_update_needed();
        let resolved_dll = resolve_libmpv_path_and_origin();

        let gl_renderer_info = match gl_context.as_ref() {
            Some(gl) => {
                let (renderer, version) = unsafe {
                    (
                        gl.get_parameter_string(glow::RENDERER),
                        gl.get_parameter_string(glow::VERSION),
                    )
                };
                tracing::info!(
                    renderer = %renderer,
                    gl_version = %version,
                    "Contexto OpenGL (glow) inicializado com sucesso."
                );

                let needs_bootstrap = match resolved_dll {
                    None => true,
                    Some((_, LibmpvOrigin::ManagedRuntime)) if dll_update_needed => true,
                    Some((_, LibmpvOrigin::AppDirectory))
                    | Some((_, LibmpvOrigin::ManagedRuntime)) => false,
                };

                if needs_bootstrap {
                    tracing::info!(
                        dll_update_needed,
                        "libmpv-2.dll ausente ou aguardando atualização; iniciando download em background."
                    );
                    let dl_ctx = cc.egui_ctx.clone();
                    match RuntimeDownloader::start(Arc::new(move || {
                        dl_ctx.request_repaint();
                    })) {
                        Ok(dl) => {
                            runtime_downloader = Some(dl);
                            runtime_bootstrap = RuntimeBootstrapState::Downloading {
                                downloaded_bytes: 0,
                                total_bytes: None,
                            };
                        }
                        Err(err) => {
                            runtime_bootstrap =
                                RuntimeBootstrapState::Failed(format!("{err:#}"));
                        }
                    }
                } else if let Some((dll_path, origin)) = resolved_dll {
                    libmpv_origin = Some(origin);
                    match init_mpv_engine_with_config(
                        Arc::clone(gl),
                        &dll_path,
                        &cc.egui_ctx,
                        &app_config,
                    ) {
                        Ok(engine) => {
                            mpv_engine = Some(engine);
                        }
                        Err(err) => {
                            let msg = format!("{err:#}");
                            tracing::error!(
                                error = %msg,
                                "Falha ao inicializar MpvEngine; janela continuará aberta em modo recuperável."
                            );
                            mpv_init_error = Some(msg);
                        }
                    }
                }

                Some(format!("{renderer} ({version})"))
            }
            None => {
                let msg = "Contexto OpenGL (glow) indisponível na inicialização do eframe."
                    .to_string();
                tracing::error!("{msg}");
                mpv_init_error = Some(msg);
                None
            }
        };

        let config_saver = match ConfigSaver::new(config_path.clone()) {
            Ok(saver) => Some(saver),
            Err(err) => {
                tracing::warn!(
                    error = %format!("{err:#}"),
                    "Falha ao iniciar thread ConfigSaver; alterações serão salvas diretamente no encerramento."
                );
                None
            }
        };

        let audio_session_enabled = !launch_overrides.no_audio
            && (app_config.audio.enabled || launch_overrides.audio_in_filter.is_some());

        let effective_buffer_ms = launch_overrides
            .audio_buffer_ms
            .map(clamp_buffer_ms)
            .unwrap_or(app_config.audio.buffer_ms);

        let (audio_engine, audio_status) = if !audio_session_enabled {
            tracing::info!("Áudio WASAPI desabilitado nesta sessão.");
            (None, AudioStatus::Stopped)
        } else {
            match AudioEngine::new() {
                Ok(engine) => {
                    engine.set_volume(app_config.audio.volume);
                    engine.set_muted(app_config.audio.muted);
                    engine.set_buffer_ms(effective_buffer_ms);
                    engine.set_delay_offset_ms(app_config.audio.delay_offset_ms);
                    (Some(engine), AudioStatus::Stopped)
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    tracing::warn!(
                        error = %msg,
                        "Falha ao iniciar thread de áudio WASAPI; vídeo continuará normalmente."
                    );
                    (None, AudioStatus::Error(msg))
                }
            }
        };

        let initial_stream_state = match &mpv_init_error {
            Some(err) => StreamState::Error(err.clone()),
            None => StreamState::Idle,
        };

        let usb_repaint_ctx = cc.egui_ctx.clone();
        let usb_monitor = match UsbMonitor::start(Arc::new(move || {
            usb_repaint_ctx.request_repaint();
        })) {
            Ok(monitor) => Some(monitor),
            Err(err) => {
                tracing::warn!(
                    error = %format!("{err:#}"),
                    "Monitor de eventos USB Win32 indisponível; rescan manual (F5) segue ativo."
                );
                None
            }
        };

        let aspect_ratio = app_config.video.aspect_ratio;
        let display_mode = app_config.window.display_mode;
        let borderless_apply_frames = if display_mode == DisplayMode::BorderlessWindowed {
            2
        } else {
            0
        };
        let always_on_top = app_config.window.always_on_top;
        let auto_reconnect = app_config.window.auto_reconnect;
        let startup_update_check_at = app_config
            .window
            .auto_check_updates
            .then(|| Instant::now() + STARTUP_UPDATE_CHECK_DELAY);
        let now = Instant::now();

        let mut app = Self {
            gl_ready,
            gl_context,
            gl_renderer_info,
            mpv_engine: Arc::new(Mutex::new(mpv_engine)),
            mpv_init_error,
            libmpv_origin,
            runtime_bootstrap,
            runtime_downloader,
            startup_update_check_at,
            update_check_rx: None,
            update_apply_rx: None,
            available_release: None,
            update_ui_status: UpdateUiStatus::Idle,
            audio_engine,
            audio_status,
            audio_started: false,
            audio_has_session: false,
            audio_active_input_name: None,
            audio_session_enabled,
            config: app_config,
            config_path,
            config_mode,
            config_saver,
            launch_overrides,
            active_device_label: None,
            active_config: None,
            idle_message: None,
            video_size: (0, 0),
            aspect_ratio,
            stream_state: initial_stream_state,
            scan_state: HardwareScanState::Scanning,
            scan_rx: None,
            active_scan_reason: ScanReason::Startup,
            display_mode,
            borderless_apply_frames,
            last_observed_os_fullscreen: None,
            last_observed_windowed_size: None,
            last_window_outer_pos: None,
            always_on_top,
            wake_lock: WakeLock::new(),
            usb_monitor,
            pending_usb_rescan: false,
            video_reconnect: ReconnectController::new(auto_reconnect),
            audio_reconnect: ReconnectController::new(auto_reconnect),
            overlay_open: false,
            overlay_progress: 0.0,
            drawer_ui_state: SettingsDrawerUiState::default(),
            custom_shaders: list_custom_shaders(),
            last_frame_instant: now,
            video_telemetry: VideoTelemetrySnapshot::default(),
            audio_telemetry: AudioTelemetrySnapshot::default(),
            last_telemetry_poll: None,
            is_recording: false,
            toast: ToastState::default(),
            replay_engine: ReplayEngine::new(),
            replay_status: ReplayStatus::Stopped,
            replay_active: false,
            replay_start_failed: false,
            replay_restart_due: None,
            last_replay_status_poll: None,
            clip_save_in_progress: false,
            clip_save_rx: None,
            last_mouse_activity: now,
            last_pointer_pos: None,
            cursor_visible: true,
            brand_logo: load_brand_texture(&cc.egui_ctx),
            applied_palette: Some(initial_palette),
        };

        app.start_hardware_scan_with_reason(&cc.egui_ctx, ScanReason::Startup);
        app
    }

    fn schedule_config_save(&self) {
        if let Some(saver) = &self.config_saver {
            saver.schedule_save(self.config.clone());
        }
    }

    fn start_runtime_bootstrap(&mut self, ctx: &egui::Context) {
        let dl_ctx = ctx.clone();
        match RuntimeDownloader::start(Arc::new(move || {
            dl_ctx.request_repaint();
        })) {
            Ok(dl) => {
                self.runtime_downloader = Some(dl);
                self.runtime_bootstrap = RuntimeBootstrapState::Downloading {
                    downloaded_bytes: 0,
                    total_bytes: None,
                };
            }
            Err(err) => {
                self.runtime_downloader = None;
                self.runtime_bootstrap = RuntimeBootstrapState::Failed(format!("{err:#}"));
            }
        }
        ctx.request_repaint();
    }

    fn poll_runtime_bootstrap(&mut self, ctx: &egui::Context) {
        let events = match &self.runtime_downloader {
            Some(dl) => dl.poll_events(),
            None => return,
        };

        for event in events {
            match event {
                RuntimeDownloadEvent::Progress {
                    downloaded_bytes,
                    total_bytes,
                } => {
                    self.runtime_bootstrap = RuntimeBootstrapState::Downloading {
                        downloaded_bytes,
                        total_bytes,
                    };
                }
                RuntimeDownloadEvent::Verifying => {
                    self.runtime_bootstrap = RuntimeBootstrapState::Verifying;
                }
                RuntimeDownloadEvent::Ready(dll_path) => {
                    self.runtime_downloader = None;
                    let Some(gl) = self.gl_context.clone() else {
                        self.runtime_bootstrap = RuntimeBootstrapState::Failed(
                            "Contexto OpenGL (glow) indisponível para inicializar libmpv."
                                .to_string(),
                        );
                        continue;
                    };

                    match init_mpv_engine_with_config(gl, &dll_path, ctx, &self.config) {
                        Ok(engine) => {
                            if let Ok(mut guard) = self.mpv_engine.lock() {
                                *guard = Some(engine);
                            }
                            self.mpv_init_error = None;
                            self.libmpv_origin = Some(LibmpvOrigin::ManagedRuntime);
                            self.runtime_bootstrap = RuntimeBootstrapState::Ready;
                            self.stream_state = StreamState::Idle;
                            self.toast
                                .show_success("Motor de vídeo (libmpv-2.dll) pronto!");
                            self.try_autostart_video_from_ready_scan();
                        }
                        Err(err) => {
                            let msg = format!("{err:#}");
                            tracing::error!(
                                error = %msg,
                                "Falha ao inicializar MpvEngine após download da libmpv-2.dll."
                            );
                            self.runtime_bootstrap = RuntimeBootstrapState::Failed(msg);
                        }
                    }
                }
                RuntimeDownloadEvent::Failed(msg) => {
                    self.runtime_downloader = None;
                    self.runtime_bootstrap = RuntimeBootstrapState::Failed(msg);
                }
            }
        }
    }

    fn try_autostart_video_from_ready_scan(&mut self) {
        let video_devices = match &self.scan_state {
            HardwareScanState::Ready { video_devices, .. } => video_devices.clone(),
            HardwareScanState::Scanning => return,
        };

        if self.mpv_init_error.is_some()
            || !matches!(self.stream_state, StreamState::Idle | StreamState::Error(_))
        {
            return;
        }

        let outcome = resolve_video_selection(&video_devices, &self.config, &self.launch_overrides);
        let mut config_dirty = false;
        match outcome {
            VideoResolutionOutcome::Selected {
                friendly_name,
                dshow_alt_name,
                config: video_cfg,
                should_persist,
            } => {
                self.idle_message = None;
                self.video_reconnect.reset();
                if should_persist {
                    self.config.video.device_id = dshow_alt_name;
                    self.config.video.device_friendly_name = Some(friendly_name.clone());
                    self.config.video.width = Some(video_cfg.width);
                    self.config.video.height = Some(video_cfg.height);
                    self.config.video.fps = Some(video_cfg.fps);
                    self.config.video.pixel_format = Some(video_cfg.pixel_format.clone());
                    config_dirty = true;
                }
                self.open_stream(friendly_name, video_cfg);
            }
            VideoResolutionOutcome::SavedDeviceMissing { saved_label } => {
                self.idle_message = Some(format!(
                    "Placa salva '{saved_label}' não encontrada — conecte o cabo USB ou pressione F5"
                ));
                self.stream_state = StreamState::Idle;
            }
            VideoResolutionOutcome::NoDevicesAvailable => {
                self.idle_message = None;
                self.stream_state = StreamState::Idle;
            }
            VideoResolutionOutcome::FilterNotMatched { filter } => {
                self.idle_message = None;
                self.stream_state = StreamState::Error(format!(
                    "Nenhum dispositivo de vídeo encontrado contendo '{filter}'. Pressione F5 para reescanear."
                ));
            }
        }
        if config_dirty {
            self.schedule_config_save();
        }
    }

    fn start_update_check(&mut self, ctx: &egui::Context, silent: bool) {
        if self.update_check_rx.is_some() || self.update_apply_rx.is_some() {
            return;
        }

        let repaint_ctx = ctx.clone();
        match check_for_update_async(silent, Arc::new(move || repaint_ctx.request_repaint())) {
            Ok(rx) => {
                self.update_check_rx = Some((rx, silent));
                if !silent {
                    self.update_ui_status = UpdateUiStatus::Checking;
                }
            }
            Err(err) => {
                if !silent {
                    self.update_ui_status = UpdateUiStatus::Failed(format!("{err:#}"));
                }
            }
        }
    }

    fn start_update_download(&mut self, ctx: &egui::Context) {
        if self.update_apply_rx.is_some() {
            return;
        }
        let Some(release) = self.available_release.clone() else {
            return;
        };

        let repaint_ctx = ctx.clone();
        match apply_update_async(release, Arc::new(move || repaint_ctx.request_repaint())) {
            Ok(rx) => {
                self.update_apply_rx = Some(rx);
                self.update_ui_status = UpdateUiStatus::Downloading {
                    downloaded_bytes: 0,
                    total_bytes: None,
                };
            }
            Err(err) => {
                let msg = format!("{err:#}");
                self.update_ui_status = UpdateUiStatus::Failed(msg.clone());
                self.toast
                    .show_error(format!("Falha ao iniciar atualização: {msg}"));
            }
        }
    }

    fn poll_updater(&mut self, ctx: &egui::Context) {
        // 1. Dispara verificação silenciosa ~2s após abrir o app (sem competir com startup/bootstrap)
        if let Some(due) = self.startup_update_check_at {
            if matches!(self.runtime_bootstrap, RuntimeBootstrapState::Ready) {
                let now = Instant::now();
                if now >= due {
                    self.startup_update_check_at = None;
                    if self.config.window.auto_check_updates {
                        self.start_update_check(ctx, true);
                    }
                } else {
                    ctx.request_repaint_after(due.saturating_duration_since(now));
                }
            }
        }

        // 2. Recebe resultado da checagem de versão
        if let Some((rx, silent)) = &self.update_check_rx {
            let silent = *silent;
            match rx.try_recv() {
                Ok(result) => {
                    self.update_check_rx = None;
                    match result {
                        UpdateCheckResult::UpToDate => {
                            if !silent {
                                self.update_ui_status = UpdateUiStatus::UpToDate;
                            }
                        }
                        UpdateCheckResult::UpdateAvailable(info) => {
                            let ver = info.version.clone();
                            self.update_ui_status = UpdateUiStatus::Available {
                                version: ver.clone(),
                                notes_summary: info.notes_summary.clone(),
                            };
                            self.available_release = Some(info);
                            self.toast.show_info(format!(
                                "Nova versão v{ver} disponível — abra Tab para atualizar"
                            ));
                        }
                        UpdateCheckResult::Failed(msg) => {
                            if !silent {
                                self.update_ui_status = UpdateUiStatus::Failed(msg);
                            }
                        }
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.update_check_rx = None;
                    if !silent {
                        self.update_ui_status = UpdateUiStatus::Failed(
                            "Verificação de atualização interrompida.".to_string(),
                        );
                    }
                }
            }
        }

        // 3. Recebe eventos do download/swap da atualização
        let mut apply_events = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = &self.update_apply_rx {
            loop {
                match rx.try_recv() {
                    Ok(ev) => apply_events.push(ev),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if disconnected {
            self.update_apply_rx = None;
        }

        for ev in apply_events {
            match ev {
                UpdateApplyEvent::Progress {
                    downloaded_bytes,
                    total_bytes,
                } => {
                    self.update_ui_status = UpdateUiStatus::Downloading {
                        downloaded_bytes,
                        total_bytes,
                    };
                }
                UpdateApplyEvent::Verifying => {
                    self.update_ui_status = UpdateUiStatus::Verifying;
                }
                UpdateApplyEvent::Applying => {
                    self.update_ui_status = UpdateUiStatus::Applying;
                }
                UpdateApplyEvent::RestartRequired => {
                    self.update_apply_rx = None;
                    tracing::info!("Encerrando instância atual para concluir auto-atualização.");
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                UpdateApplyEvent::Failed(msg) => {
                    self.update_apply_rx = None;
                    self.update_ui_status = UpdateUiStatus::Failed(msg.clone());
                    self.toast
                        .show_error(format!("Falha na atualização: {msg}"));
                }
            }
        }
    }

    fn render_runtime_bootstrap_overlay(&mut self, ctx: &egui::Context, palette: &UiPalette) {
        let mut trigger_retry = false;

        egui::Area::new(egui::Id::new("capture_viewer_runtime_bootstrap"))
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .interactable(true)
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(palette.panel_bg)
                    .stroke(egui::Stroke::new(1.0_f32, palette.border))
                    .rounding(egui::Rounding::same(RADIUS_PANEL))
                    .inner_margin(egui::Margin::same(24.0))
                    .shadow(egui::epaint::Shadow {
                        offset: egui::Vec2::new(0.0, 10.0),
                        blur: 28.0,
                        spread: 0.0,
                        color: palette.shadow,
                    })
                    .show(ui, |ui| {
                        ui.set_width(380.0);
                        ui.vertical_centered(|ui| {
                            if let Some(logo) = &self.brand_logo {
                                ui.add(
                                    egui::Image::from_texture(logo)
                                        .fit_to_exact_size(egui::Vec2::splat(52.0))
                                        .rounding(egui::Rounding::same(RADIUS_PANEL)),
                                );
                                ui.add_space(10.0);
                            }
                            ui.label(
                                egui::RichText::new(APP_NAME)
                                    .size(20.0)
                                    .strong()
                                    .color(palette.text_primary),
                            );
                            ui.add_space(6.0);
                            ui.label(
                                egui::RichText::new("Preparando motor de vídeo (libmpv-2.dll)...")
                                    .size(13.0)
                                    .color(palette.text_secondary),
                            );
                            ui.add_space(16.0);

                            match &self.runtime_bootstrap {
                                RuntimeBootstrapState::Downloading {
                                    downloaded_bytes,
                                    total_bytes,
                                } => {
                                    let dl_mb = *downloaded_bytes as f64 / (1024.0 * 1024.0);
                                    let (frac, label) = match total_bytes {
                                        Some(total) if *total > 0 => {
                                            let tot_mb = *total as f64 / (1024.0 * 1024.0);
                                            (
                                                (*downloaded_bytes as f32 / *total as f32)
                                                    .clamp(0.0, 1.0),
                                                format!("{dl_mb:.1} / {tot_mb:.1} MB"),
                                            )
                                        }
                                        _ => (
                                            0.0_f32,
                                            if *downloaded_bytes > 0 {
                                                format!("{dl_mb:.1} MB baixados...")
                                            } else {
                                                "Conectando ao GitHub Releases...".to_string()
                                            },
                                        ),
                                    };
                                    ui.add(
                                        egui::ProgressBar::new(frac)
                                            .desired_width(330.0)
                                            .text(label)
                                            .animate(total_bytes.is_none()),
                                    );
                                    ui.add_space(10.0);
                                    ui.label(
                                        egui::RichText::new(
                                            "Download único salvo em %LOCALAPPDATA%\\capture-viewer\\runtime\\",
                                        )
                                        .size(11.0)
                                        .color(palette.text_secondary),
                                    );
                                }
                                RuntimeBootstrapState::Verifying => {
                                    ui.add(
                                        egui::ProgressBar::new(1.0)
                                            .desired_width(330.0)
                                            .text("Verificando integridade SHA-256...")
                                            .animate(true),
                                    );
                                }
                                RuntimeBootstrapState::Failed(err) => {
                                    ui.label(
                                        egui::RichText::new(err)
                                            .size(12.5)
                                            .color(palette.danger),
                                    );
                                    ui.add_space(14.0);
                                    let retry_btn = egui::Button::new(
                                        egui::RichText::new("Tentar novamente")
                                            .size(13.0)
                                            .strong()
                                            .color(palette.on_accent),
                                    )
                                    .fill(palette.accent)
                                    .rounding(egui::Rounding::same(RADIUS_CONTROL))
                                    .min_size(egui::Vec2::new(160.0, 32.0));

                                    if ui.add(retry_btn).clicked() {
                                        trigger_retry = true;
                                    }
                                    ui.add_space(8.0);
                                    ui.label(
                                        egui::RichText::new(
                                            "Dica: você também pode colocar libmpv-2.dll ao lado do executável.",
                                        )
                                        .size(11.0)
                                        .color(palette.text_secondary),
                                    );
                                }
                                RuntimeBootstrapState::Ready => {}
                            }
                        });
                    });
            });

        if trigger_retry {
            self.start_runtime_bootstrap(ctx);
        }
    }

    fn ensure_audio_engine(&mut self) -> bool {
        if self.audio_engine.is_some() {
            return true;
        }
        match AudioEngine::new() {
            Ok(engine) => {
                engine.set_volume(self.config.audio.volume);
                engine.set_muted(self.config.audio.muted);
                engine.set_buffer_ms(self.config.audio.buffer_ms);
                engine.set_delay_offset_ms(self.config.audio.delay_offset_ms);
                self.audio_engine = Some(engine);
                true
            }
            Err(err) => {
                let msg = format!("{err:#}");
                tracing::warn!(error = %msg, "Falha ao inicializar AudioEngine.");
                self.audio_status = AudioStatus::Error(msg);
                false
            }
        }
    }

    fn is_scanning(&self) -> bool {
        self.scan_rx.is_some()
    }

    /// Dispara a descoberta de hardware DirectShow + WASAPI em thread dedicada (Regra 2).
    fn start_hardware_scan(&mut self, ctx: &egui::Context) {
        self.start_hardware_scan_with_reason(ctx, ScanReason::Manual);
    }

    fn cached_active_devices_for_scan(
        &self,
    ) -> (Vec<VideoDeviceInfo>, Vec<AudioDeviceInfo>, Vec<AudioDeviceInfo>) {
        let HardwareScanState::Ready {
            video_devices,
            audio_inventory,
            ..
        } = &self.scan_state
        else {
            return (Vec::new(), Vec::new(), Vec::new());
        };

        let cached_video = if matches!(
            self.stream_state,
            StreamState::Active | StreamState::Connecting
        ) {
            video_devices
                .iter()
                .filter(|dev| {
                    let matches_cfg = self.active_config.as_ref().is_some_and(|cfg| {
                        preferred_dshow_device_name(dev) == cfg.device_name
                            || dev.dshow_alt_name.as_deref() == Some(cfg.device_name.as_str())
                    });
                    let matches_label = self
                        .active_device_label
                        .as_deref()
                        .is_some_and(|lbl| dev.friendly_name == lbl);
                    (matches_cfg || matches_label) && !dev.capabilities.is_empty()
                })
                .cloned()
                .collect()
        } else {
            Vec::new()
        };

        let (active_in_name, active_out_name) = match &self.audio_status {
            AudioStatus::Running {
                input_name,
                output_name,
                ..
            } => (Some(input_name.as_str()), Some(output_name.as_str())),
            _ if self.audio_started => (
                self.audio_active_input_name.as_deref(),
                self.config.audio.output_device.as_deref(),
            ),
            _ => (None, None),
        };

        let cached_audio_inputs = match active_in_name {
            Some(name) => audio_inventory
                .inputs
                .iter()
                .filter(|dev| dev.name == name && dev.default_config.is_some())
                .cloned()
                .collect(),
            None => Vec::new(),
        };

        let cached_audio_outputs = match active_out_name {
            Some(name) => audio_inventory
                .outputs
                .iter()
                .filter(|dev| dev.name == name && dev.default_config.is_some())
                .cloned()
                .collect(),
            None => Vec::new(),
        };

        (cached_video, cached_audio_inputs, cached_audio_outputs)
    }

    fn start_hardware_scan_with_reason(&mut self, ctx: &egui::Context, reason: ScanReason) {
        if self.is_scanning() {
            if reason == ScanReason::UsbEvent {
                self.pending_usb_rescan = true;
            }
            return;
        }

        let (cached_video, cached_audio_inputs, cached_audio_outputs) =
            self.cached_active_devices_for_scan();

        let (tx, rx) = mpsc::channel::<HardwareScanResult>();
        let repaint_ctx = ctx.clone();

        let spawn_res = std::thread::Builder::new()
            .name("hardware-scan".to_string())
            .spawn(move || {
                tracing::debug!(
                    cached_video = cached_video.len(),
                    cached_audio_in = cached_audio_inputs.len(),
                    cached_audio_out = cached_audio_outputs.len(),
                    "Iniciando scan de hardware (DirectShow + WASAPI) em background."
                );

                let video_devices = enumerate_video_devices_preserving(&cached_video)
                    .map_err(|err| format!("{err:#}"));
                let audio_inventory = enumerate_audio_devices_preserving(
                    &cached_audio_inputs,
                    &cached_audio_outputs,
                )
                .map_err(|err| format!("{err:#}"));

                let _ = tx.send(HardwareScanResult {
                    video_devices,
                    audio_inventory,
                });
                repaint_ctx.request_repaint();
            });

        match spawn_res {
            Ok(_) => {
                self.active_scan_reason = reason;
                self.scan_state = HardwareScanState::Scanning;
                self.scan_rx = Some(rx);
            }
            Err(err) => {
                tracing::error!(
                    error = %err,
                    "Falha ao criar thread de scan de hardware."
                );
                self.scan_state = HardwareScanState::Ready {
                    video_devices: Vec::new(),
                    audio_inventory: AudioDeviceInventory::default(),
                    video_error: Some(format!("Falha ao iniciar thread de scan: {err}")),
                    audio_error: None,
                };
            }
        }
    }

    fn poll_usb_events(&mut self, ctx: &egui::Context) {
        let Some(monitor) = &self.usb_monitor else {
            return;
        };

        let events = monitor.poll_events();
        if events.is_empty() {
            return;
        }

        let mut any_arrived = false;
        let mut any_removed = false;
        for UsbChangeEvent::DevicesChanged { arrived, removed } in events {
            any_arrived |= arrived;
            any_removed |= removed;
        }

        tracing::info!(
            arrived = any_arrived,
            removed = any_removed,
            "Alteração de dispositivos USB detectada; reescaneando hardware em background."
        );

        if self.is_scanning() {
            self.pending_usb_rescan = true;
        } else {
            self.start_hardware_scan_with_reason(ctx, ScanReason::UsbEvent);
        }
    }

    fn stop_video_stream(&mut self) {
        let was_recording = self.is_recording;
        match self.mpv_engine.lock() {
            Ok(mut guard) => {
                if let Some(engine) = guard.as_mut() {
                    if let Err(err) = engine.stop() {
                        tracing::warn!(
                            error = %format!("{err:#}"),
                            "Falha ao interromper stream libmpv."
                        );
                    }
                }
            }
            Err(err) => {
                tracing::error!(error = %err, "Mutex do MpvEngine envenenado ao interromper stream.");
            }
        }
        if was_recording {
            self.is_recording = false;
            self.video_telemetry.is_recording = false;
            self.video_telemetry.recording_elapsed_secs = None;
            self.toast
                .show_info("Gravação finalizada (stream interrompido).");
        }
    }

    fn poll_hardware_scan(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.scan_rx else {
            return;
        };

        match rx.try_recv() {
            Ok(result) => {
                self.scan_rx = None;
                let scan_reason = self.active_scan_reason;

                let (video_devices, video_error) = match result.video_devices {
                    Ok(devices) => (devices, None),
                    Err(err) => {
                        tracing::warn!(error = %err, "Erro no scan de dispositivos de vídeo.");
                        (Vec::new(), Some(err))
                    }
                };

                let (audio_inventory, audio_error) = match result.audio_inventory {
                    Ok(inv) => (inv, None),
                    Err(err) => {
                        tracing::warn!(error = %err, "Erro no scan de dispositivos de áudio.");
                        (AudioDeviceInventory::default(), Some(err))
                    }
                };

                tracing::info!(
                    reason = ?scan_reason,
                    video_count = video_devices.len(),
                    audio_inputs = audio_inventory.inputs.len(),
                    audio_outputs = audio_inventory.outputs.len(),
                    "Scan de hardware concluído."
                );

                // 1. Detecta desconexão USB da placa de vídeo atualmente em uso.
                let mut unplugged_active_video = false;
                if video_error.is_none()
                    && matches!(
                        self.stream_state,
                        StreamState::Active | StreamState::Connecting
                    )
                {
                    if let Some(active_cfg) = &self.active_config {
                        let still_present = video_devices.iter().any(|dev| {
                            preferred_dshow_device_name(dev) == active_cfg.device_name
                                || dev.dshow_alt_name.as_deref()
                                    == Some(active_cfg.device_name.as_str())
                                || self
                                    .active_device_label
                                    .as_deref()
                                    .is_some_and(|lbl| dev.friendly_name == lbl)
                        });
                        if !still_present {
                            unplugged_active_video = true;
                        }
                    }
                }

                if unplugged_active_video {
                    let disconnected_name = self
                        .active_device_label
                        .clone()
                        .unwrap_or_else(|| "dispositivo de captura".to_string());
                    tracing::warn!(
                        device = %disconnected_name,
                        "Placa de captura ativa desconectada via USB; interrompendo stream."
                    );
                    self.stop_video_stream();
                    self.video_reconnect.reset();
                    self.stream_state = StreamState::Idle;
                    self.idle_message = Some(format!(
                        "Placa '{disconnected_name}' desconectada — conecte o cabo USB ou pressione F5"
                    ));
                }

                // 2. Detecta desconexão da entrada de áudio WASAPI ativa.
                if audio_error.is_none() && self.audio_started {
                    if let Some(active_in) = self.audio_active_input_name.as_deref() {
                        let audio_present = audio_inventory
                            .inputs
                            .iter()
                            .any(|d| d.name == active_in);
                        if !audio_present {
                            tracing::warn!(
                                input = %active_in,
                                "Entrada de áudio WASAPI ativa desconectada; pausando pipeline até reconexão."
                            );
                            if let Some(audio) = &self.audio_engine {
                                audio.stop();
                            }
                            self.audio_started = false;
                            self.audio_reconnect.reset();
                        }
                    }
                }

                // 3. Decide se deve abrir/reconectar o stream automaticamente.
                let allow_auto_connect = match scan_reason {
                    ScanReason::Startup | ScanReason::Manual => true,
                    ScanReason::UsbEvent => self.config.window.auto_reconnect,
                };

                let should_auto_start_video = !unplugged_active_video
                    && allow_auto_connect
                    && matches!(self.runtime_bootstrap, RuntimeBootstrapState::Ready)
                    && self.mpv_init_error.is_none()
                    && matches!(self.stream_state, StreamState::Idle | StreamState::Error(_));

                let video_outcome = if should_auto_start_video {
                    Some(resolve_video_selection(
                        &video_devices,
                        &self.config,
                        &self.launch_overrides,
                    ))
                } else {
                    None
                };

                let selected_video_name = match &video_outcome {
                    Some(VideoResolutionOutcome::Selected { friendly_name, .. }) => {
                        Some(friendly_name.clone())
                    }
                    _ => self.active_device_label.clone(),
                };

                let audio_selection = if allow_auto_connect
                    && self.audio_session_enabled
                    && !self.audio_started
                    && self.audio_engine.is_some()
                {
                    resolve_audio_selection(
                        selected_video_name.as_deref(),
                        &audio_inventory,
                        &self.config,
                        &self.launch_overrides,
                    )
                } else {
                    None
                };

                self.scan_state = HardwareScanState::Ready {
                    video_devices,
                    audio_inventory,
                    video_error,
                    audio_error,
                };

                let mut config_dirty = false;

                if let Some(outcome) = video_outcome {
                    match outcome {
                        VideoResolutionOutcome::Selected {
                            friendly_name,
                            dshow_alt_name,
                            config: video_cfg,
                            should_persist,
                        } => {
                            self.idle_message = None;
                            self.video_reconnect.reset();
                            if should_persist {
                                self.config.video.device_id = dshow_alt_name;
                                self.config.video.device_friendly_name =
                                    Some(friendly_name.clone());
                                self.config.video.width = Some(video_cfg.width);
                                self.config.video.height = Some(video_cfg.height);
                                self.config.video.fps = Some(video_cfg.fps);
                                self.config.video.pixel_format =
                                    Some(video_cfg.pixel_format.clone());
                                config_dirty = true;
                            }
                            self.open_stream(friendly_name, video_cfg);
                        }
                        VideoResolutionOutcome::SavedDeviceMissing { saved_label } => {
                            self.video_reconnect.reset();
                            self.idle_message = Some(format!(
                                "Placa salva '{saved_label}' não encontrada — conecte o cabo USB ou pressione F5"
                            ));
                            self.stream_state = StreamState::Idle;
                        }
                        VideoResolutionOutcome::NoDevicesAvailable => {
                            self.video_reconnect.reset();
                            self.idle_message = None;
                            self.stream_state = StreamState::Idle;
                        }
                        VideoResolutionOutcome::FilterNotMatched { filter } => {
                            self.video_reconnect.reset();
                            self.idle_message = None;
                            self.stream_state = StreamState::Error(format!(
                                "Nenhum dispositivo de vídeo encontrado contendo '{filter}'. Pressione F5 para reescanear."
                            ));
                        }
                    }
                }

                if let Some(audio_res) = audio_selection {
                    match audio_res {
                        Ok(selection) => {
                            if selection.should_persist_input {
                                self.config.audio.input_device =
                                    Some(selection.config.input_device_name.clone());
                                config_dirty = true;
                            }
                            self.start_audio_passthrough(selection.config);
                        }
                        Err(warn_msg) => {
                            tracing::warn!(
                                reason = %warn_msg,
                                "Áudio não iniciado automaticamente; vídeo seguirá normalmente."
                            );
                        }
                    }
                }

                if config_dirty {
                    self.schedule_config_save();
                }

                if self.pending_usb_rescan {
                    self.pending_usb_rescan = false;
                    self.start_hardware_scan_with_reason(ctx, ScanReason::UsbEvent);
                }
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.scan_rx = None;
                tracing::warn!(
                    "Canal da thread de scan de hardware foi desconectado inesperadamente."
                );
                self.scan_state = HardwareScanState::Ready {
                    video_devices: Vec::new(),
                    audio_inventory: AudioDeviceInventory::default(),
                    video_error: Some(
                        "Thread de descoberta de dispositivos encerrou antes de retornar dados."
                            .to_string(),
                    ),
                    audio_error: None,
                };
            }
        }
    }

    fn start_audio_passthrough(&mut self, config: AudioPassthroughConfig) {
        let Some(engine) = &self.audio_engine else {
            return;
        };

        let input_name = config.input_device_name.clone();
        tracing::info!(
            input = %input_name,
            output = config.output_device_name.as_deref().unwrap_or("(padrão WASAPI)"),
            buffer_ms = config.clamped_buffer_ms(),
            "Solicitando início do pipeline de áudio WASAPI."
        );

        match engine.start(config) {
            Ok(()) => {
                self.audio_started = true;
                self.audio_has_session = true;
                self.audio_active_input_name = Some(input_name);
                self.audio_reconnect.reset();
            }
            Err(err) => {
                let msg = format!("{err:#}");
                tracing::warn!(
                    error = %msg,
                    "Não foi possível iniciar o áudio WASAPI; vídeo continuará normalmente."
                );
                self.audio_status = AudioStatus::Error(msg);
            }
        }
    }

    fn poll_audio_status(&mut self, ctx: &egui::Context) {
        let Some(engine) = &self.audio_engine else {
            return;
        };
        let current = engine.status();
        if current != self.audio_status {
            match &current {
                AudioStatus::Running {
                    input_name,
                    output_name,
                    input_rate,
                    output_rate,
                    channels,
                    buffer_ms,
                } => {
                    tracing::info!(
                        input = %input_name,
                        output = %output_name,
                        input_rate,
                        output_rate,
                        channels,
                        buffer_ms,
                        "Áudio WASAPI ativo."
                    );
                    self.audio_started = true;
                    self.audio_has_session = true;
                    self.audio_active_input_name = Some(input_name.clone());
                    self.audio_reconnect.reset();
                }
                AudioStatus::Error(msg) => {
                    tracing::warn!(error = %msg, "Áudio WASAPI entrou em estado de erro.");
                    self.audio_started = false;
                    if self.audio_session_enabled
                        && self.audio_has_session
                        && self.audio_reconnect.remaining().is_none()
                    {
                        if let Some(delay) = self.audio_reconnect.schedule_retry() {
                            tracing::info!(
                                delay_secs = delay.as_secs(),
                                attempt = self.audio_reconnect.attempt_count(),
                                "Reconexão automática de áudio WASAPI agendada."
                            );
                            ctx.request_repaint_after(delay);
                        }
                    }
                }
                AudioStatus::Stopped => {
                    self.audio_started = false;
                }
            }
            self.audio_status = current;
        }
    }

    fn reset_audio_only(&mut self) {
        self.audio_reconnect.reset();
        if let Some(engine) = &self.audio_engine {
            tracing::info!("Audio Reset solicitado (Ctrl+R) sem interromper o vídeo.");
            engine.reset_audio();
        } else {
            tracing::debug!("Audio Reset ignorado (pipeline de áudio não inicializado).");
        }
    }

    fn apply_color_settings_live(&mut self) {
        let color_settings = self.config.color.to_video_color_settings();
        if let Some(cfg) = self.active_config.as_mut() {
            cfg.color_range = color_settings.color_range;
        }

        match self.mpv_engine.lock() {
            Ok(mut guard) => {
                if let Some(engine) = guard.as_mut() {
                    if let Err(err) = engine.set_color_settings(&color_settings) {
                        tracing::warn!(
                            error = %format!("{err:#}"),
                            "Falha ao aplicar ajustes de cor em tempo real no libmpv."
                        );
                    }
                }
            }
            Err(err) => {
                tracing::error!(error = %err, "Mutex do MpvEngine envenenado ao aplicar cor.");
            }
        }
    }

    fn apply_shader_preset_live(&mut self) {
        let preset = self.config.video.shader_preset.clone();
        let anti_aliasing = self.config.video.anti_aliasing;
        match self.mpv_engine.lock() {
            Ok(mut guard) => {
                if let Some(engine) = guard.as_mut() {
                    if let Err(err) = engine.set_post_processing(&preset, anti_aliasing) {
                        tracing::warn!(
                            error = %format!("{err:#}"),
                            preset = ?preset,
                            anti_aliasing,
                            "Falha ao aplicar pós-processamento GPU em tempo real no libmpv."
                        );
                    }
                }
            }
            Err(err) => {
                tracing::error!(error = %err, "Mutex do MpvEngine envenenado ao aplicar shader.");
            }
        }
    }

    fn apply_overscan_live(&mut self) {
        let overscan = clamp_overscan_percent(self.config.video.overscan_percent);
        self.config.video.overscan_percent = overscan;
        match self.mpv_engine.lock() {
            Ok(mut guard) => {
                if let Some(engine) = guard.as_mut() {
                    if let Err(err) = engine.set_overscan_percent(overscan) {
                        tracing::warn!(
                            error = %format!("{err:#}"),
                            overscan,
                            "Falha ao aplicar overscan em tempo real no libmpv."
                        );
                    }
                }
            }
            Err(err) => {
                tracing::error!(error = %err, "Mutex do MpvEngine envenenado ao aplicar overscan.");
            }
        }
    }

    fn apply_deinterlace_live(&mut self) {
        let mode = self.config.video.deinterlace;
        match self.mpv_engine.lock() {
            Ok(mut guard) => {
                if let Some(engine) = guard.as_mut() {
                    if let Err(err) = engine.set_deinterlace(mode) {
                        tracing::warn!(
                            error = %format!("{err:#}"),
                            mode = %mode,
                            "Falha ao aplicar deinterlace em tempo real no libmpv."
                        );
                    }
                }
            }
            Err(err) => {
                tracing::error!(error = %err, "Mutex do MpvEngine envenenado ao aplicar deinterlace.");
            }
        }
    }

    fn sync_window_title(&self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(window_title(
            self.always_on_top,
            self.is_recording,
            self.config.window.discord_friendly_title,
        )));
    }

    fn refresh_telemetry_now(&mut self) {
        if let Ok(guard) = self.mpv_engine.lock() {
            if let Some(engine) = guard.as_ref() {
                self.video_telemetry = engine.read_telemetry();
                self.is_recording = self.video_telemetry.is_recording;
            }
        }
        if let Some(audio) = &self.audio_engine {
            self.audio_telemetry = audio.telemetry();
        } else {
            self.audio_telemetry = AudioTelemetrySnapshot::default();
        }
        self.last_telemetry_poll = Some(Instant::now());
    }

    fn poll_telemetry(&mut self, ctx: &egui::Context) {
        if !self.config.window.show_telemetry
            && !self.config.window.show_fps_counter
            && !self.is_recording
        {
            return;
        }

        let now = Instant::now();
        let should_poll = self
            .last_telemetry_poll
            .is_none_or(|last| now.duration_since(last) >= TELEMETRY_POLL_INTERVAL);

        if should_poll {
            self.refresh_telemetry_now();
            ctx.request_repaint_after(TELEMETRY_POLL_INTERVAL);
        } else if let Some(last) = self.last_telemetry_poll {
            let remaining = TELEMETRY_POLL_INTERVAL.saturating_sub(now.duration_since(last));
            ctx.request_repaint_after(remaining);
        }
    }

    fn capture_screenshot_now(&mut self, ctx: &egui::Context) {
        if self.stream_state != StreamState::Active {
            self.toast
                .show_error("Nenhum vídeo ativo para capturar screenshot.");
            ctx.request_repaint();
            return;
        }

        let output_path = next_screenshot_path(self.config.media.screenshots_dir.as_deref());
        let file_label = output_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("screenshot.png")
            .to_string();

        let result = match self.mpv_engine.lock() {
            Ok(guard) => match guard.as_ref() {
                Some(engine) => engine.capture_screenshot(&output_path),
                None => Err(anyhow::anyhow!("Motor libmpv indisponível.")),
            },
            Err(err) => {
                tracing::error!(error = %err, "Mutex do MpvEngine envenenado ao capturar screenshot.");
                Err(anyhow::anyhow!(
                    "Falha interna de sincronização do motor de vídeo."
                ))
            }
        };

        match result {
            Ok(()) => {
                self.toast
                    .show_success(format!("Screenshot salva: {file_label}"));
            }
            Err(err) => {
                tracing::warn!(error = %format!("{err:#}"), "Falha ao capturar screenshot PNG.");
                self.toast
                    .show_error(format!("Erro ao salvar screenshot: {err}"));
            }
        }
        ctx.request_repaint();
    }

    fn toggle_recording(&mut self, ctx: &egui::Context) {
        if self.is_recording {
            let stop_res = match self.mpv_engine.lock() {
                Ok(mut guard) => match guard.as_mut() {
                    Some(engine) => engine.stop_recording(),
                    None => Ok(None),
                },
                Err(err) => {
                    tracing::error!(error = %err, "Mutex do MpvEngine envenenado ao parar gravação.");
                    Err(anyhow::anyhow!(
                        "Falha interna de sincronização do motor de vídeo."
                    ))
                }
            };

            self.is_recording = false;
            self.video_telemetry.is_recording = false;
            self.video_telemetry.recording_elapsed_secs = None;
            self.sync_window_title(ctx);

            match stop_res {
                Ok(Some(saved_path)) => {
                    let name = saved_path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("gravação.mkv");
                    self.toast.show_success(format!("Gravação salva: {name}"));
                }
                Ok(None) => {
                    self.toast.show_info("Gravação encerrada.");
                }
                Err(err) => {
                    tracing::warn!(error = %format!("{err:#}"), "Falha ao finalizar gravação.");
                    self.toast
                        .show_error(format!("Erro ao parar gravação: {err}"));
                }
            }
            ctx.request_repaint();
            return;
        }

        if self.stream_state != StreamState::Active {
            self.toast
                .show_error("Nenhum vídeo ativo para iniciar gravação.");
            ctx.request_repaint();
            return;
        }

        let output_path = next_recording_path(self.config.media.recordings_dir.as_deref());
        let file_label = output_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("record.mkv")
            .to_string();

        let start_res = match self.mpv_engine.lock() {
            Ok(mut guard) => match guard.as_mut() {
                Some(engine) => engine.start_recording(&output_path),
                None => Err(anyhow::anyhow!("Motor libmpv indisponível.")),
            },
            Err(err) => {
                tracing::error!(error = %err, "Mutex do MpvEngine envenenado ao iniciar gravação.");
                Err(anyhow::anyhow!(
                    "Falha interna de sincronização do motor de vídeo."
                ))
            }
        };

        match start_res {
            Ok(()) => {
                self.is_recording = true;
                self.refresh_telemetry_now();
                self.sync_window_title(ctx);
                self.toast
                    .show_info(format!("Gravação iniciada: {file_label}"));
            }
            Err(err) => {
                tracing::warn!(error = %format!("{err:#}"), "Falha ao iniciar gravação direta.");
                self.toast.show_error(format!("Erro ao gravar: {err}"));
            }
        }
        ctx.request_repaint();
    }

    fn stop_replay_engine(&mut self) {
        if let Ok(mut guard) = self.mpv_engine.lock() {
            if let Some(engine) = guard.as_mut() {
                engine.set_replay_sink(None);
            }
        }
        if let Some(audio) = &self.audio_engine {
            audio.disable_replay_tap();
        }
        self.replay_engine.stop();
        self.replay_active = false;
        self.replay_restart_due = None;
        self.replay_status = ReplayStatus::Stopped;
    }

    fn sync_replay_engine(&mut self) {
        let should_run = self.config.replay.enabled && self.stream_state == StreamState::Active;

        if should_run && !self.replay_active && !self.replay_start_failed {
            let audio_tap = if self.config.replay.include_audio && self.audio_session_enabled {
                self.audio_engine
                    .as_ref()
                    .and_then(AudioEngine::enable_replay_tap)
            } else {
                None
            };

            match self
                .replay_engine
                .start(self.config.replay.clone(), audio_tap)
            {
                Ok(sink) => {
                    match self.mpv_engine.lock() {
                        Ok(mut guard) => {
                            if let Some(engine) = guard.as_mut() {
                                engine.set_replay_sink(Some(sink));
                                self.replay_active = true;
                                self.replay_status = self.replay_engine.status();
                                self.last_replay_status_poll = Some(Instant::now());
                                tracing::info!(
                                    duration_secs = self.config.replay.duration_secs,
                                    bitrate_mbps = self.config.replay.bitrate_mbps,
                                    fps = self.config.replay.fps,
                                    include_audio = self.config.replay.include_audio,
                                    "Replay Buffer iniciado com sucesso."
                                );
                            } else {
                                if let Some(audio) = &self.audio_engine {
                                    audio.disable_replay_tap();
                                }
                                self.replay_engine.stop();
                                self.replay_start_failed = true;
                            }
                        }
                        Err(err) => {
                            tracing::error!(
                                error = %err,
                                "Mutex do MpvEngine envenenado ao acoplar sink do Replay Buffer."
                            );
                            if let Some(audio) = &self.audio_engine {
                                audio.disable_replay_tap();
                            }
                            self.replay_engine.stop();
                            self.replay_start_failed = true;
                        }
                    }
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    tracing::error!(error = %msg, "Falha ao iniciar Replay Buffer.");
                    if let Some(audio) = &self.audio_engine {
                        audio.disable_replay_tap();
                    }
                    self.replay_start_failed = true;
                    self.replay_status = ReplayStatus::Error(msg.clone());
                    self.toast
                        .show_error(format!("Erro no Replay Buffer: {msg}"));
                }
            }
        } else if !should_run && self.replay_active {
            tracing::info!("Encerrando Replay Buffer (desligado ou stream inativo).");
            self.stop_replay_engine();
        }
    }

    fn restart_replay_engine_only(&mut self) {
        self.replay_start_failed = false;
        self.replay_restart_due = None;
        if self.replay_active {
            self.stop_replay_engine();
        }
        self.sync_replay_engine();
    }

    fn trigger_save_replay_clip(&mut self, ctx: &egui::Context) {
        if !self.config.replay.enabled {
            self.toast
                .show_info("Replay Buffer desligado — ative em Tab > Replay Buffer");
            ctx.request_repaint();
            return;
        }
        if self.clip_save_in_progress {
            self.toast
                .show_info("Salvamento de clipe já em andamento...");
            ctx.request_repaint();
            return;
        }
        if !self.replay_active {
            self.toast
                .show_error("Nenhum vídeo ativo para salvar clipe.");
            ctx.request_repaint();
            return;
        }

        let Some(client) = self.replay_engine.snapshot_client() else {
            self.toast
                .show_error("Motor de Replay Buffer indisponível.");
            ctx.request_repaint();
            return;
        };

        let duration_secs = self.config.replay.duration_secs;
        let output_path = next_clip_path(self.config.replay.clips_dir.as_deref());
        let (tx, rx) = mpsc::channel::<Result<ClipSaveSummary, String>>();
        let repaint_ctx = ctx.clone();

        let spawn_res = std::thread::Builder::new()
            .name("replay-save".to_string())
            .spawn(move || {
                let res = (|| -> anyhow::Result<ClipSaveSummary> {
                    let (snapshot, _pin_guard) =
                        client.snapshot_recent_with_flush(duration_secs)?;
                    stitch_segments_to_mp4(&snapshot.segments, &output_path)
                })()
                .map_err(|err| format!("{err:#}"));

                let _ = tx.send(res);
                repaint_ctx.request_repaint();
            });

        match spawn_res {
            Ok(_) => {
                self.clip_save_in_progress = true;
                self.clip_save_rx = Some(rx);
                self.toast.show_info(format!(
                    "Salvando últimos {}...",
                    format_rec_duration(u64::from(duration_secs))
                ));
            }
            Err(err) => {
                tracing::error!(error = %err, "Falha ao criar thread replay-save.");
                self.toast
                    .show_error(format!("Falha ao iniciar salvamento do clipe: {err}"));
            }
        }
        ctx.request_repaint();
    }

    fn open_clips_folder(&mut self, ctx: &egui::Context) {
        let dir = resolve_clips_dir(self.config.replay.clips_dir.as_deref());
        if let Err(err) = std::fs::create_dir_all(&dir) {
            tracing::warn!(
                path = %dir.display(),
                error = %err,
                "Falha ao criar pasta de clipes antes de abrir no Explorador."
            );
            self.toast
                .show_error(format!("Erro ao acessar pasta de clipes: {err}"));
            ctx.request_repaint();
            return;
        }

        if let Err(err) = std::process::Command::new("explorer").arg(&dir).spawn() {
            tracing::warn!(
                path = %dir.display(),
                error = %err,
                "Falha ao abrir pasta de clipes no Explorer."
            );
            self.toast
                .show_error(format!("Não foi possível abrir o Explorer: {err}"));
            ctx.request_repaint();
        }
    }

    fn poll_replay(&mut self, ctx: &egui::Context) {
        // 1. Aplica reinício debounceado quando duração/bitrate/fps/áudio mudam pelo slider
        if let Some(due) = self.replay_restart_due {
            let now = Instant::now();
            if now >= due {
                self.replay_restart_due = None;
                if self.config.replay.enabled && self.stream_state == StreamState::Active {
                    self.restart_replay_engine_only();
                }
            } else {
                ctx.request_repaint_after(due.saturating_duration_since(now));
            }
        }

        // 2. Consome resultado assíncrono do remux de clipe (thread replay-save)
        if let Some(rx) = &self.clip_save_rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.clip_save_rx = None;
                    self.clip_save_in_progress = false;
                    match result {
                        Ok(summary) => {
                            let file_name = summary
                                .path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("clip.mp4");
                            let dur_label =
                                format_rec_duration(summary.duration_secs.round().max(0.0) as u64);
                            let size_mb = summary.size_bytes as f64 / (1024.0 * 1024.0);
                            tracing::info!(
                                path = %summary.path.display(),
                                duration_secs = summary.duration_secs,
                                size_bytes = summary.size_bytes,
                                segments = summary.segment_count,
                                "Clipe do Replay Buffer salvo com sucesso."
                            );
                            self.toast.show_success(format!(
                                "Clipe salvo: {file_name} ({dur_label} • {size_mb:.1} MB)"
                            ));
                        }
                        Err(msg) => {
                            tracing::warn!(error = %msg, "Falha ao salvar clipe do Replay Buffer.");
                            self.toast
                                .show_error(format!("Erro ao salvar clipe: {msg}"));
                        }
                    }
                    ctx.request_repaint();
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.clip_save_rx = None;
                    self.clip_save_in_progress = false;
                    self.toast
                        .show_error("Salvamento do clipe foi interrompido inesperadamente.");
                    ctx.request_repaint();
                }
            }
        }

        // 3. Atualiza status do Replay Buffer com throttling (500 ms) para a pílula / drawer / telemetria
        if !self.replay_active {
            return;
        }
        let now = Instant::now();
        let should_poll = self
            .last_replay_status_poll
            .is_none_or(|last| now.duration_since(last) >= REPLAY_STATUS_POLL_INTERVAL);

        if should_poll {
            let next_status = self.replay_engine.status();
            if let ReplayStatus::Error(ref msg) = next_status {
                if !matches!(self.replay_status, ReplayStatus::Error(_)) {
                    self.toast
                        .show_error(format!("Replay Buffer interrompido: {msg}"));
                }
            }
            self.replay_status = next_status;
            self.last_replay_status_poll = Some(now);
            ctx.request_repaint_after(REPLAY_STATUS_POLL_INTERVAL);
        } else if let Some(last) = self.last_replay_status_poll {
            let remaining = REPLAY_STATUS_POLL_INTERVAL.saturating_sub(now.duration_since(last));
            ctx.request_repaint_after(remaining);
        }
    }

    fn refresh_custom_shaders(&mut self) {
        self.custom_shaders = list_custom_shaders();
    }

    fn build_profile_snapshot(&self, name: String) -> ConsoleProfile {
        let mut video = self.config.video.clone();
        if let Some(active_cfg) = &self.active_config {
            if video.device_id.is_none() {
                video.device_id = Some(active_cfg.device_name.clone());
            }
            if video.device_friendly_name.is_none() {
                video.device_friendly_name = self.active_device_label.clone();
            }
            if video.width.is_none() {
                video.width = Some(active_cfg.width);
            }
            if video.height.is_none() {
                video.height = Some(active_cfg.height);
            }
            if video.fps.is_none() {
                video.fps = Some(active_cfg.fps);
            }
            if video.pixel_format.is_none() {
                video.pixel_format = Some(active_cfg.pixel_format.clone());
            }
        }
        video.aspect_ratio = self.aspect_ratio;

        ConsoleProfile {
            name,
            video: video.sanitized(),
            color: self.config.color.sanitized(),
            audio: self.config.audio.clone().sanitized(),
        }
    }

    fn apply_profile_changes(&mut self, ctx: &egui::Context, diff: ProfileDiff) {
        // 1. Ajustes instantâneos em tempo real (sem reiniciar vídeo ou áudio)
        self.aspect_ratio = self.config.video.aspect_ratio;
        self.apply_color_settings_live();
        self.apply_shader_preset_live();
        self.apply_overscan_live();
        self.apply_deinterlace_live();

        if let Some(audio) = &self.audio_engine {
            audio.set_volume(self.config.audio.volume);
            audio.set_muted(self.config.audio.muted);
            audio.set_buffer_ms(self.config.audio.buffer_ms);
            audio.set_delay_offset_ms(self.config.audio.delay_offset_ms);
        }

        // 2. Reinicia stream de vídeo somente se hardware ou formato tiver mudado
        if diff.video_stream_changed && self.mpv_init_error.is_none() {
            let video_devices_opt = match &self.scan_state {
                HardwareScanState::Ready { video_devices, .. } => Some(video_devices.clone()),
                HardwareScanState::Scanning => None,
            };

            if let Some(video_devices) = video_devices_opt {
                let outcome = resolve_video_selection(
                    &video_devices,
                    &self.config,
                    &LaunchOverrides::default(),
                );
                match outcome {
                    VideoResolutionOutcome::Selected {
                        friendly_name,
                        config: video_cfg,
                        ..
                    } => {
                        self.idle_message = None;
                        self.video_reconnect.reset();
                        self.open_stream(friendly_name, video_cfg);
                    }
                    VideoResolutionOutcome::SavedDeviceMissing { saved_label } => {
                        self.stop_video_stream();
                        self.video_reconnect.reset();
                        self.stream_state = StreamState::Idle;
                        self.idle_message = Some(format!(
                            "Placa '{saved_label}' do perfil não encontrada — conecte o cabo USB ou pressione F5"
                        ));
                    }
                    VideoResolutionOutcome::NoDevicesAvailable
                    | VideoResolutionOutcome::FilterNotMatched { .. } => {}
                }
            }
        }

        // 3. Reconfigura pipeline WASAPI somente se enabled ou dispositivos de áudio mudaram
        if diff.audio_enabled_changed || diff.audio_devices_changed {
            self.audio_session_enabled = self.config.audio.enabled;
            if !self.audio_session_enabled {
                if let Some(audio) = &self.audio_engine {
                    audio.stop();
                }
                self.audio_started = false;
                self.audio_has_session = false;
                self.audio_active_input_name = None;
                self.audio_reconnect.reset();
                self.audio_status = AudioStatus::Stopped;
            } else if self.ensure_audio_engine() {
                if let Some(cfg) = self.resolve_audio_config_for_ui_enable() {
                    self.start_audio_passthrough(cfg);
                }
            }
        }

        ctx.request_repaint();
    }

    fn open_stream(&mut self, device_label: String, config: MpvVideoConfig) {
        if let Some(init_err) = &self.mpv_init_error {
            self.stream_state = StreamState::Error(init_err.clone());
            return;
        }

        let color_settings = self.config.color.to_video_color_settings();
        let shader_preset = self.config.video.shader_preset.clone();
        let anti_aliasing = self.config.video.anti_aliasing;
        let overscan_percent = self.config.video.overscan_percent;
        let deinterlace_mode = self.config.video.deinterlace;

        let open_res = match self.mpv_engine.lock() {
            Ok(mut guard) => match guard.as_mut() {
                Some(engine) => {
                    let res = engine.open_device(&config);
                    if res.is_ok() {
                        if let Err(color_err) = engine.set_color_settings(&color_settings) {
                            tracing::warn!(
                                error = %format!("{color_err:#}"),
                                "Falha ao aplicar ajustes de cor salvos no libmpv."
                            );
                        }
                        if let Err(shader_err) =
                            engine.set_post_processing(&shader_preset, anti_aliasing)
                        {
                            tracing::warn!(
                                error = %format!("{shader_err:#}"),
                                "Falha ao aplicar pós-processamento GPU salvo no libmpv."
                            );
                        }
                        if let Err(overscan_err) = engine.set_overscan_percent(overscan_percent) {
                            tracing::warn!(
                                error = %format!("{overscan_err:#}"),
                                "Falha ao aplicar overscan salvo no libmpv."
                            );
                        }
                        if let Err(deint_err) = engine.set_deinterlace(deinterlace_mode) {
                            tracing::warn!(
                                error = %format!("{deint_err:#}"),
                                "Falha ao aplicar deinterlace salvo no libmpv."
                            );
                        }
                    }
                    res
                }
                None => Err(anyhow::anyhow!(
                    "Motor libmpv não está disponível nesta sessão."
                )),
            },
            Err(err) => {
                tracing::error!(error = %err, "Mutex do MpvEngine envenenado ao abrir dispositivo.");
                Err(anyhow::anyhow!(
                    "Falha interna de sincronização do motor de vídeo."
                ))
            }
        };

        self.active_device_label = Some(device_label);
        self.active_config = Some(config.clone());

        match open_res {
            Ok(()) => {
                self.video_size = (config.width, config.height);
                self.replay_start_failed = false;
                self.stream_state = StreamState::Connecting;
            }
            Err(err) => {
                let msg = format!("{err:#}");
                tracing::error!(error = %msg, "Falha ao abrir dispositivo no libmpv.");
                self.stream_state = StreamState::Error(msg);
                if self.mpv_init_error.is_none() && self.video_reconnect.remaining().is_none() {
                    let _ = self.video_reconnect.schedule_retry();
                }
            }
        }
    }

    /// Reinicia vídeo E áudio (atalho `R` sem modificadores — Seção 5 do SPEC).
    fn restart_video_and_audio(&mut self, ctx: &egui::Context) {
        self.video_reconnect.reset();
        self.audio_reconnect.reset();

        if self.mpv_init_error.is_none() {
            if let (Some(label), Some(cfg)) = (
                self.active_device_label.clone(),
                self.active_config.clone(),
            ) {
                tracing::info!(device = %label, "Reiniciando vídeo e áudio (R).");
                self.idle_message = None;
                self.open_stream(label, cfg);
            } else {
                tracing::info!(
                    "Nenhum stream de vídeo ativo para reiniciar; disparando rescan de hardware."
                );
                self.start_hardware_scan(ctx);
            }
        }

        if let Some(audio) = &self.audio_engine {
            audio.reset_audio();
        }
    }

    fn apply_borderless_monitor_bounds(&self, ctx: &egui::Context) {
        let window_center = ctx.input(|i| {
            i.viewport()
                .outer_rect
                .or(i.viewport().inner_rect)
                .map(|r| {
                    let c = r.center();
                    (c.x, c.y)
                })
        });
        let monitor_rect =
            current_monitor_rect_logical(ctx.pixels_per_point(), window_center).or_else(|| {
                ctx.input(|i| i.viewport().monitor_size).map(|size| MonitorRect {
                    x: 0.0,
                    y: 0.0,
                    width: size.x,
                    height: size.y,
                })
            });

        ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(false));
        if let Some(rect) = monitor_rect {
            tracing::debug!(
                x = rect.x,
                y = rect.y,
                width = rect.width,
                height = rect.height,
                "Aplicando limites do monitor atual para Tela Cheia em Janela."
            );
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
                rect.x, rect.y,
            )));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                rect.width,
                rect.height,
            )));
        }
    }

    fn set_display_mode(&mut self, ctx: &egui::Context, new_mode: DisplayMode) {
        let prev_mode = self.display_mode;
        if prev_mode == new_mode {
            return;
        }

        // Salva tamanho e posição da janela antes de sair de `Windowed`.
        if prev_mode == DisplayMode::Windowed {
            if let Some(inner) = ctx.input(|i| i.viewport().inner_rect) {
                let w = inner.width();
                let h = inner.height();
                if w.is_finite() && h.is_finite() && w >= 640.0 && h >= 360.0 {
                    self.config.window.last_window_size = Some([w, h]);
                    self.last_observed_windowed_size = Some([w, h]);
                }
            }
            if let Some(outer) = ctx.input(|i| i.viewport().outer_rect) {
                if outer.min.x.is_finite() && outer.min.y.is_finite() {
                    self.last_window_outer_pos = Some([outer.min.x, outer.min.y]);
                }
            }
        }

        self.display_mode = new_mode;
        self.config.window.display_mode = new_mode;
        if new_mode.is_fullscreen_like() {
            self.config.window.preferred_fullscreen_mode = new_mode;
        }
        self.borderless_apply_frames = 0;

        tracing::info!(
            from = %prev_mode,
            to = %new_mode,
            "Alterando modo de exibição da janela."
        );

        match new_mode {
            DisplayMode::Windowed => {
                if prev_mode == DisplayMode::Fullscreen {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(true));
                let restore = self.config.window.last_window_size.unwrap_or([1280.0, 720.0]);
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                    restore[0], restore[1],
                )));
                if let Some(pos) = self.last_window_outer_pos {
                    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
                        pos[0], pos[1],
                    )));
                }
            }
            DisplayMode::BorderlessWindowed => {
                if prev_mode == DisplayMode::Fullscreen {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                    // Reaplica bounds no(s) frame(s) seguintes após o SO concluir saída do fullscreen nativo.
                    self.borderless_apply_frames = 2;
                }
                self.apply_borderless_monitor_bounds(ctx);
            }
            DisplayMode::Fullscreen => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
            }
        }

        self.schedule_config_save();
        ctx.request_repaint();
    }

    fn toggle_display_mode_hotkey(&mut self, ctx: &egui::Context) {
        let target = if self.display_mode == DisplayMode::Windowed {
            self.config.window.preferred_fullscreen_mode
        } else {
            DisplayMode::Windowed
        };
        self.set_display_mode(ctx, target);
    }

    fn track_windowed_size(&mut self, ctx: &egui::Context) {
        if self.display_mode != DisplayMode::Windowed {
            return;
        }
        let (minimized, maximized, inner_rect) = ctx.input(|i| {
            let vp = i.viewport();
            (
                vp.minimized.unwrap_or(false),
                vp.maximized.unwrap_or(false),
                vp.inner_rect,
            )
        });
        if minimized || maximized {
            return;
        }
        let Some(rect) = inner_rect else {
            return;
        };
        let w = rect.width();
        let h = rect.height();
        if !w.is_finite() || !h.is_finite() || w < 640.0 || h < 360.0 {
            return;
        }

        let current = [w, h];
        match self.last_observed_windowed_size {
            None => {
                self.last_observed_windowed_size = Some(current);
            }
            Some([prev_w, prev_h]) => {
                if (w - prev_w).abs() >= 2.0 || (h - prev_h).abs() >= 2.0 {
                    self.last_observed_windowed_size = Some(current);
                    self.config.window.last_window_size = Some(current);
                    self.schedule_config_save();
                }
            }
        }
    }

    fn update_wakelock(&mut self) {
        let should_keep_awake =
            self.config.window.prevent_sleep && self.stream_state == StreamState::Active;
        self.wake_lock.set_active(should_keep_awake);
    }

    fn poll_reconnect_timers(&mut self, ctx: &egui::Context) {
        // 1. Reconexão automática de vídeo (perda de sinal HDMI / erro de stream)
        if self.video_reconnect.poll_ready() {
            if self.mpv_init_error.is_none() && matches!(self.stream_state, StreamState::Error(_)) {
                if let (Some(label), Some(cfg)) = (
                    self.active_device_label.clone(),
                    self.active_config.clone(),
                ) {
                    tracing::info!(
                        device = %label,
                        attempt = self.video_reconnect.attempt_count(),
                        "Executando tentativa automática de reconexão de vídeo."
                    );
                    self.open_stream(label, cfg);
                }
            }
        } else if let Some(remaining) = self.video_reconnect.remaining() {
            ctx.request_repaint_after(remaining.min(Duration::from_millis(250)));
        }

        // 2. Reconexão automática de áudio WASAPI
        if self.audio_reconnect.poll_ready() {
            if self.audio_session_enabled
                && self.audio_has_session
                && matches!(self.audio_status, AudioStatus::Error(_))
            {
                if let Some(audio) = &self.audio_engine {
                    tracing::info!(
                        attempt = self.audio_reconnect.attempt_count(),
                        "Executando tentativa automática de reconexão de áudio WASAPI."
                    );
                    audio.reset_audio();
                }
            }
        } else if let Some(remaining) = self.audio_reconnect.remaining() {
            ctx.request_repaint_after(remaining.min(Duration::from_millis(500)));
        }
    }

    fn toggle_always_on_top(&mut self, ctx: &egui::Context) {
        self.always_on_top = !self.always_on_top;
        self.config.window.always_on_top = self.always_on_top;
        self.schedule_config_save();
        let level = if self.always_on_top {
            egui::WindowLevel::AlwaysOnTop
        } else {
            egui::WindowLevel::Normal
        };
        tracing::debug!(
            always_on_top = self.always_on_top,
            "Alternando modo Sempre no Topo."
        );
        ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
        self.sync_window_title(ctx);
    }

    fn poll_mpv_events(&mut self, ctx: &egui::Context) {
        let events = match self.mpv_engine.lock() {
            Ok(mut guard) => match guard.as_mut() {
                Some(engine) => engine.poll_events(),
                None => return,
            },
            Err(err) => {
                tracing::error!(error = %err, "Mutex do MpvEngine envenenado ao consultar eventos.");
                self.stream_state = StreamState::Error(
                    "Falha interna de sincronização do motor de vídeo.".to_string(),
                );
                return;
            }
        };

        for event in events {
            match event {
                MpvEventSummary::StartFile => {
                    tracing::debug!("libmpv: StartFile");
                    if !matches!(self.stream_state, StreamState::Active) {
                        self.stream_state = StreamState::Connecting;
                    }
                }
                MpvEventSummary::VideoReady { width, height } => {
                    let was_active = matches!(self.stream_state, StreamState::Active);
                    if width > 0 && height > 0 {
                        self.video_size = (width, height);
                    }
                    tracing::info!(
                        width = self.video_size.0,
                        height = self.video_size.1,
                        "Stream de vídeo ativo."
                    );
                    self.idle_message = None;
                    self.video_reconnect.reset();
                    self.stream_state = StreamState::Active;
                    if !was_active {
                        self.apply_color_settings_live();
                        self.apply_overscan_live();
                    }
                }
                MpvEventSummary::EndFile { reason, is_error } => {
                    if self.is_recording {
                        if let Ok(mut guard) = self.mpv_engine.lock() {
                            if let Some(engine) = guard.as_mut() {
                                let _ = engine.stop_recording();
                            }
                        }
                        self.is_recording = false;
                        self.video_telemetry.is_recording = false;
                        self.video_telemetry.recording_elapsed_secs = None;
                        self.sync_window_title(ctx);
                        self.toast
                            .show_info("Gravação encerrada (stream finalizado).");
                    }
                    if is_error {
                        tracing::warn!(reason = %reason, "Stream libmpv encerrado com erro.");
                        self.stream_state = StreamState::Error(reason);
                        if self.active_config.is_some()
                            && self.mpv_init_error.is_none()
                            && self.video_reconnect.remaining().is_none()
                        {
                            if let Some(delay) = self.video_reconnect.schedule_retry() {
                                tracing::info!(
                                    delay_secs = delay.as_secs(),
                                    attempt = self.video_reconnect.attempt_count(),
                                    "Sinal perdido; reconexão automática de vídeo agendada."
                                );
                                ctx.request_repaint_after(delay);
                            }
                        }
                    } else {
                        tracing::info!(reason = %reason, "Stream libmpv encerrado.");
                        if !matches!(self.stream_state, StreamState::Error(_)) {
                            self.stream_state = StreamState::Idle;
                        }
                    }
                }
            }
        }
    }

    fn advance_overlay_animation(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        let dt = now
            .duration_since(self.last_frame_instant)
            .as_secs_f32()
            .clamp(0.0, 0.1);
        self.last_frame_instant = now;

        let target = if self.overlay_open { 1.0_f32 } else { 0.0_f32 };
        let diff = target - self.overlay_progress;
        if diff.abs() > 1e-4 {
            let step = dt / OVERLAY_ANIMATION_SECS.max(0.05);
            if diff.abs() <= step {
                self.overlay_progress = target;
            } else {
                self.overlay_progress =
                    (self.overlay_progress + diff.signum() * step).clamp(0.0, 1.0);
            }
            if self.overlay_progress > 0.0 && self.overlay_progress < 1.0 {
                ctx.request_repaint();
            }
        } else {
            self.overlay_progress = target;
        }
    }

    fn update_cursor_visibility(&mut self, ctx: &egui::Context) {
        let (pointer_pos, any_pointer_event) = ctx.input(|i| {
            let pos = i.pointer.hover_pos().or_else(|| i.pointer.interact_pos());
            let clicked = i.pointer.any_pressed() || i.pointer.any_released();
            let scrolled = i.raw_scroll_delta != egui::Vec2::ZERO;
            (pos, clicked || scrolled)
        });

        let moved = pointer_pos.is_some() && pointer_pos != self.last_pointer_pos;
        if moved || any_pointer_event {
            self.last_pointer_pos = pointer_pos;
            self.last_mouse_activity = Instant::now();
        }

        let overlay_active = self.overlay_open || self.overlay_progress > 0.0;
        let should_be_visible = if overlay_active || self.stream_state != StreamState::Active {
            true
        } else {
            let elapsed = self.last_mouse_activity.elapsed();
            if elapsed >= CURSOR_AUTO_HIDE_DELAY {
                false
            } else {
                ctx.request_repaint_after(CURSOR_AUTO_HIDE_DELAY.saturating_sub(elapsed));
                true
            }
        };

        if should_be_visible != self.cursor_visible {
            self.cursor_visible = should_be_visible;
            ctx.send_viewport_cmd(egui::ViewportCommand::CursorVisible(should_be_visible));
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let (os_fullscreen, close_requested, minimized) = ctx.input(|i| {
            let vp = i.viewport();
            (
                vp.fullscreen,
                vp.close_requested(),
                vp.minimized.unwrap_or(false),
            )
        });
        if !close_requested && !minimized && os_fullscreen != self.last_observed_os_fullscreen {
            let prev = self.last_observed_os_fullscreen;
            self.last_observed_os_fullscreen = os_fullscreen;
            if let (Some(was_fs), Some(now_fs)) = (prev, os_fullscreen) {
                if was_fs && !now_fs && self.display_mode == DisplayMode::Fullscreen {
                    self.display_mode = DisplayMode::Windowed;
                    self.config.window.display_mode = DisplayMode::Windowed;
                    self.schedule_config_save();
                } else if !was_fs && now_fs && self.display_mode != DisplayMode::Fullscreen {
                    self.display_mode = DisplayMode::Fullscreen;
                    self.config.window.display_mode = DisplayMode::Fullscreen;
                    self.config.window.preferred_fullscreen_mode = DisplayMode::Fullscreen;
                    self.schedule_config_save();
                }
            }
        }

        if ctx.wants_keyboard_input() {
            return;
        }

        // Consome Tab antes dos widgets para evitar que o egui desvie o atalho para foco.
        let tab_toggled = ctx.input_mut(|i| {
            let tab = i.consume_key(egui::Modifiers::NONE, egui::Key::Tab);
            let f1 = i.consume_key(egui::Modifiers::NONE, egui::Key::F1);
            tab || f1
        });

        if tab_toggled {
            self.overlay_open = !self.overlay_open;
            if self.overlay_open {
                self.refresh_custom_shaders();
            }
            self.last_frame_instant = Instant::now();
            self.last_mouse_activity = Instant::now();
            tracing::debug!(overlay_open = self.overlay_open, "Alternando overlay Tab/F1.");
            ctx.request_repaint();
            return;
        }

        let reset_overscan_pressed =
            ctx.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, egui::Key::Num0));

        let (
            toggle_fullscreen,
            toggle_always_on_top,
            escape_pressed,
            rescan_pressed,
            telemetry_pressed,
            record_pressed,
            replay_save_pressed,
            screenshot_pressed,
            audio_reset_pressed,
            restart_all_pressed,
            toggle_mute_pressed,
            cycle_aspect_pressed,
            vol_up_pressed,
            vol_down_pressed,
            delay_dec_pressed,
            delay_inc_pressed,
            ctrl_scroll_steps,
        ) = ctx.input(|i| {
            let no_mods = !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.shift;
            let alt_only = i.modifiers.alt && !i.modifiers.ctrl;
            let ctrl_only = i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.shift;

            let alt_enter = alt_only && i.key_pressed(egui::Key::Enter);
            let f11 = no_mods && i.key_pressed(egui::Key::F11);
            let ctrl_t = ctrl_only && i.key_pressed(egui::Key::T);
            let esc = i.key_pressed(egui::Key::Escape);
            let f5 = no_mods && i.key_pressed(egui::Key::F5);
            let f3 = no_mods && i.key_pressed(egui::Key::F3);
            let f9 = no_mods && i.key_pressed(egui::Key::F9);
            let f10 = no_mods && i.key_pressed(egui::Key::F10);
            let f12 = no_mods && i.key_pressed(egui::Key::F12);
            let ctrl_r = ctrl_only && i.key_pressed(egui::Key::R);
            let plain_r = no_mods && i.key_pressed(egui::Key::R);
            let mute_m = no_mods && i.key_pressed(egui::Key::M);
            let aspect_a = no_mods && i.key_pressed(egui::Key::A);
            let vol_up = no_mods && i.key_pressed(egui::Key::ArrowUp);
            let vol_down = no_mods && i.key_pressed(egui::Key::ArrowDown);

            let no_ctrl_alt = !i.modifiers.ctrl && !i.modifiers.alt;
            let open_bracket = no_ctrl_alt
                && (i.key_pressed(egui::Key::OpenBracket)
                    || i.events
                        .iter()
                        .any(|e| matches!(e, egui::Event::Text(t) if t == "[")));
            let close_bracket = no_ctrl_alt
                && (i.key_pressed(egui::Key::CloseBracket)
                    || i.events
                        .iter()
                        .any(|e| matches!(e, egui::Event::Text(t) if t == "]")));

            // Ctrl + Scroll ajusta Crop/Overscan (±0.5%) quando o overlay lateral está fechado
            let mut scroll_steps = 0_i32;
            if !self.overlay_open && self.overlay_progress <= 0.01 && i.modifiers.ctrl && !i.modifiers.alt {
                for ev in &i.events {
                    if let egui::Event::MouseWheel { delta, .. } = ev {
                        if delta.y > 0.0 {
                            scroll_steps += 1;
                        } else if delta.y < 0.0 {
                            scroll_steps -= 1;
                        }
                    }
                }
                if scroll_steps == 0 && i.raw_scroll_delta.y.abs() > 0.0 {
                    scroll_steps = if i.raw_scroll_delta.y > 0.0 { 1 } else { -1 };
                }
            }

            (
                alt_enter || f11,
                ctrl_t,
                esc,
                f5,
                f3,
                f9,
                f10,
                f12,
                ctrl_r,
                plain_r,
                mute_m,
                aspect_a,
                vol_up,
                vol_down,
                open_bracket,
                close_bracket,
                scroll_steps,
            )
        });

        let mut config_dirty = false;

        // Esc: fecha o overlay primeiro; se já fechado e em modo Tela Cheia / Borderless, volta para Janela.
        if escape_pressed {
            if self.overlay_open {
                self.overlay_open = false;
                self.last_frame_instant = Instant::now();
                ctx.request_repaint();
            } else if self.display_mode.is_fullscreen_like() {
                tracing::debug!(
                    from = %self.display_mode,
                    "Saindo de tela cheia para Janela via Esc."
                );
                self.set_display_mode(ctx, DisplayMode::Windowed);
            }
        } else if toggle_fullscreen {
            self.toggle_display_mode_hotkey(ctx);
        }

        if toggle_always_on_top {
            self.toggle_always_on_top(ctx);
        }

        if rescan_pressed {
            self.refresh_custom_shaders();
            self.start_hardware_scan(ctx);
        }

        if telemetry_pressed {
            self.config.window.show_telemetry = !self.config.window.show_telemetry;
            if self.config.window.show_telemetry {
                self.refresh_telemetry_now();
            }
            config_dirty = true;
            tracing::info!(
                show_telemetry = self.config.window.show_telemetry,
                "HUD de telemetria alternado (F3)."
            );
            ctx.request_repaint();
        }

        if screenshot_pressed {
            self.capture_screenshot_now(ctx);
        }

        if record_pressed {
            self.toggle_recording(ctx);
        }

        if replay_save_pressed {
            self.trigger_save_replay_clip(ctx);
        }

        if audio_reset_pressed {
            self.reset_audio_only();
        } else if restart_all_pressed {
            self.restart_video_and_audio(ctx);
        }

        if toggle_mute_pressed {
            if let Some(audio) = &self.audio_engine {
                let muted = audio.toggle_mute();
                self.config.audio.muted = muted;
                config_dirty = true;
                tracing::info!(muted, "Mute de áudio alternado (M).");
            }
        }

        if vol_up_pressed || vol_down_pressed {
            if let Some(audio) = &self.audio_engine {
                let delta = if vol_up_pressed {
                    VOLUME_STEP
                } else {
                    -VOLUME_STEP
                };
                let next_vol = ((audio.volume() + delta) * 100.0).round() / 100.0;
                audio.set_volume(next_vol);
                self.config.audio.volume = audio.volume();
                config_dirty = true;
                tracing::info!(
                    volume_pct = (audio.volume() * 100.0).round() as u32,
                    "Volume de áudio ajustado."
                );
            }
        }

        if delay_dec_pressed || delay_inc_pressed {
            if let Some(audio) = &self.audio_engine {
                let delta = if delay_inc_pressed {
                    DELAY_NUDGE_STEP_MS
                } else {
                    -DELAY_NUDGE_STEP_MS
                };
                let offset_ms = audio.nudge_delay_ms(delta);
                let effective_ms = audio.effective_target_ms();
                self.config.audio.delay_offset_ms = offset_ms;
                config_dirty = true;
                tracing::info!(
                    delay_offset_ms = offset_ms,
                    effective_target_ms = effective_ms,
                    "Delay fino de áudio ajustado."
                );
            }
        }

        if cycle_aspect_pressed {
            self.aspect_ratio = self.aspect_ratio.next();
            self.config.video.aspect_ratio = self.aspect_ratio;
            config_dirty = true;
            tracing::info!(
                aspect_ratio = %self.aspect_ratio,
                "Proporção do vídeo alterada (A)."
            );
            ctx.request_repaint();
        }

        if reset_overscan_pressed {
            if self.config.video.overscan_percent.abs() > 1e-4 {
                self.config.video.overscan_percent = 0.0;
                self.apply_overscan_live();
                config_dirty = true;
                tracing::info!("Crop/Overscan resetado para 0.0% (Ctrl+0).");
                ctx.request_repaint();
            }
        } else if ctrl_scroll_steps != 0 {
            let next_raw =
                self.config.video.overscan_percent + (ctrl_scroll_steps as f32) * OVERSCAN_SCROLL_STEP;
            let next_snapped = clamp_overscan_percent((next_raw * 2.0).round() / 2.0);
            if (next_snapped - self.config.video.overscan_percent).abs() > 1e-4 {
                self.config.video.overscan_percent = next_snapped;
                self.apply_overscan_live();
                config_dirty = true;
                tracing::info!(
                    overscan_percent = next_snapped,
                    "Crop/Overscan ajustado (Ctrl+Scroll)."
                );
                ctx.request_repaint();
            }
        }

        if config_dirty {
            self.schedule_config_save();
        }
    }

    fn apply_ui_actions(&mut self, ctx: &egui::Context, actions: Vec<UiAction>) {
        let mut config_dirty = false;

        for action in actions {
            match action {
                UiAction::CloseOverlay => {
                    if self.overlay_open {
                        self.overlay_open = false;
                        self.last_frame_instant = Instant::now();
                        ctx.request_repaint();
                    }
                }
                UiAction::RescanDevices => {
                    self.refresh_custom_shaders();
                    self.start_hardware_scan(ctx);
                }
                UiAction::SelectVideoFormat {
                    device_id,
                    friendly_name,
                    width,
                    height,
                    fps,
                    pixel_format,
                } => {
                    let clean_id = device_id.trim().to_string();
                    self.config.video.device_id =
                        (!clean_id.is_empty()).then_some(clean_id.clone());
                    self.config.video.device_friendly_name = Some(friendly_name.clone());
                    self.config.video.width = Some(width);
                    self.config.video.height = Some(height);
                    self.config.video.fps = Some(fps);
                    self.config.video.pixel_format = Some(pixel_format.clone());
                    config_dirty = true;

                    let dshow_target = if clean_id.is_empty() {
                        friendly_name.clone()
                    } else {
                        clean_id
                    };

                    let mpv_cfg = MpvVideoConfig {
                        device_name: dshow_target,
                        width,
                        height,
                        fps,
                        pixel_format,
                        color_range: self.config.color.color_range,
                    };
                    self.idle_message = None;
                    self.video_reconnect.reset();
                    self.open_stream(friendly_name, mpv_cfg);
                }
                UiAction::SetAspectRatio(ratio) => {
                    self.aspect_ratio = ratio;
                    self.config.video.aspect_ratio = ratio;
                    config_dirty = true;
                    tracing::info!(aspect_ratio = %ratio, "Proporção alterada via painel.");
                    ctx.request_repaint();
                }
                UiAction::SetShaderPreset(preset) => {
                    self.config.video.shader_preset = preset.sanitized();
                    self.apply_shader_preset_live();
                    config_dirty = true;
                    ctx.request_repaint();
                }
                UiAction::SetAntiAliasing(enabled) => {
                    self.config.video.anti_aliasing = enabled;
                    self.apply_shader_preset_live();
                    config_dirty = true;
                    tracing::info!(
                        anti_aliasing = enabled,
                        "Anti-Serrilhado (FXAA) atualizado em tempo real na GPU."
                    );
                    ctx.request_repaint();
                }
                UiAction::SetOverscanPercent(pct) => {
                    let clean = clamp_overscan_percent((pct * 2.0).round() / 2.0);
                    self.config.video.overscan_percent = clean;
                    self.apply_overscan_live();
                    config_dirty = true;
                    ctx.request_repaint();
                }
                UiAction::SetDeinterlace(mode) => {
                    self.config.video.deinterlace = mode;
                    self.apply_deinterlace_live();
                    config_dirty = true;
                    ctx.request_repaint();
                }
                UiAction::ApplyProfile(name) => {
                    if let Some(diff) = self.config.apply_profile(&name) {
                        tracing::info!(
                            profile = %name,
                            video_stream_changed = diff.video_stream_changed,
                            audio_devices_changed = diff.audio_devices_changed,
                            "Perfil de console aplicado."
                        );
                        self.apply_profile_changes(ctx, diff);
                        config_dirty = true;
                    }
                }
                UiAction::SaveCurrentAsProfile(raw_name) => {
                    let clean_name = raw_name.trim().to_string();
                    if !clean_name.is_empty() {
                        let snapshot = self.build_profile_snapshot(clean_name.clone());
                        self.config.upsert_profile(snapshot);
                        self.config.active_profile = Some(clean_name.clone());
                        config_dirty = true;
                        tracing::info!(profile = %clean_name, "Novo perfil de console salvo.");
                    }
                }
                UiAction::UpdateActiveProfile => {
                    if let Some(active_name) = self.config.active_profile.clone() {
                        let snapshot = self.build_profile_snapshot(active_name.clone());
                        self.config.upsert_profile(snapshot);
                        config_dirty = true;
                        tracing::info!(profile = %active_name, "Perfil de console atualizado.");
                    }
                }
                UiAction::DeleteProfile(name) => {
                    if self.config.delete_profile(&name) {
                        config_dirty = true;
                        tracing::info!(profile = %name, "Perfil de console excluído.");
                    }
                }
                UiAction::UpdateColorSettings(new_color) => {
                    self.config.color = new_color.sanitized();
                    self.apply_color_settings_live();
                    config_dirty = true;
                }
                UiAction::ResetColorSettings => {
                    self.config.color = ColorConfig::default();
                    self.apply_color_settings_live();
                    config_dirty = true;
                    tracing::info!("Ajustes de cor resetados para o padrão.");
                }
                UiAction::SetAudioEnabled(enabled) => {
                    self.config.audio.enabled = enabled;
                    self.audio_session_enabled = enabled;
                    config_dirty = true;

                    if !enabled {
                        if let Some(audio) = &self.audio_engine {
                            audio.stop();
                        }
                        self.audio_started = false;
                        self.audio_has_session = false;
                        self.audio_active_input_name = None;
                        self.audio_reconnect.reset();
                        self.audio_status = AudioStatus::Stopped;
                    } else if self.ensure_audio_engine() {
                        let start_cfg = self.resolve_audio_config_for_ui_enable();
                        if let Some(cfg) = start_cfg {
                            self.start_audio_passthrough(cfg);
                        }
                    }
                    if self.replay_active && self.config.replay.include_audio {
                        self.restart_replay_engine_only();
                    }
                }
                UiAction::SelectAudioDevices { input, output } => {
                    self.config.audio.input_device = input.clone();
                    self.config.audio.output_device = output.clone();
                    config_dirty = true;

                    if self.audio_session_enabled && self.ensure_audio_engine() {
                        if let Some(input_name) = input {
                            if let Some(audio) = &self.audio_engine {
                                if let Err(err) = audio.switch_devices(input_name.clone(), output) {
                                    tracing::warn!(
                                        error = %format!("{err:#}"),
                                        "Falha ao alternar dispositivos de áudio WASAPI."
                                    );
                                } else {
                                    self.audio_started = true;
                                    self.audio_has_session = true;
                                    self.audio_active_input_name = Some(input_name);
                                    self.audio_reconnect.reset();
                                }
                            }
                        } else if let Some(audio) = &self.audio_engine {
                            audio.stop();
                            self.audio_started = false;
                            self.audio_has_session = false;
                            self.audio_active_input_name = None;
                            self.audio_reconnect.reset();
                        }
                    }
                }
                UiAction::SetVolume(vol) => {
                    let clamped = clamp_volume(vol);
                    self.config.audio.volume = clamped;
                    if let Some(audio) = &self.audio_engine {
                        audio.set_volume(clamped);
                    }
                    config_dirty = true;
                }
                UiAction::ToggleMute => {
                    let next_muted = if let Some(audio) = &self.audio_engine {
                        audio.toggle_mute()
                    } else {
                        !self.config.audio.muted
                    };
                    self.config.audio.muted = next_muted;
                    config_dirty = true;
                }
                UiAction::SetAudioBufferMs(ms) => {
                    let clamped = clamp_buffer_ms(ms);
                    self.config.audio.buffer_ms = clamped;
                    if let Some(audio) = &self.audio_engine {
                        audio.set_buffer_ms(clamped);
                    }
                    config_dirty = true;
                }
                UiAction::SetAudioDelayOffsetMs(offset_ms) => {
                    let clamped = clamp_delay_offset_ms(offset_ms);
                    self.config.audio.delay_offset_ms = clamped;
                    if let Some(audio) = &self.audio_engine {
                        audio.set_delay_offset_ms(clamped);
                    }
                    config_dirty = true;
                }
                UiAction::ResetAudio => {
                    self.audio_reconnect.reset();
                    self.reset_audio_only();
                }
                UiAction::RestartStream => {
                    self.restart_video_and_audio(ctx);
                }
                UiAction::SetDisplayMode(mode) => {
                    self.set_display_mode(ctx, mode);
                }
                UiAction::SetTheme(mode) => {
                    if self.config.window.theme != mode {
                        self.config.window.theme = mode;
                        let next_palette = UiPalette::resolve(mode, system_is_dark(ctx));
                        apply_theme(ctx, &next_palette);
                        self.applied_palette = Some(next_palette);
                        config_dirty = true;
                        tracing::info!(theme = %mode, "Tema da interface alterado em tempo real.");
                        ctx.request_repaint();
                    }
                }
                UiAction::ToggleAlwaysOnTop => {
                    self.toggle_always_on_top(ctx);
                }
                UiAction::SetPreventSleep(enabled) => {
                    self.config.window.prevent_sleep = enabled;
                    self.update_wakelock();
                    config_dirty = true;
                    tracing::info!(prevent_sleep = enabled, "Preferência de Wake Lock atualizada.");
                }
                UiAction::SetAutoReconnect(enabled) => {
                    self.config.window.auto_reconnect = enabled;
                    self.video_reconnect.set_enabled(enabled);
                    self.audio_reconnect.set_enabled(enabled);
                    config_dirty = true;
                    tracing::info!(
                        auto_reconnect = enabled,
                        "Preferência de reconexão automática atualizada."
                    );
                }
                UiAction::ToggleTelemetry => {
                    self.config.window.show_telemetry = !self.config.window.show_telemetry;
                    if self.config.window.show_telemetry {
                        self.refresh_telemetry_now();
                    }
                    config_dirty = true;
                    ctx.request_repaint();
                }
                UiAction::SetShowFpsCounter(enabled) => {
                    self.config.window.show_fps_counter = enabled;
                    if enabled {
                        self.refresh_telemetry_now();
                    }
                    config_dirty = true;
                    tracing::info!(
                        show_fps_counter = enabled,
                        "Contador de FPS compacto atualizado."
                    );
                    ctx.request_repaint();
                }
                UiAction::CaptureScreenshot => {
                    self.capture_screenshot_now(ctx);
                }
                UiAction::ToggleRecording => {
                    self.toggle_recording(ctx);
                }
                UiAction::SetDiscordFriendlyTitle(enabled) => {
                    self.config.window.discord_friendly_title = enabled;
                    self.sync_window_title(ctx);
                    config_dirty = true;
                    tracing::info!(
                        discord_friendly_title = enabled,
                        "Preferência de título limpo para Discord atualizada."
                    );
                }
                UiAction::CheckForUpdates => {
                    self.start_update_check(ctx, false);
                }
                UiAction::StartUpdateDownload => {
                    self.start_update_download(ctx);
                }
                UiAction::SetAutoCheckUpdates(enabled) => {
                    self.config.window.auto_check_updates = enabled;
                    if !enabled {
                        self.startup_update_check_at = None;
                    }
                    config_dirty = true;
                    tracing::info!(
                        auto_check_updates = enabled,
                        "Preferência de verificação automática de atualizações alterada."
                    );
                }
                UiAction::SetReplayEnabled(enabled) => {
                    self.config.replay.enabled = enabled;
                    self.replay_start_failed = false;
                    self.replay_restart_due = None;
                    config_dirty = true;
                    tracing::info!(enabled, "Replay Buffer alternado pelo usuário.");
                    self.sync_replay_engine();
                    if enabled && self.replay_active {
                        self.toast.show_info(format!(
                            "Replay Buffer ativado ({} • {} fps)",
                            format_rec_duration(u64::from(self.config.replay.duration_secs)),
                            self.config.replay.fps
                        ));
                    } else if !enabled {
                        self.toast.show_info("Replay Buffer desativado.");
                    }
                    ctx.request_repaint();
                }
                UiAction::UpdateReplayConfig(new_replay) => {
                    let clean = new_replay.sanitized();
                    let prev = self.config.replay.clone();
                    let encoder_changed = prev.duration_secs != clean.duration_secs
                        || prev.bitrate_mbps != clean.bitrate_mbps
                        || prev.fps != clean.fps
                        || prev.include_audio != clean.include_audio;
                    self.config.replay = clean;
                    self.replay_start_failed = false;
                    config_dirty = true;

                    if encoder_changed && self.config.replay.enabled && self.replay_active {
                        self.replay_restart_due =
                            Some(Instant::now() + REPLAY_CONFIG_RESTART_DEBOUNCE);
                        ctx.request_repaint_after(REPLAY_CONFIG_RESTART_DEBOUNCE);
                    }
                }
                UiAction::SaveReplayClip => {
                    self.trigger_save_replay_clip(ctx);
                }
                UiAction::OpenClipsFolder => {
                    self.open_clips_folder(ctx);
                }
            }
        }

        if config_dirty {
            self.schedule_config_save();
        }
    }

    fn resolve_audio_config_for_ui_enable(&self) -> Option<AudioPassthroughConfig> {
        let HardwareScanState::Ready {
            audio_inventory, ..
        } = &self.scan_state
        else {
            return None;
        };

        let input_name = self
            .config
            .audio
            .input_device
            .clone()
            .or_else(|| {
                self.active_device_label.as_deref().and_then(|video_name| {
                    suggest_audio_input_for_video(video_name, &audio_inventory.inputs)
                        .map(|d| d.name.clone())
                })
            })
            .or_else(|| audio_inventory.inputs.first().map(|d| d.name.clone()))?;

        Some(AudioPassthroughConfig {
            input_device_name: input_name,
            output_device_name: self.config.audio.output_device.clone(),
            target_buffer_ms: self.config.audio.buffer_ms,
        })
    }

    fn paint_video_canvas(&self, ui: &mut egui::Ui) {
        if !self.gl_ready
            || !matches!(
                self.stream_state,
                StreamState::Active | StreamState::Connecting
            )
        {
            return;
        }

        let rect = ui.available_rect_before_wrap();
        if !rect.is_positive() {
            return;
        }

        let engine_arc = Arc::clone(&self.mpv_engine);
        let (video_w, video_h) = self.video_size;
        let aspect_ratio = self.aspect_ratio;
        let integer_scaling = self.config.video.shader_preset.is_integer_scaling();

        let callback = egui::PaintCallback {
            rect,
            callback: Arc::new(eframe::egui_glow::CallbackFn::new(move |info, _painter| {
                let vp = info.viewport_in_pixels();
                if vp.width_px <= 0 || vp.height_px <= 0 {
                    return;
                }

                let (rx, ry, rw, rh) = compute_video_rect_ex(
                    vp.width_px as f32,
                    vp.height_px as f32,
                    video_w,
                    video_h,
                    aspect_ratio,
                    integer_scaling,
                );

                let dst_w = rw.round().max(0.0) as i32;
                let dst_h = rh.round().max(0.0) as i32;
                if dst_w <= 0 || dst_h <= 0 {
                    return;
                }

                let dst_x = vp.left_px + rx.round() as i32;
                let dst_y = vp.from_bottom_px + (vp.height_px - (ry + rh).round() as i32);

                let Ok(mut guard) = engine_arc.lock() else {
                    tracing::error!("Mutex do MpvEngine envenenado durante PaintCallback.");
                    return;
                };
                let Some(engine) = guard.as_mut() else {
                    return;
                };

                match engine.render_to_fbo_if_needed(dst_w as u32, dst_h as u32) {
                    Ok(rendered_new_frame) => {
                        if rendered_new_frame {
                            engine.capture_replay_frame_if_enabled();
                        }
                    }
                    Err(err) => {
                        tracing::error!(error = %format!("{err:#}"), "Erro ao renderizar quadro libmpv no FBO.");
                        return;
                    }
                }

                if engine.has_rendered_frame() {
                    if let Err(err) = engine.blit_to_current_framebuffer(dst_x, dst_y, dst_w, dst_h)
                    {
                        tracing::error!(error = %format!("{err:#}"), "Erro no blit do FBO OpenGL.");
                    }
                }
            })),
        };

        ui.painter().add(callback);
    }

    fn render_status_overlay(&mut self, ctx: &egui::Context, palette: &UiPalette) {
        let muted_text = egui::Color32::from_gray(175);
        let subtle = egui::Color32::from_gray(120);

        let mut trigger_rescan = false;
        let mut trigger_restart = false;
        let mut trigger_open_settings = false;

        egui::Area::new(egui::Id::new("stream_status_overlay"))
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .interactable(true)
            .show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    if let Some(logo) = &self.brand_logo {
                        let logo_alpha = if matches!(self.stream_state, StreamState::Connecting) {
                            200_u8
                        } else {
                            115_u8
                        };
                        ui.add(
                            egui::Image::from_texture(logo)
                                .fit_to_exact_size(egui::Vec2::splat(76.0))
                                .rounding(egui::Rounding::same(RADIUS_PANEL))
                                .tint(egui::Color32::from_rgba_unmultiplied(
                                    255, 255, 255, logo_alpha,
                                )),
                        );
                        ui.add_space(12.0);
                    }

                    let heading = if self.always_on_top {
                        format!("{APP_NAME}  •  Sempre no Topo")
                    } else {
                        APP_NAME.to_string()
                    };
                    ui.label(
                        egui::RichText::new(heading)
                            .size(21.0)
                            .strong()
                            .color(egui::Color32::from_rgb(0xEC, 0xEE, 0xF5)),
                    );

                    ui.add_space(10.0);

                    if !self.gl_ready {
                        ui.label(
                            egui::RichText::new(
                                "OpenGL (glow): erro — contexto OpenGL indisponível",
                            )
                            .size(12.5)
                            .color(palette.danger),
                        );
                        ui.add_space(6.0);
                    } else if let Some(info) = &self.gl_renderer_info {
                        ui.label(
                            egui::RichText::new(format!("OpenGL (glow): {info}"))
                                .size(11.5)
                                .color(subtle),
                        );
                        ui.add_space(8.0);
                    }

                    match &self.stream_state {
                        StreamState::Idle => {
                            if self.is_scanning() {
                                ui.add(egui::Spinner::new().size(16.0));
                                ui.add_space(4.0);
                                ui.label(
                                    egui::RichText::new("Escaneando dispositivos...")
                                        .size(13.5)
                                        .color(muted_text),
                                );
                            } else {
                                let msg = self.idle_message.as_deref().unwrap_or(
                                    "Nenhuma placa de captura detectada — conecte o cabo USB ou pressione F5 para reescanear",
                                );
                                ui.label(egui::RichText::new(msg).size(13.5).color(muted_text));
                            }
                        }
                        StreamState::Connecting => {
                            ui.add(egui::Spinner::new().size(16.0));
                            ui.add_space(4.0);
                            let label = self
                                .active_device_label
                                .as_deref()
                                .unwrap_or("dispositivo de captura");
                            ui.label(
                                egui::RichText::new(format!("Conectando a {label}..."))
                                    .size(13.5)
                                    .color(palette.accent),
                            );
                        }
                        StreamState::Active => {}
                        StreamState::Error(msg) => {
                            ui.label(egui::RichText::new(msg).size(13.5).color(palette.danger));
                            if let Some(remaining) = self.video_reconnect.remaining() {
                                let secs = remaining.as_secs_f32().ceil().max(1.0) as u64;
                                ui.add_space(4.0);
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Sinal perdido — reconectando em {secs}s... (R para tentar agora)"
                                    ))
                                    .size(12.5)
                                    .color(palette.warning),
                                );
                            }
                        }
                    }

                    if let HardwareScanState::Ready {
                        video_devices,
                        audio_inventory,
                        video_error,
                        audio_error,
                    } = &self.scan_state
                    {
                        ui.add_space(8.0);
                        let summary = format!(
                            "{} • Config: {}",
                            format_hardware_summary(video_devices, audio_inventory),
                            self.config_mode
                        );
                        ui.label(egui::RichText::new(summary).size(12.0).color(subtle));

                        if let Some(err) = video_error {
                            ui.label(
                                egui::RichText::new(format!("Erro DirectShow: {err}"))
                                    .size(12.0)
                                    .color(palette.danger),
                            );
                        }
                        if let Some(err) = audio_error {
                            ui.label(
                                egui::RichText::new(format!("Erro WASAPI: {err}"))
                                    .size(12.0)
                                    .color(palette.danger),
                            );
                        }
                    }

                    ui.add_space(14.0);

                    let scanning = self.is_scanning();
                    let can_restart = self.mpv_init_error.is_none() && self.active_config.is_some();

                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if keycap_button(
                            ui,
                            "status_btn_settings",
                            "Configurações",
                            Some("Tab"),
                            KeycapButtonTone::AccentSolid,
                            true,
                            egui::Vec2::ZERO,
                            palette,
                            1.0,
                        )
                        .clicked()
                        {
                            trigger_open_settings = true;
                        }

                        if keycap_button(
                            ui,
                            "status_btn_rescan",
                            if scanning {
                                "Escaneando..."
                            } else {
                                "Reescanear"
                            },
                            if scanning { None } else { Some("F5") },
                            KeycapButtonTone::Subtle,
                            !scanning,
                            egui::Vec2::ZERO,
                            palette,
                            1.0,
                        )
                        .clicked()
                        {
                            trigger_rescan = true;
                        }

                        if can_restart
                            && keycap_button(
                                ui,
                                "status_btn_retry",
                                "Tentar novamente",
                                Some("R"),
                                KeycapButtonTone::Subtle,
                                true,
                                egui::Vec2::ZERO,
                                palette,
                                1.0,
                            )
                            .clicked()
                        {
                            trigger_restart = true;
                        }
                    });

                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        ui.label(
                            egui::RichText::new("Pressione")
                                .size(11.5)
                                .color(subtle),
                        );
                        draw_keycap(ui, "Tab", palette);
                        ui.label(
                            egui::RichText::new("para abrir configurações e controles rápidos")
                                .size(11.5)
                                .color(subtle),
                        );
                    });
                });
            });

        if trigger_open_settings {
            self.overlay_open = true;
            self.refresh_custom_shaders();
            self.last_frame_instant = Instant::now();
            ctx.request_repaint();
        } else if trigger_rescan {
            self.start_hardware_scan(ctx);
        } else if trigger_restart {
            self.restart_video_and_audio(ctx);
        }
    }

    fn render_overlay_ui(&mut self, ctx: &egui::Context, palette: &UiPalette) {
        if self.overlay_progress <= 0.001 {
            return;
        }

        let (video_devices, audio_inventory): (&[VideoDeviceInfo], AudioDeviceInventory) =
            match &self.scan_state {
                HardwareScanState::Ready {
                    video_devices,
                    audio_inventory,
                    ..
                } => (video_devices.as_slice(), audio_inventory.clone()),
                HardwareScanState::Scanning => (&[], AudioDeviceInventory::default()),
            };

        let (audio_volume, audio_muted, audio_buffer_ms, audio_delay_offset_ms, audio_eff_ms) =
            if let Some(audio) = &self.audio_engine {
                (
                    audio.volume(),
                    audio.is_muted(),
                    audio.buffer_ms(),
                    audio.delay_offset_ms(),
                    audio.effective_target_ms(),
                )
            } else {
                (
                    self.config.audio.volume,
                    self.config.audio.muted,
                    self.config.audio.buffer_ms,
                    self.config.audio.delay_offset_ms,
                    effective_target_ms(
                        self.config.audio.buffer_ms,
                        self.config.audio.delay_offset_ms,
                    ),
                )
            };

        let active_device_id = self
            .active_config
            .as_ref()
            .map(|c| c.device_name.as_str())
            .or(self.config.video.device_id.as_deref());
        let active_width = self
            .active_config
            .as_ref()
            .map(|c| c.width)
            .or(self.config.video.width)
            .unwrap_or(self.video_size.0);
        let active_height = self
            .active_config
            .as_ref()
            .map(|c| c.height)
            .or(self.config.video.height)
            .unwrap_or(self.video_size.1);
        let active_fps = self
            .active_config
            .as_ref()
            .map(|c| c.fps)
            .or(self.config.video.fps)
            .unwrap_or(60.0);
        let active_pixel_format = self
            .active_config
            .as_ref()
            .map(|c| &c.pixel_format)
            .or(self.config.video.pixel_format.as_ref());

        let mut actions = Vec::new();

        let libmpv_origin_label = match self.libmpv_origin {
            Some(origin) => origin.label(),
            None => match self.runtime_bootstrap {
                RuntimeBootstrapState::Downloading { .. } | RuntimeBootstrapState::Verifying => {
                    "Baixando..."
                }
                RuntimeBootstrapState::Failed(_) => "Indisponível",
                RuntimeBootstrapState::Ready => "Não carregada",
            },
        };

        let drawer_state = SettingsDrawerState {
            brand_logo: self.brand_logo.as_ref(),
            config: &self.config,
            config_mode: self.config_mode,
            video_devices,
            audio_inventory: &audio_inventory,
            audio_status: &self.audio_status,
            audio_enabled: self.audio_session_enabled,
            audio_volume,
            audio_muted,
            audio_buffer_ms,
            audio_delay_offset_ms,
            audio_effective_target_ms: audio_eff_ms,
            active_device_id,
            active_device_friendly_name: self.active_device_label.as_deref(),
            active_width,
            active_height,
            active_fps,
            active_pixel_format,
            aspect_ratio: self.aspect_ratio,
            custom_shaders: &self.custom_shaders,
            display_mode: self.display_mode,
            always_on_top: self.always_on_top,
            prevent_sleep: self.config.window.prevent_sleep,
            auto_reconnect: self.config.window.auto_reconnect,
            wake_lock_active: self.wake_lock.is_active(),
            show_telemetry: self.config.window.show_telemetry,
            show_fps_counter: self.config.window.show_fps_counter,
            is_recording: self.is_recording,
            replay_status: &self.replay_status,
            clip_save_in_progress: self.clip_save_in_progress,
            stream_active: self.stream_state == StreamState::Active,
            discord_friendly_title: self.config.window.discord_friendly_title,
            current_version: env!("CARGO_PKG_VERSION"),
            libmpv_origin_label,
            auto_check_updates: self.config.window.auto_check_updates,
            update_status: &self.update_ui_status,
            is_scanning: self.is_scanning(),
        };

        render_settings_drawer(
            ctx,
            self.overlay_progress,
            palette,
            &drawer_state,
            &mut self.drawer_ui_state,
            &mut actions,
        );

        let hud_state = HudState {
            stream_state: &self.stream_state,
            active_device_name: self.active_device_label.as_deref(),
            active_video_config: self.active_config.as_ref(),
            video_size: self.video_size,
            active_profile: self.config.active_profile.as_deref(),
            profiles: &self.config.profiles,
            shader_preset: &self.config.video.shader_preset,
            anti_aliasing: self.config.video.anti_aliasing,
            overscan_percent: self.config.video.overscan_percent,
            audio_enabled: self.audio_session_enabled,
            audio_muted,
            always_on_top: self.always_on_top,
            display_mode: self.display_mode,
            preferred_fullscreen_mode: self.config.window.preferred_fullscreen_mode,
            show_telemetry: self.config.window.show_telemetry,
            is_recording: self.is_recording,
            replay_enabled: self.config.replay.enabled,
            clip_save_in_progress: self.clip_save_in_progress,
            available_update_version: self.available_release.as_ref().map(|r| r.version.as_str()),
            is_scanning: self.is_scanning(),
        };

        render_hud(
            ctx,
            self.overlay_progress,
            palette,
            &hud_state,
            &mut actions,
        );

        if !actions.is_empty() {
            self.apply_ui_actions(ctx, actions);
        }
    }
}

impl eframe::App for CaptureViewerApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 1.0]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let palette = UiPalette::resolve(self.config.window.theme, system_is_dark(ctx));
        if self.applied_palette != Some(palette) {
            apply_theme(ctx, &palette);
            self.applied_palette = Some(palette);
        }

        if self.borderless_apply_frames > 0 && self.display_mode == DisplayMode::BorderlessWindowed
        {
            self.borderless_apply_frames -= 1;
            self.apply_borderless_monitor_bounds(ctx);
            if self.borderless_apply_frames > 0 {
                ctx.request_repaint();
            }
        }

        self.poll_runtime_bootstrap(ctx);
        self.poll_updater(ctx);
        if let Some(err_msg) = self.config_saver.as_ref().and_then(ConfigSaver::take_last_error) {
            self.toast
                .show_error(format!("Não foi possível salvar config.json: {err_msg}"));
        }
        self.poll_usb_events(ctx);
        self.poll_hardware_scan(ctx);
        self.poll_mpv_events(ctx);
        self.poll_audio_status(ctx);
        self.sync_replay_engine();
        self.poll_replay(ctx);
        self.poll_reconnect_timers(ctx);
        self.handle_shortcuts(ctx);
        self.poll_telemetry(ctx);
        self.track_windowed_size(ctx);
        self.update_wakelock();
        self.advance_overlay_animation(ctx);
        self.update_cursor_visibility(ctx);

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(egui::Color32::BLACK))
            .show(ctx, |ui| {
                self.paint_video_canvas(ui);
            });

        if !matches!(self.runtime_bootstrap, RuntimeBootstrapState::Ready)
            && self.overlay_progress <= 0.001
        {
            self.render_runtime_bootstrap_overlay(ctx, &palette);
        } else if self.stream_state != StreamState::Active && self.overlay_progress <= 0.001 {
            self.render_status_overlay(ctx, &palette);
        }

        self.render_overlay_ui(ctx, &palette);

        if self.config.window.show_telemetry {
            let fallback_pixfmt = self
                .active_config
                .as_ref()
                .map(|c| c.pixel_format.to_string());
            let audio_muted = self
                .audio_engine
                .as_ref()
                .map(|a| a.is_muted())
                .unwrap_or(self.config.audio.muted);
            let input = TelemetryHudInput {
                video: &self.video_telemetry,
                fallback_video_size: self.video_size,
                fallback_pixel_format: fallback_pixfmt.as_deref(),
                audio: &self.audio_telemetry,
                audio_status: &self.audio_status,
                audio_enabled: self.audio_session_enabled,
                audio_muted,
                replay_status: &self.replay_status,
                overlay_progress: self.overlay_progress,
            };
            render_telemetry_hud(ctx, &palette, &input);
        } else if self.config.window.show_fps_counter {
            render_fps_counter(ctx, &palette, &self.video_telemetry, self.overlay_progress);
        }

        if self.is_recording {
            let elapsed = self.video_telemetry.recording_elapsed_secs.unwrap_or(0);
            render_recording_badge(ctx, &palette, elapsed, self.overlay_progress);
        }

        if let ReplayStatus::Buffering {
            buffered_secs,
            target_secs,
            ..
        } = self.replay_status
        {
            render_replay_badge(
                ctx,
                &palette,
                buffered_secs,
                target_secs,
                self.clip_save_in_progress,
                self.is_recording,
                self.overlay_progress,
            );
        }

        self.toast.render(ctx, &palette);
    }

    fn on_exit(&mut self, _gl: Option<&glow::Context>) {
        tracing::info!(
            path = %self.config_path.display(),
            "Encerrando CrabCapture; salvando config.json e liberando ReplayEngine/WakeLock/UsbMonitor/AudioEngine/MpvEngine."
        );

        // Persiste o snapshot mais recente de `self.config` ANTES de qualquer teardown de hardware.
        let saved_via_worker = match self.config_saver.take() {
            Some(mut saver) => {
                let res = saver.save_now(self.config.clone());
                saver.shutdown();
                if let Err(err) = res {
                    tracing::warn!(
                        path = %self.config_path.display(),
                        error = %format!("{err:#}"),
                        "Falha ao salvar config.json via ConfigSaver no on_exit; tentando gravação direta."
                    );
                    false
                } else {
                    true
                }
            }
            None => false,
        };
        if !saved_via_worker {
            if let Err(err) = save_config_atomic(&self.config_path, &self.config) {
                tracing::error!(
                    path = %self.config_path.display(),
                    error = %format!("{err:#}"),
                    "Falha final ao gravar config.json no encerramento."
                );
            }
        }

        self.stop_replay_engine();
        self.wake_lock.set_active(false);
        if let Some(mut monitor) = self.usb_monitor.take() {
            monitor.shutdown();
        }
        if let Some(mut audio) = self.audio_engine.take() {
            audio.shutdown();
        }
        match self.mpv_engine.lock() {
            Ok(mut guard) => {
                if let Some(mut engine) = guard.take() {
                    engine.shutdown();
                }
            }
            Err(err) => {
                tracing::error!(error = %err, "Mutex do MpvEngine envenenado durante on_exit.");
            }
        }
    }
}

fn init_mpv_engine_with_config(
    gl: Arc<glow::Context>,
    dll_path: &std::path::Path,
    ctx: &egui::Context,
    app_config: &AppConfig,
) -> anyhow::Result<MpvEngine> {
    preload_libmpv_dll(dll_path)?;

    let repaint_ctx = ctx.clone();
    let on_update: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        repaint_ctx.request_repaint();
    });

    let mut engine = MpvEngine::new(gl, on_update)?;
    if let Err(err) = engine.set_color_settings(&app_config.color.to_video_color_settings()) {
        tracing::warn!(
            error = %format!("{err:#}"),
            "Falha ao aplicar ajustes de cor iniciais no libmpv."
        );
    }
    if let Err(err) =
        engine.set_post_processing(&app_config.video.shader_preset, app_config.video.anti_aliasing)
    {
        tracing::warn!(
            error = %format!("{err:#}"),
            "Falha ao aplicar pós-processamento GPU inicial no libmpv."
        );
    }
    if let Err(err) = engine.set_overscan_percent(app_config.video.overscan_percent) {
        tracing::warn!(
            error = %format!("{err:#}"),
            "Falha ao aplicar overscan inicial no libmpv."
        );
    }
    if let Err(err) = engine.set_deinterlace(app_config.video.deinterlace) {
        tracing::warn!(
            error = %format!("{err:#}"),
            "Falha ao aplicar deinterlace inicial no libmpv."
        );
    }
    Ok(engine)
}

/// Título dinâmico da janela respeitando o modo "Título limpo para Discord".
///
/// Quando `discord_friendly_title == true`, mantém o título fixo em `"CrabCapture"` para evitar
/// que a captura de janela do Discord perca o foco ao alternar Sempre no Topo ou Gravação.
pub fn window_title(
    always_on_top: bool,
    is_recording: bool,
    discord_friendly_title: bool,
) -> String {
    if discord_friendly_title {
        return BASE_WINDOW_TITLE.to_string();
    }

    let mut title = BASE_WINDOW_TITLE.to_string();
    if is_recording {
        title.push_str(" [REC]");
    }
    if always_on_top {
        title.push_str(" [Sempre no Topo]");
    }
    title
}

fn find_audio_by_substring<'a>(
    devices: &'a [AudioDeviceInfo],
    substring: &str,
) -> Option<&'a AudioDeviceInfo> {
    let needle = substring.trim().to_lowercase();
    if needle.is_empty() {
        return None;
    }
    devices
        .iter()
        .find(|d| d.name.to_lowercase().contains(&needle))
}

fn find_audio_exact_or_ci<'a>(
    devices: &'a [AudioDeviceInfo],
    target_name: &str,
) -> Option<&'a AudioDeviceInfo> {
    let trimmed = target_name.trim();
    if trimmed.is_empty() {
        return None;
    }
    devices
        .iter()
        .find(|d| d.name == trimmed)
        .or_else(|| {
            let lower = trimmed.to_lowercase();
            devices.iter().find(|d| d.name.to_lowercase() == lower)
        })
}

fn resolve_audio_selection(
    selected_video_friendly_name: Option<&str>,
    inventory: &AudioDeviceInventory,
    app_config: &AppConfig,
    overrides: &LaunchOverrides,
) -> Option<Result<AudioSelection, String>> {
    if overrides.no_audio
        || (!app_config.audio.enabled && overrides.audio_in_filter.is_none())
        || inventory.inputs.is_empty()
    {
        return None;
    }

    let (input_device, should_persist_input) = if let Some(filter) = overrides
        .audio_in_filter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match find_audio_by_substring(&inventory.inputs, filter) {
            Some(found) => (found, false),
            None => {
                return Some(Err(format!(
                    "nenhuma entrada de áudio WASAPI encontrada contendo '{filter}'"
                )));
            }
        }
    } else if let Some(saved_input) = app_config.audio.input_device.as_deref() {
        if let Some(found) = find_audio_exact_or_ci(&inventory.inputs, saved_input) {
            (found, false)
        } else if let Some(video_name) = selected_video_friendly_name {
            tracing::warn!(
                saved_input = %saved_input,
                "Entrada de áudio salva não encontrada; tentando pareamento automático."
            );
            (
                suggest_audio_input_for_video(video_name, &inventory.inputs)?,
                false,
            )
        } else {
            return Some(Err(format!(
                "entrada de áudio salva '{saved_input}' não encontrada no sistema"
            )));
        }
    } else if let Some(video_name) = selected_video_friendly_name {
        let suggested = suggest_audio_input_for_video(video_name, &inventory.inputs)?;
        (suggested, true)
    } else {
        return None;
    };

    let output_device_name = if let Some(out_filter) = overrides
        .audio_out_filter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match find_audio_by_substring(&inventory.outputs, out_filter) {
            Some(found) => Some(found.name.clone()),
            None => {
                tracing::warn!(
                    filter = %out_filter,
                    "Saída de áudio solicitada via --audio-out não encontrada; usando saída padrão WASAPI."
                );
                None
            }
        }
    } else if let Some(saved_out) = app_config.audio.output_device.as_deref() {
        match find_audio_exact_or_ci(&inventory.outputs, saved_out) {
            Some(found) => Some(found.name.clone()),
            None => {
                tracing::warn!(
                    saved_output = %saved_out,
                    "Saída de áudio salva não encontrada; usando saída padrão WASAPI."
                );
                None
            }
        }
    } else {
        None
    };

    let target_buffer_ms = overrides
        .audio_buffer_ms
        .map(clamp_buffer_ms)
        .unwrap_or(app_config.audio.buffer_ms);

    Some(Ok(AudioSelection {
        config: AudioPassthroughConfig {
            input_device_name: input_device.name.clone(),
            output_device_name,
            target_buffer_ms,
        },
        should_persist_input,
    }))
}

fn resolve_video_selection(
    video_devices: &[VideoDeviceInfo],
    app_config: &AppConfig,
    overrides: &LaunchOverrides,
) -> VideoResolutionOutcome {
    let has_cli_device = overrides
        .device_filter
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());

    let has_cli_cap_override =
        overrides.width.is_some() || overrides.height.is_some() || overrides.fps.is_some();

    let saved_id = app_config.video.device_id.as_deref();
    let saved_friendly = app_config.video.device_friendly_name.as_deref();
    let has_saved_device = saved_id.is_some() || saved_friendly.is_some();

    if has_cli_device {
        let filter = overrides
            .device_filter
            .as_deref()
            .map(str::trim)
            .unwrap_or_default();
        let needle = filter.to_lowercase();
        let Some(device) = video_devices.iter().find(|dev| {
            dev.friendly_name.to_lowercase().contains(&needle)
                || dev
                    .dshow_alt_name
                    .as_deref()
                    .is_some_and(|alt| alt.to_lowercase().contains(&needle))
        }) else {
            return VideoResolutionOutcome::FilterNotMatched {
                filter: filter.to_string(),
            };
        };

        let cfg = build_video_config(device, None, app_config.color.color_range, overrides);
        return VideoResolutionOutcome::Selected {
            friendly_name: device.friendly_name.clone(),
            dshow_alt_name: device.dshow_alt_name.clone(),
            config: cfg,
            should_persist: false,
        };
    }

    if has_saved_device {
        if let Some(id) = saved_id {
            if let Some(device) = video_devices
                .iter()
                .find(|dev| dev.dshow_alt_name.as_deref() == Some(id))
            {
                let cfg = build_video_config(
                    device,
                    Some(&app_config.video),
                    app_config.color.color_range,
                    overrides,
                );
                return VideoResolutionOutcome::Selected {
                    friendly_name: device.friendly_name.clone(),
                    dshow_alt_name: device.dshow_alt_name.clone(),
                    config: cfg,
                    should_persist: false,
                };
            }
        }

        if let Some(name) = saved_friendly {
            let target_lower = name.to_lowercase();
            if let Some(device) = video_devices.iter().find(|dev| {
                dev.friendly_name == name || dev.friendly_name.to_lowercase() == target_lower
            }) {
                let cfg = build_video_config(
                    device,
                    Some(&app_config.video),
                    app_config.color.color_range,
                    overrides,
                );
                let id_changed = device.dshow_alt_name.as_deref() != saved_id;
                return VideoResolutionOutcome::Selected {
                    friendly_name: device.friendly_name.clone(),
                    dshow_alt_name: device.dshow_alt_name.clone(),
                    config: cfg,
                    should_persist: id_changed && !has_cli_cap_override,
                };
            }
        }

        let saved_label = saved_friendly
            .or(saved_id)
            .unwrap_or("dispositivo salvo")
            .to_string();
        return VideoResolutionOutcome::SavedDeviceMissing { saved_label };
    }

    let Some(device) = video_devices
        .iter()
        .find(|dev| dev.recommended_capability().is_some())
        .or_else(|| video_devices.first())
    else {
        return VideoResolutionOutcome::NoDevicesAvailable;
    };

    let cfg = build_video_config(device, None, app_config.color.color_range, overrides);
    VideoResolutionOutcome::Selected {
        friendly_name: device.friendly_name.clone(),
        dshow_alt_name: device.dshow_alt_name.clone(),
        config: cfg,
        should_persist: !has_cli_cap_override,
    }
}

fn match_saved_capability<'a>(
    device: &'a VideoDeviceInfo,
    saved: &crate::config::schema::VideoConfig,
) -> Option<(&'a VideoCapability, Option<f32>)> {
    let (Some(w), Some(h)) = (saved.width, saved.height) else {
        return None;
    };

    let fps_matches = |cap: &VideoCapability, target_fps: f32| {
        cap.max_fps + 0.5 >= target_fps && (cap.min_fps <= 0.0 || cap.min_fps - 0.5 <= target_fps)
    };

    let matching: Vec<&VideoCapability> = device
        .capabilities
        .iter()
        .filter(|cap| {
            cap.width == w
                && cap.height == h
                && saved.fps.is_none_or(|f| fps_matches(cap, f))
        })
        .collect();

    if matching.is_empty() {
        return None;
    }

    if let Some(saved_fmt) = &saved.pixel_format {
        if let Some(exact) = matching.iter().find(|cap| &cap.pixel_format == saved_fmt) {
            return Some((*exact, saved.fps));
        }
    }

    matching
        .into_iter()
        .min_by_key(|cap| cap.pixel_format.priority())
        .map(|cap| (cap, saved.fps))
}

fn build_video_config(
    device: &VideoDeviceInfo,
    saved_video: Option<&crate::config::schema::VideoConfig>,
    color_range: ColorRange,
    overrides: &LaunchOverrides,
) -> MpvVideoConfig {
    let has_cli_override =
        overrides.width.is_some() || overrides.height.is_some() || overrides.fps.is_some();

    let (chosen_cap, saved_fps_override): (Option<&VideoCapability>, Option<f32>) =
        if has_cli_override {
            let cap = device
                .capabilities
                .iter()
                .filter(|cap| {
                    overrides.width.is_none_or(|w| cap.width == w)
                        && overrides.height.is_none_or(|h| cap.height == h)
                        && overrides.fps.is_none_or(|f| {
                            cap.max_fps + 0.5 >= f
                                && (cap.min_fps <= 0.0 || cap.min_fps - 0.5 <= f)
                        })
                })
                .min_by_key(|cap| cap.pixel_format.priority())
                .or_else(|| device.recommended_capability());
            (cap, None)
        } else if let Some(saved) = saved_video {
            if let Some((cap, fps_opt)) = match_saved_capability(device, saved) {
                (Some(cap), fps_opt)
            } else {
                (device.recommended_capability(), None)
            }
        } else {
            (device.recommended_capability(), None)
        };

    let mut cfg = match chosen_cap {
        Some(cap) => MpvVideoConfig::from_device_and_capability(device, cap, color_range),
        None => MpvVideoConfig {
            device_name: preferred_dshow_device_name(device),
            width: saved_video.and_then(|s| s.width).unwrap_or(1920),
            height: saved_video.and_then(|s| s.height).unwrap_or(1080),
            fps: saved_video.and_then(|s| s.fps).unwrap_or(60.0),
            pixel_format: saved_video
                .and_then(|s| s.pixel_format.clone())
                .unwrap_or_else(|| PixelFormat::Other(String::new())),
            color_range,
        },
    };

    if let Some(fps) = saved_fps_override.filter(|f| f.is_finite() && *f > 0.0) {
        cfg.fps = fps;
    }

    if let Some(width) = overrides.width.filter(|w| *w > 0) {
        cfg.width = width;
    }
    if let Some(height) = overrides.height.filter(|h| *h > 0) {
        cfg.height = height;
    }
    if let Some(fps) = overrides.fps.filter(|f| f.is_finite() && *f > 0.0) {
        cfg.fps = fps;
    }

    cfg
}

fn format_hardware_summary(
    video_devices: &[VideoDeviceInfo],
    audio_inventory: &AudioDeviceInventory,
) -> String {
    format!(
        "Hardware detectado: {} vídeo • {} entradas / {} saídas de áudio",
        video_devices.len(),
        audio_inventory.inputs.len(),
        audio_inventory.outputs.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_devices() -> Vec<VideoDeviceInfo> {
        vec![
            VideoDeviceInfo {
                friendly_name: "Integrated Webcam".to_string(),
                device_path: None,
                dshow_alt_name: Some("@device_pnp_cam1".to_string()),
                capabilities: vec![VideoCapability {
                    width: 1280,
                    height: 720,
                    min_fps: 30.0,
                    max_fps: 30.0,
                    default_fps: 30.0,
                    pixel_format: PixelFormat::Mjpeg,
                }],
            },
            VideoDeviceInfo {
                friendly_name: "USB3.0 Capture Card".to_string(),
                device_path: None,
                dshow_alt_name: Some("@device_pnp_cap2".to_string()),
                capabilities: vec![
                    VideoCapability {
                        width: 1920,
                        height: 1080,
                        min_fps: 30.0,
                        max_fps: 60.0,
                        default_fps: 60.0,
                        pixel_format: PixelFormat::Nv12,
                    },
                    VideoCapability {
                        width: 1280,
                        height: 720,
                        min_fps: 30.0,
                        max_fps: 60.0,
                        default_fps: 60.0,
                        pixel_format: PixelFormat::Yuy2,
                    },
                ],
            },
        ]
    }

    #[test]
    fn window_title_reflects_discord_mode_recording_and_always_on_top() {
        // Modo Discord ativo: título permanece fixo em "CrabCapture"
        assert_eq!(window_title(false, false, true), "CrabCapture");
        assert_eq!(window_title(true, true, true), "CrabCapture");

        // Modo Discord desativado: reflete [REC] e [Sempre no Topo]
        assert_eq!(window_title(false, false, false), "CrabCapture");
        assert_eq!(
            window_title(true, false, false),
            "CrabCapture [Sempre no Topo]"
        );
        assert_eq!(
            window_title(true, true, false),
            "CrabCapture [REC] [Sempre no Topo]"
        );
    }

    #[test]
    fn hardware_summary_formats_device_counts() {
        let summary = format_hardware_summary(&[], &AudioDeviceInventory::default());
        assert_eq!(
            summary,
            "Hardware detectado: 0 vídeo • 0 entradas / 0 saídas de áudio"
        );
    }

    #[test]
    fn device_selection_respects_cli_filter_and_overrides() {
        let devices = sample_devices();
        let cfg = AppConfig::default();
        let overrides = LaunchOverrides {
            device_filter: Some("capture".to_string()),
            width: Some(1280),
            height: Some(720),
            fps: Some(60.0),
            ..Default::default()
        };

        let outcome = resolve_video_selection(&devices, &cfg, &overrides);
        assert!(matches!(outcome, VideoResolutionOutcome::Selected { .. }));
        if let VideoResolutionOutcome::Selected {
            friendly_name,
            config,
            should_persist,
            ..
        } = outcome
        {
            assert_eq!(friendly_name, "USB3.0 Capture Card");
            assert_eq!(config.device_name, "@device_pnp_cap2");
            assert_eq!(config.width, 1280);
            assert_eq!(config.height, 720);
            assert_eq!(config.pixel_format, PixelFormat::Yuy2);
            assert!(!should_persist);
        }
    }

    #[test]
    fn smart_autostart_matches_saved_id_friendly_fallback_and_missing_state() {
        let devices = sample_devices();

        let mut cfg = AppConfig::default();
        cfg.video.device_id = Some("@device_pnp_cap2".to_string());
        cfg.video.device_friendly_name = Some("USB3.0 Capture Card".to_string());
        cfg.video.width = Some(1280);
        cfg.video.height = Some(720);
        cfg.video.fps = Some(60.0);
        cfg.video.pixel_format = Some(PixelFormat::Yuy2);

        let outcome = resolve_video_selection(&devices, &cfg, &LaunchOverrides::default());
        if let VideoResolutionOutcome::Selected {
            friendly_name,
            config,
            should_persist,
            ..
        } = outcome
        {
            assert_eq!(friendly_name, "USB3.0 Capture Card");
            assert_eq!(config.width, 1280);
            assert_eq!(config.height, 720);
            assert_eq!(config.pixel_format, PixelFormat::Yuy2);
            assert!(!should_persist);
        } else {
            panic!("esperado VideoResolutionOutcome::Selected");
        }

        cfg.video.device_id = Some("@device_pnp_old_port".to_string());
        let moved = resolve_video_selection(&devices, &cfg, &LaunchOverrides::default());
        assert!(matches!(
            moved,
            VideoResolutionOutcome::Selected {
                should_persist: true,
                ..
            }
        ));

        cfg.video.device_id = Some("@device_pnp_elgato".to_string());
        cfg.video.device_friendly_name = Some("Elgato HD60 X".to_string());
        let missing = resolve_video_selection(&devices, &cfg, &LaunchOverrides::default());
        assert_eq!(
            missing,
            VideoResolutionOutcome::SavedDeviceMissing {
                saved_label: "Elgato HD60 X".to_string()
            }
        );
    }
}
