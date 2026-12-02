use anyhow::Result;
use cpal::traits::{DeviceTrait, HostTrait};
use cpal::{Device, Host, SampleFormat};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Direção de um endpoint de áudio WASAPI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioDirection {
    Input,
    Output,
}

/// Resumo da configuração padrão reportada por um dispositivo de áudio.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioConfigSummary {
    pub channels: u16,
    pub sample_rate: u32,
    pub sample_format: String,
}

/// Metadados de um endpoint de entrada ou saída de áudio WASAPI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    pub name: String,
    pub direction: AudioDirection,
    pub is_default: bool,
    pub default_config: Option<AudioConfigSummary>,
}

/// Inventário completo de entradas e saídas de áudio descobertas.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDeviceInventory {
    pub inputs: Vec<AudioDeviceInfo>,
    pub outputs: Vec<AudioDeviceInfo>,
}

/// Enumera todas as entradas e saídas de áudio disponíveis via WASAPI (com fallback seguro).
pub fn enumerate_audio_devices() -> Result<AudioDeviceInventory> {
    enumerate_audio_devices_preserving(&[], &[])
}

/// Enumera entradas e saídas WASAPI reutilizando `default_config` em cache para endpoints ativos,
/// evitando instanciar `IAudioClient::GetMixFormat` sobre dispositivos em streaming contínuo.
pub fn enumerate_audio_devices_preserving(
    cached_active_inputs: &[AudioDeviceInfo],
    cached_active_outputs: &[AudioDeviceInfo],
) -> Result<AudioDeviceInventory> {
    let host = select_audio_host();

    let default_input_name = host.default_input_device().and_then(|dev| dev.name().ok());
    let default_output_name = host.default_output_device().and_then(|dev| dev.name().ok());

    let mut inputs = match host.input_devices() {
        Ok(devices) => collect_devices(
            devices,
            AudioDirection::Input,
            default_input_name.as_deref(),
            cached_active_inputs,
        ),
        Err(err) => {
            tracing::warn!(
                error = %err,
                "Falha ao enumerar dispositivos de entrada de áudio WASAPI."
            );
            Vec::new()
        }
    };

    let mut outputs = match host.output_devices() {
        Ok(devices) => collect_devices(
            devices,
            AudioDirection::Output,
            default_output_name.as_deref(),
            cached_active_outputs,
        ),
        Err(err) => {
            tracing::warn!(
                error = %err,
                "Falha ao enumerar dispositivos de saída de áudio WASAPI."
            );
            Vec::new()
        }
    };

    sort_audio_devices(&mut inputs);
    sort_audio_devices(&mut outputs);

    Ok(AudioDeviceInventory { inputs, outputs })
}

#[cfg(target_os = "windows")]
fn select_audio_host() -> Host {
    match cpal::host_from_id(cpal::HostId::Wasapi) {
        Ok(host) => host,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "Falha ao inicializar host WASAPI explícito; utilizando cpal::default_host()."
            );
            cpal::default_host()
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn select_audio_host() -> Host {
    cpal::default_host()
}

fn find_cached_audio_config(
    cached: &[AudioDeviceInfo],
    device_name: &str,
    direction: AudioDirection,
) -> Option<AudioConfigSummary> {
    cached
        .iter()
        .find(|dev| dev.direction == direction && dev.name == device_name)
        .and_then(|dev| dev.default_config.clone())
}

fn collect_devices<I>(
    devices: I,
    direction: AudioDirection,
    default_name: Option<&str>,
    cached_active: &[AudioDeviceInfo],
) -> Vec<AudioDeviceInfo>
where
    I: Iterator<Item = Device>,
{
    let mut result = Vec::new();
    let mut marked_default = false;

    for device in devices {
        let name = match device.name() {
            Ok(name) => name,
            Err(err) => {
                tracing::warn!(
                    direction = ?direction,
                    error = %err,
                    "Falha ao ler nome de endpoint de áudio; ignorando dispositivo."
                );
                continue;
            }
        };

        let is_default = if !marked_default && default_name == Some(name.as_str()) {
            marked_default = true;
            true
        } else {
            false
        };

        let default_config = match find_cached_audio_config(cached_active, &name, direction) {
            Some(cached_cfg) => {
                tracing::debug!(
                    device = %name,
                    direction = ?direction,
                    "Pulando consulta IAudioClient em endpoint de áudio ativo; reutilizando config em cache."
                );
                Some(cached_cfg)
            }
            None => read_default_config(&device, &name, direction),
        };

        result.push(AudioDeviceInfo {
            name,
            direction,
            is_default,
            default_config,
        });
    }

    result
}

fn read_default_config(
    device: &Device,
    device_name: &str,
    direction: AudioDirection,
) -> Option<AudioConfigSummary> {
    let config_res = match direction {
        AudioDirection::Input => device.default_input_config(),
        AudioDirection::Output => device.default_output_config(),
    };

    match config_res {
        Ok(cfg) => Some(AudioConfigSummary {
            channels: cfg.channels(),
            sample_rate: cfg.sample_rate().0,
            sample_format: format_sample_format(cfg.sample_format()),
        }),
        Err(err) => {
            tracing::warn!(
                device = %device_name,
                direction = ?direction,
                error = %err,
                "Não foi possível consultar configuração padrão do dispositivo de áudio (pode estar ocupado em modo exclusivo ou desconectado)."
            );
            None
        }
    }
}

fn format_sample_format(sample_format: SampleFormat) -> String {
    format!("{sample_format:?}").to_uppercase()
}

fn sort_audio_devices(devices: &mut [AudioDeviceInfo]) {
    devices.sort_by(|a, b| {
        b.is_default
            .cmp(&a.is_default)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
}

/// Tenta associar uma placa de captura de vídeo ao seu endpoint de entrada de áudio WASAPI.
///
/// Primeiro busca correspondência por substring ou tokens distintivos de marca/modelo em comum.
/// Caso não haja match direto, aplica heurística para placas UVC genéricas (`Digital Audio Interface`
/// / `USB Audio`), evitando falsos positivos com microfones de sistema ou câmeras virtuais.
pub fn suggest_audio_input_for_video<'a>(
    video_friendly_name: &str,
    inputs: &'a [AudioDeviceInfo],
) -> Option<&'a AudioDeviceInfo> {
    let video_lower = video_friendly_name.trim().to_lowercase();
    if video_lower.is_empty() || inputs.is_empty() {
        return None;
    }

    let video_core = strip_video_suffix(&video_lower);
    let (video_strong, video_secondary) = split_tokens(&video_lower);

    let mut best_tier1: Option<(u32, &'a AudioDeviceInfo)> = None;

    for input in inputs {
        let audio_lower = input.name.to_lowercase();
        let (audio_strong, audio_secondary) = split_tokens(&audio_lower);

        let strong_matches = video_strong.intersection(&audio_strong).count() as u32;
        let secondary_matches = video_secondary.intersection(&audio_secondary).count() as u32;
        let has_core_substring = video_core.len() >= 4
            && !is_generic_video_core(&video_core)
            && audio_lower.contains(&video_core);

        if strong_matches > 0 || has_core_substring || secondary_matches >= 2 {
            let mut score = strong_matches * 20 + secondary_matches * 5;
            if has_core_substring {
                score += 40;
            }
            if audio_lower.contains("digital audio interface")
                || audio_lower.contains("interface de áudio digital")
                || audio_lower.contains("interface de audio digital")
            {
                score += 4;
            }

            if best_tier1.map_or(true, |(best_score, _)| score > best_score) {
                best_tier1 = Some((score, input));
            }
        }
    }

    if let Some((_, matched)) = best_tier1 {
        return Some(matched);
    }

    // Evita associar câmeras virtuais/VR/privacidade a placas de captura genéricas.
    if is_virtual_or_non_capture_video(&video_lower) {
        return None;
    }

    let video_looks_generic_uvc = is_generic_uvc_video_name(&video_lower);
    let mut best_tier2: Option<(u32, &'a AudioDeviceInfo)> = None;

    for input in inputs {
        let audio_lower = input.name.to_lowercase();
        let score = if audio_lower.contains("digital audio interface")
            || audio_lower.contains("interface de áudio digital")
            || audio_lower.contains("interface de audio digital")
        {
            Some(20)
        } else if audio_lower.contains("usb digital audio") {
            Some(18)
        } else if video_looks_generic_uvc
            && audio_lower.contains("usb audio")
            && !audio_lower.contains("headset")
        {
            Some(10)
        } else {
            None
        };

        if let Some(score) = score {
            if best_tier2.map_or(true, |(best_score, _)| score > best_score) {
                best_tier2 = Some((score, input));
            }
        }
    }

    best_tier2.map(|(_, input)| input)
}

fn strip_video_suffix(name_lower: &str) -> String {
    let trimmed = name_lower.trim();
    for suffix in ["-video", " video", "_video"] {
        if let Some(stripped) = trimmed.strip_suffix(suffix) {
            return stripped.trim().to_string();
        }
    }
    trimmed.to_string()
}

fn is_generic_video_core(core: &str) -> bool {
    matches!(
        core,
        "usb" | "usb video" | "video" | "capture" | "usb capture" | "fhd capture" | "hdmi" | "camera"
    )
}

fn is_virtual_or_non_capture_video(video_lower: &str) -> bool {
    const EXCLUDED: &[&str] = &[
        "virtual",
        "privacy",
        "quest",
        "obs ",
        "snap camera",
        "droidcam",
        "iriun",
        "integrated",
        "webcam",
    ];
    EXCLUDED.iter().any(|kw| video_lower.contains(kw))
}

fn is_generic_uvc_video_name(video_lower: &str) -> bool {
    const KEYWORDS: &[&str] = &["usb", "capture", "hdmi", "fhd", "uvc", "video"];
    KEYWORDS.iter().any(|kw| video_lower.contains(kw))
}

fn split_tokens(text: &str) -> (HashSet<String>, HashSet<String>) {
    const STOP_WORDS: &[&str] = &[
        "audio",
        "áudio",
        "device",
        "dispositivo",
        "interface",
        "line",
        "in",
        "microphone",
        "microfone",
        "mic",
        "headset",
        "input",
        "output",
        "stereo",
        "mix",
        "realtek",
        "high",
        "definition",
        "virtual",
        "default",
        "camera",
        "webcam",
        "pro",
        "plus",
        "hd",
        "fhd",
        "uhd",
        "4k",
        "1080p",
    ];

    const SECONDARY_WORDS: &[&str] = &["usb", "capture", "hdmi", "digital", "video"];

    let mut strong = HashSet::new();
    let mut secondary = HashSet::new();

    for raw in text.split(|c: char| !c.is_alphanumeric()) {
        if raw.len() < 2 {
            continue;
        }
        if raw.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if SECONDARY_WORDS.contains(&raw) {
            secondary.insert(raw.to_string());
        } else if !STOP_WORDS.contains(&raw) {
            strong.insert(raw.to_string());
        }
    }

    (strong, secondary)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_input(name: &str, is_default: bool) -> AudioDeviceInfo {
        AudioDeviceInfo {
            name: name.to_string(),
            direction: AudioDirection::Input,
            is_default,
            default_config: Some(AudioConfigSummary {
                channels: 2,
                sample_rate: 48_000,
                sample_format: "F32".to_string(),
            }),
        }
    }

    #[test]
    fn suggest_audio_input_matches_brand_and_model() {
        let inputs = vec![
            make_input("Microphone (Realtek(R) Audio)", true),
            make_input("Digital Audio Interface (Game Capture HD60 X)", false),
            make_input("Microphone (HyperX QuadCast)", false),
        ];

        let suggested = suggest_audio_input_for_video("Elgato Game Capture HD60 X", &inputs);
        assert_eq!(
            suggested.map(|d| d.name.as_str()),
            Some("Digital Audio Interface (Game Capture HD60 X)")
        );

        let evga_inputs = vec![
            make_input("Microphone (Realtek(R) Audio)", true),
            make_input("Digital Audio Interface (EVGA XR1 Capture Box Audio)", false),
        ];
        let suggested_evga =
            suggest_audio_input_for_video("EVGA XR1 Capture Box Video", &evga_inputs);
        assert_eq!(
            suggested_evga.map(|d| d.name.as_str()),
            Some("Digital Audio Interface (EVGA XR1 Capture Box Audio)")
        );
    }

    #[test]
    fn suggest_audio_input_matches_generic_uvc_capture() {
        let inputs = vec![
            make_input("Microphone (Realtek(R) Audio)", true),
            make_input("Digital Audio Interface (USB Digital Audio)", false),
        ];

        let suggested = suggest_audio_input_for_video("USB Video", &inputs);
        assert_eq!(
            suggested.map(|d| d.name.as_str()),
            Some("Digital Audio Interface (USB Digital Audio)")
        );

        let usb_audio_only = vec![
            make_input("Microphone (Realtek(R) Audio)", true),
            make_input("Line (USB Audio Device)", false),
        ];
        let suggested_usb = suggest_audio_input_for_video("FHD Capture", &usb_audio_only);
        assert_eq!(
            suggested_usb.map(|d| d.name.as_str()),
            Some("Line (USB Audio Device)")
        );

        let pt_br_inputs = vec![
            make_input("Microfone (Realtek(R) Audio)", true),
            make_input("Interface de Áudio Digital (USB Digital Audio)", false),
        ];
        let suggested_pt = suggest_audio_input_for_video("USB Video", &pt_br_inputs);
        assert_eq!(
            suggested_pt.map(|d| d.name.as_str()),
            Some("Interface de Áudio Digital (USB Digital Audio)")
        );
    }

    #[test]
    fn suggest_audio_input_returns_none_for_unrelated_microphones() {
        let unrelated = vec![
            make_input("Microphone (Realtek(R) Audio)", true),
            make_input("Microphone (HyperX QuadCast)", false),
            make_input("Headset Microphone (Oculus Virtual Audio Device)", false),
        ];

        assert_eq!(suggest_audio_input_for_video("USB Video", &unrelated), None);
        assert_eq!(
            suggest_audio_input_for_video("Elgato Game Capture HD60 X", &unrelated),
            None
        );

        let with_dai = vec![make_input("Digital Audio Interface (USB Digital Audio)", false)];
        assert_eq!(
            suggest_audio_input_for_video("AMD Privacy View camera", &with_dai),
            None
        );
    }

    #[test]
    fn audio_device_inventory_serializes_to_json() {
        let inventory = AudioDeviceInventory {
            inputs: vec![
                make_input("Digital Audio Interface (USB Digital Audio)", true),
                AudioDeviceInfo {
                    name: "Microphone (Busy Device)".to_string(),
                    direction: AudioDirection::Input,
                    is_default: false,
                    default_config: None,
                },
            ],
            outputs: vec![AudioDeviceInfo {
                name: "Speakers (Realtek(R) Audio)".to_string(),
                direction: AudioDirection::Output,
                is_default: true,
                default_config: Some(AudioConfigSummary {
                    channels: 2,
                    sample_rate: 48_000,
                    sample_format: "F32".to_string(),
                }),
            }],
        };

        let json = serde_json::to_string_pretty(&inventory);
        assert!(json.is_ok(), "falha ao serializar AudioDeviceInventory");

        if let Ok(json_str) = json {
            let parsed: Result<AudioDeviceInventory, _> = serde_json::from_str(&json_str);
            assert!(parsed.is_ok(), "falha ao desserializar AudioDeviceInventory");
            assert_eq!(parsed.ok(), Some(inventory));
        }
    }

    #[test]
    fn sort_audio_devices_puts_default_first_then_alphabetical() {
        let mut devices = vec![
            make_input("Zeta Mic", false),
            make_input("alpha Mic", false),
            make_input("Middle Default", true),
            make_input("Beta Mic", false),
        ];

        sort_audio_devices(&mut devices);

        let names: Vec<&str> = devices.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Middle Default", "alpha Mic", "Beta Mic", "Zeta Mic"]
        );
    }

    #[test]
    fn find_cached_audio_config_respects_name_direction_and_presence() {
        let cached = vec![make_input("Digital Audio Interface (Hagibis)", false)];

        assert!(find_cached_audio_config(
            &cached,
            "Digital Audio Interface (Hagibis)",
            AudioDirection::Input
        )
        .is_some());
        assert_eq!(
            find_cached_audio_config(
                &cached,
                "Digital Audio Interface (Hagibis)",
                AudioDirection::Output
            ),
            None
        );
        assert_eq!(
            find_cached_audio_config(&cached, "Outro Microfone", AudioDirection::Input),
            None
        );
    }
}
