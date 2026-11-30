#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

mod app;
mod audio;
mod capture;
mod config;
mod platform;
mod replay;
mod ui;

use anyhow::{Context, Result};
use app::{CaptureViewerApp, LaunchOverrides};
use audio::devices::{
    enumerate_audio_devices, suggest_audio_input_for_video, AudioDeviceInfo,
};
use audio::passthrough::clamp_buffer_ms;
use capture::device_enum::{enumerate_video_devices, VideoCapability, VideoDeviceInfo};
use clap::Parser;
use config::schema::DisplayMode;
use config::storage::{load_config, resolve_config_path};
use eframe::egui;
use serde::Serialize;
use tracing_subscriber::EnvFilter;

/// CrabCapture — visualizador nativo de baixa latência para placas de captura USB no Windows.
#[derive(Debug, Parser)]
#[command(name = "capture-viewer", version, about)]
struct Cli {
    /// Lista dispositivos de vídeo (DirectShow) e áudio (WASAPI) disponíveis.
    #[arg(long)]
    list_devices: bool,

    /// Emite a saída de `--list-devices` em formato JSON.
    #[arg(long, requires = "list_devices")]
    json: bool,

    /// Filtra a placa de captura de vídeo inicial por substring do nome (case-insensitive).
    #[arg(long, value_name = "SUBSTRING")]
    device: Option<String>,

    /// Sobrescreve a largura (em pixels) da capacidade recomendada ou salva.
    #[arg(long, value_name = "PIXELS")]
    width: Option<u32>,

    /// Sobrescreve a altura (em pixels) da capacidade recomendada ou salva.
    #[arg(long, value_name = "PIXELS")]
    height: Option<u32>,

    /// Sobrescreve a taxa de quadros (FPS) da capacidade recomendada ou salva.
    #[arg(long, value_name = "FPS")]
    fps: Option<f32>,

    /// Seleciona a entrada de áudio WASAPI por substring do nome (case-insensitive).
    #[arg(long, value_name = "SUBSTRING")]
    audio_in: Option<String>,

    /// Seleciona a saída de áudio WASAPI por substring do nome (case-insensitive).
    #[arg(long, value_name = "SUBSTRING")]
    audio_out: Option<String>,

    /// Sobrescreve a latência-alvo do buffer de áudio em milissegundos (clampada em 10..=50).
    #[arg(long, value_name = "MS")]
    audio_buffer_ms: Option<u32>,

    /// Inicia o aplicativo sem o pipeline de áudio WASAPI.
    #[arg(long)]
    no_audio: bool,
}

#[derive(Debug, Serialize)]
struct DeviceReport {
    video_devices: Vec<VideoDeviceInfo>,
    audio_inputs: Vec<AudioDeviceInfo>,
    audio_outputs: Vec<AudioDeviceInfo>,
}

/// Em builds `--release` no Windows (`windows_subsystem = "windows"`), tenta anexar ao console
/// do processo pai (PowerShell/CMD) para que `--list-devices` e `--help` imprimam normalmente.
/// Quando aberto por duplo clique na Área de Trabalho, falha silenciosamente sem abrir janela preta.
#[cfg(all(not(debug_assertions), target_os = "windows"))]
fn attach_parent_console_if_release() {
    use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

#[cfg(not(all(not(debug_assertions), target_os = "windows")))]
fn attach_parent_console_if_release() {}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("capture_viewer=info"));

    #[cfg(debug_assertions)]
    {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .with_target(false)
            .try_init();
    }

    #[cfg(not(debug_assertions))]
    {
        let log_dir = platform::runtime_bootstrap::local_capture_viewer_dir();
        let log_file = std::fs::create_dir_all(&log_dir)
            .and_then(|()| std::fs::File::create(log_dir.join("capture-viewer.log")));

        match log_file {
            Ok(file) => {
                let _ = tracing_subscriber::fmt()
                    .with_env_filter(filter)
                    .with_ansi(false)
                    .with_writer(std::sync::Mutex::new(file))
                    .with_target(false)
                    .try_init();
            }
            Err(_) => {
                let _ = tracing_subscriber::fmt()
                    .with_env_filter(filter)
                    .with_ansi(false)
                    .with_writer(std::io::stderr)
                    .with_target(false)
                    .try_init();
            }
        }
    }
}

fn format_fps(fps: f32) -> String {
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

fn format_fps_range(cap: &VideoCapability) -> String {
    if cap.min_fps > 0.0 && (cap.max_fps - cap.min_fps).abs() >= 0.5 {
        format!(
            "{}-{} fps",
            format_fps(cap.min_fps),
            format_fps(cap.max_fps)
        )
    } else if cap.max_fps > 0.0 {
        format!("{} fps", format_fps(cap.max_fps))
    } else if cap.default_fps > 0.0 {
        format!("{} fps", format_fps(cap.default_fps))
    } else {
        "fps indisponível".to_string()
    }
}

fn format_audio_config(device: &AudioDeviceInfo) -> String {
    match &device.default_config {
        Some(cfg) => format!(
            "{} Hz | {} ch | {}",
            cfg.sample_rate, cfg.channels, cfg.sample_format
        ),
        None => "configuração padrão indisponível".to_string(),
    }
}

fn print_video_section(video_devices: &[VideoDeviceInfo], audio_inputs: &[AudioDeviceInfo]) {
    println!("1. Dispositivos de Vídeo (DirectShow)");
    println!("=====================================");

    if video_devices.is_empty() {
        println!("Nenhum dispositivo de captura de vídeo DirectShow encontrado.");
        return;
    }

    for (idx, device) in video_devices.iter().enumerate() {
        println!("\n[{}] {}", idx + 1, device.friendly_name);
        println!(
            "  dshow_alt_name : {}",
            device.dshow_alt_name.as_deref().unwrap_or("(indisponível)")
        );

        if let Some(rec) = device.recommended_capability() {
            let ffmpeg_hint = match rec.pixel_format.dshow_ffmpeg_arg() {
                Some((k, v)) => format!(" ({k}={v})"),
                None => String::new(),
            };
            println!(
                "  Recomendado    : {}x{} @ {} [{}]{}",
                rec.width,
                rec.height,
                format_fps_range(rec),
                rec.pixel_format,
                ffmpeg_hint
            );
        } else {
            println!("  Recomendado    : (nenhuma capacidade de vídeo reportada)");
        }

        if let Some(suggested_audio) =
            suggest_audio_input_for_video(&device.friendly_name, audio_inputs)
        {
            println!(
                "  Áudio sugerido : {} ({})",
                suggested_audio.name,
                format_audio_config(suggested_audio)
            );
        }

        if device.capabilities.is_empty() {
            println!("  Capacidades    : (nenhuma capacidade de vídeo disponível)");
            continue;
        }

        println!("  Capacidades    :");
        println!("    {:<12} Formatos / FPS", "Resolução");

        let mut groups: Vec<((u32, u32), Vec<&VideoCapability>)> = Vec::new();
        for cap in &device.capabilities {
            let res = (cap.width, cap.height);
            if let Some((_, list)) = groups.iter_mut().find(|(r, _)| *r == res) {
                list.push(cap);
            } else {
                groups.push((res, vec![cap]));
            }
        }

        for ((width, height), caps) in groups {
            let res_label = format!("{width}x{height}");
            let entries: Vec<String> = caps
                .into_iter()
                .map(|cap| format!("{} ({})", cap.pixel_format, format_fps_range(cap)))
                .collect();
            println!("    {res_label:<12} {}", entries.join(", "));
        }
    }
}

fn print_audio_section(title: &str, devices: &[AudioDeviceInfo], empty_message: &str) {
    println!("\n{title}");
    println!("{}", "=".repeat(title.chars().count()));

    if devices.is_empty() {
        println!("{empty_message}");
        return;
    }

    for (idx, device) in devices.iter().enumerate() {
        let default_tag = if device.is_default { " [DEFAULT]" } else { "" };
        println!("[{}] {}{}", idx + 1, device.name, default_tag);
        println!("    {}", format_audio_config(device));
    }
}

fn print_device_report(report: &DeviceReport) {
    print_video_section(&report.video_devices, &report.audio_inputs);
    print_audio_section(
        "2. Entradas de Áudio (WASAPI)",
        &report.audio_inputs,
        "Nenhuma entrada de áudio WASAPI encontrada.",
    );
    print_audio_section(
        "3. Saídas de Áudio (WASAPI)",
        &report.audio_outputs,
        "Nenhuma saída de áudio WASAPI encontrada.",
    );
}

fn run_list_devices(as_json: bool) -> Result<()> {
    tracing::debug!(
        json = as_json,
        "Enumerando dispositivos de vídeo DirectShow e áudio WASAPI"
    );

    let video_devices =
        enumerate_video_devices().context("falha ao enumerar dispositivos de vídeo DirectShow")?;
    let audio_inventory =
        enumerate_audio_devices().context("falha ao enumerar dispositivos de áudio WASAPI")?;

    let report = DeviceReport {
        video_devices,
        audio_inputs: audio_inventory.inputs,
        audio_outputs: audio_inventory.outputs,
    };

    if as_json {
        let serialized = serde_json::to_string_pretty(&report)
            .context("falha ao serializar relatório de dispositivos para JSON")?;
        println!("{serialized}");
    } else {
        print_device_report(&report);
    }

    Ok(())
}

fn run_gui(overrides: LaunchOverrides) -> Result<()> {
    let (config_path, config_mode) = resolve_config_path();
    let app_config = load_config(&config_path);

    tracing::info!(
        path = %config_path.display(),
        mode = %config_mode,
        "Configuração carregada; iniciando janela nativa CrabCapture (OpenGL/glow)."
    );

    let initial_title = app::window_title(
        app_config.window.always_on_top,
        false,
        app_config.window.discord_friendly_title,
    );
    let initial_level = if app_config.window.always_on_top {
        egui::WindowLevel::AlwaysOnTop
    } else {
        egui::WindowLevel::Normal
    };
    let initial_size = app_config.window.last_window_size.unwrap_or([1280.0, 720.0]);

    let mut viewport = egui::ViewportBuilder::default()
        .with_title(initial_title)
        .with_inner_size(initial_size)
        .with_min_inner_size([640.0, 360.0])
        .with_window_level(initial_level);

    if let Some(icon) = ui::brand::load_window_icon() {
        viewport = viewport.with_icon(icon);
    }

    viewport = match app_config.window.display_mode {
        DisplayMode::Windowed => viewport.with_decorations(true).with_fullscreen(false),
        DisplayMode::BorderlessWindowed => viewport.with_decorations(false).with_fullscreen(false),
        DisplayMode::Fullscreen => viewport.with_decorations(true).with_fullscreen(true),
    };

    let native_options = eframe::NativeOptions {
        renderer: eframe::Renderer::Glow,
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        ui::brand::APP_NAME,
        native_options,
        Box::new(move |cc| {
            Ok(Box::new(CaptureViewerApp::new(
                cc,
                app_config,
                config_path,
                config_mode,
                overrides,
            )))
        }),
    )
    .map_err(|err| anyhow::anyhow!("falha ao iniciar janela nativa eframe: {err}"))?;

    Ok(())
}

fn main() -> Result<()> {
    attach_parent_console_if_release();
    init_tracing();
    platform::updater::cleanup_old_executable();

    let cli = Cli::parse();

    if cli.list_devices {
        return run_list_devices(cli.json);
    }

    let overrides = LaunchOverrides {
        device_filter: cli.device,
        width: cli.width,
        height: cli.height,
        fps: cli.fps,
        audio_in_filter: cli.audio_in,
        audio_out_filter: cli.audio_out,
        audio_buffer_ms: cli.audio_buffer_ms.map(clamp_buffer_ms),
        no_audio: cli.no_audio,
    };

    run_gui(overrides)
}
