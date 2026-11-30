//! Remux lossless de segmentos `.mp4` do Replay Buffer em um único clipe `.mp4` (pure Rust).
//!
//! - Zero re-encode na CPU e zero dependências externas (`ffmpeg.exe`).
//! - Caminho rápido para 1 segmento (cópia atômica direta).
//! - Remux multi-segmento via `mp4::Mp4Reader` + `mp4::Mp4Writer` com ajuste de timestamps
//!   independente por trilha (vídeo H.264 + áudio AAC) e escrita atômica (`.tmp` → `rename`).

use crate::capture::mpv_engine::{current_local_datetime, LocalDateTime};
use crate::replay::ring::CompletedSegment;
use anyhow::{anyhow, bail, Context, Result};
use mp4::{
    AacConfig, AvcConfig, FourCC, MediaConfig, MediaType, Mp4Config, Mp4Reader, Mp4Writer,
    TrackConfig, TrackType,
};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

/// Resumo retornado após o salvamento bem-sucedido de um clipe `.mp4`.
#[derive(Debug, Clone)]
pub struct ClipSaveSummary {
    pub path: PathBuf,
    pub duration_secs: f64,
    pub size_bytes: u64,
    pub segment_count: usize,
}

/// Resolve a pasta padrão de clipes do Replay Buffer:
/// override manual (`clips_dir`) > `%USERPROFILE%\Videos\CaptureViewer\Clips` > `<exe_dir>\clips`.
pub fn resolve_clips_dir(custom: Option<&str>) -> PathBuf {
    if let Some(dir) = custom.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(profile) = std::env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    {
        return profile.join("Videos").join("CaptureViewer").join("Clips");
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent().map(Path::to_path_buf) {
            return parent.join("clips");
        }
    }
    PathBuf::from("clips")
}

/// Gera o nome de arquivo limpo e compatível com Windows (`clip_YYYYMMDD_HHMMSS.mp4`).
pub fn generate_clip_filename(now: LocalDateTime) -> String {
    format!(
        "clip_{:04}{:02}{:02}_{:02}{:02}{:02}.mp4",
        now.year, now.month, now.day, now.hour, now.minute, now.second
    )
}

/// Gera o próximo caminho único para clipe `.mp4`, evitando colisão se salvo duas vezes no mesmo segundo.
pub fn next_clip_path(custom_dir: Option<&str>) -> PathBuf {
    let dir = resolve_clips_dir(custom_dir);
    let base_name = generate_clip_filename(current_local_datetime());
    let candidate = dir.join(&base_name);
    if !candidate.exists() {
        return candidate;
    }

    let stem = base_name.trim_end_matches(".mp4");
    for suffix in 1..=999_u32 {
        let alt = dir.join(format!("{stem}_{suffix}.mp4"));
        if !alt.exists() {
            return alt;
        }
    }
    candidate
}

/// Estima o consumo aproximado de cache em MB para a duração, bitrate de vídeo e áudio informados.
pub fn estimate_buffer_size_mb(duration_secs: u32, bitrate_mbps: u32, include_audio: bool) -> u32 {
    let video_bps = u64::from(bitrate_mbps).saturating_mul(1_000_000);
    let audio_bps = if include_audio { 192_000_u64 } else { 0_u64 };
    let total_bytes = video_bps
        .saturating_add(audio_bps)
        .saturating_div(8)
        .saturating_mul(u64::from(duration_secs));
    (total_bytes / 1_048_576) as u32
}

/// Junta `segments` em um único arquivo `.mp4` em `output_path` sem re-encodar (escrita atômica).
pub fn stitch_segments_to_mp4(
    segments: &[CompletedSegment],
    output_path: &Path,
) -> Result<ClipSaveSummary> {
    if segments.is_empty() {
        bail!("Buffer ainda sem segmentos gravados — aguarde alguns segundos");
    }

    if let Some(parent) = output_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "falha ao criar pasta de destino dos clipes '{}'",
                parent.display()
            )
        })?;
    }

    let tmp_path = temporary_output_path(output_path);
    let _ = fs::remove_file(&tmp_path);

    let work_res = if segments.len() == 1 {
        copy_single_segment(&segments[0], &tmp_path)
    } else {
        remux_multiple_segments(segments, &tmp_path)
    };

    let (computed_duration_secs, size_bytes) = match work_res {
        Ok(stats) => stats,
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
    };

    if let Err(err) = atomic_replace_file(&tmp_path, output_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    let fallback_duration: f64 = segments.iter().map(|s| s.duration_secs.max(0.0)).sum();
    let duration_secs = if computed_duration_secs > 0.05 {
        computed_duration_secs
    } else {
        fallback_duration
    };

    Ok(ClipSaveSummary {
        path: output_path.to_path_buf(),
        duration_secs,
        size_bytes,
        segment_count: segments.len(),
    })
}

fn temporary_output_path(output_path: &Path) -> PathBuf {
    let mut os = output_path.as_os_str().to_os_string();
    os.push(".tmp");
    PathBuf::from(os)
}

fn atomic_replace_file(tmp_path: &Path, target_path: &Path) -> Result<()> {
    match fs::rename(tmp_path, target_path) {
        Ok(()) => Ok(()),
        Err(_) => {
            // No Windows, rename sobre arquivo já existente falha; remove destino antes de renomear.
            if target_path.exists() {
                let _ = fs::remove_file(target_path);
            }
            fs::rename(tmp_path, target_path).with_context(|| {
                format!(
                    "falha ao mover clipe temporário '{}' para '{}'",
                    tmp_path.display(),
                    target_path.display()
                )
            })
        }
    }
}

fn copy_single_segment(segment: &CompletedSegment, tmp_path: &Path) -> Result<(f64, u64)> {
    let copied = fs::copy(&segment.path, tmp_path).with_context(|| {
        format!(
            "falha ao copiar segmento único '{}' para '{}'",
            segment.path.display(),
            tmp_path.display()
        )
    })?;
    Ok((segment.duration_secs.max(0.0), copied))
}

struct RemuxTrackMeta {
    out_track_id: u32,
    out_timescale: u32,
}

fn open_mp4_reader(path: &Path) -> Result<Mp4Reader<BufReader<File>>> {
    let file = File::open(path)
        .with_context(|| format!("falha ao abrir segmento MP4 '{}'", path.display()))?;
    let size = file
        .metadata()
        .with_context(|| format!("falha ao consultar tamanho de '{}'", path.display()))?
        .len();
    if size == 0 {
        bail!("segmento MP4 '{}' está vazio", path.display());
    }
    Mp4Reader::read_header(BufReader::new(file), size)
        .with_context(|| format!("falha ao ler cabeçalho MP4 de '{}'", path.display()))
}

fn find_track_id(reader: &Mp4Reader<BufReader<File>>, kind: TrackType) -> Option<u32> {
    reader.tracks().iter().find_map(|(&id, track)| {
        let matches_kind = track.track_type().ok() == Some(kind);
        if !matches_kind {
            return None;
        }
        let media = track.media_type().ok()?;
        match (kind, media) {
            (TrackType::Video, MediaType::H264) => Some(id),
            (TrackType::Audio, MediaType::AAC) => Some(id),
            _ => None,
        }
    })
}

fn build_video_track_config(reader: &Mp4Reader<BufReader<File>>, track_id: u32) -> Result<TrackConfig> {
    let track = reader
        .tracks()
        .get(&track_id)
        .ok_or_else(|| anyhow!("trilha de vídeo {track_id} não encontrada no segmento"))?;

    let sps = track
        .sequence_parameter_set()
        .context("SPS H.264 ausente no segmento")?
        .to_vec();
    let pps = track
        .picture_parameter_set()
        .context("PPS H.264 ausente no segmento")?
        .to_vec();

    // AvcCBox::new da crate mp4 exige sps.len() >= 4 para perfil/nível AVC.
    if sps.len() < 4 || pps.is_empty() {
        bail!(
            "parâmetros H.264 inválidos no segmento (SPS={} bytes, PPS={} bytes)",
            sps.len(),
            pps.len()
        );
    }

    let timescale = track.timescale().max(1);
    let language = normalize_track_language(track.language());

    Ok(TrackConfig {
        track_type: TrackType::Video,
        timescale,
        language,
        media_conf: MediaConfig::AvcConfig(AvcConfig {
            width: track.width(),
            height: track.height(),
            seq_param_set: sps,
            pic_param_set: pps,
        }),
    })
}

fn build_audio_track_config(reader: &Mp4Reader<BufReader<File>>, track_id: u32) -> Result<TrackConfig> {
    let track = reader
        .tracks()
        .get(&track_id)
        .ok_or_else(|| anyhow!("trilha de áudio {track_id} não encontrada no segmento"))?;

    let profile = track
        .audio_profile()
        .context("perfil AAC ausente no segmento")?;
    let freq_index = track
        .sample_freq_index()
        .context("taxa de amostragem AAC ausente no segmento")?;
    let chan_conf = track
        .channel_config()
        .context("configuração de canais AAC ausente no segmento")?;
    let bitrate = track.bitrate().max(192_000);
    let timescale = track.timescale().max(1);
    let language = normalize_track_language(track.language());

    Ok(TrackConfig {
        track_type: TrackType::Audio,
        timescale,
        language,
        media_conf: MediaConfig::AacConfig(AacConfig {
            bitrate,
            profile,
            freq_index,
            chan_conf,
        }),
    })
}

fn normalize_track_language(raw: &str) -> String {
    if raw.len() == 3 && raw.is_ascii() {
        raw.to_string()
    } else {
        "und".to_string()
    }
}

fn rescale_u64(val: u64, src_ts: u32, dst_ts: u32) -> u64 {
    if src_ts == dst_ts || src_ts == 0 {
        return val;
    }
    ((u128::from(val) * u128::from(dst_ts)) / u128::from(src_ts)) as u64
}

fn rescale_u32(val: u32, src_ts: u32, dst_ts: u32) -> u32 {
    if src_ts == dst_ts || src_ts == 0 {
        return val;
    }
    let scaled = (u128::from(val) * u128::from(dst_ts)) / u128::from(src_ts);
    scaled.clamp(1, u128::from(u32::MAX)) as u32
}

fn rescale_i32(val: i32, src_ts: u32, dst_ts: u32) -> i32 {
    if src_ts == dst_ts || src_ts == 0 || val == 0 {
        return val;
    }
    let scaled = (i128::from(val) * i128::from(dst_ts)) / i128::from(src_ts);
    scaled.clamp(i128::from(i32::MIN), i128::from(i32::MAX)) as i32
}

fn copy_track_samples<W: Write + std::io::Seek>(
    reader: &mut Mp4Reader<BufReader<File>>,
    src_track_id: u32,
    writer: &mut Mp4Writer<W>,
    meta: &RemuxTrackMeta,
    pts_offset: &mut u64,
    total_duration_ticks: &mut u64,
) -> Result<u64> {
    let (src_timescale, sample_count) = match reader.tracks().get(&src_track_id) {
        Some(track) => (track.timescale().max(1), track.sample_count()),
        None => return Ok(0),
    };

    if sample_count == 0 {
        return Ok(0);
    }

    let base_offset = *pts_offset;
    let mut seg_max_end = 0_u64;
    let mut seg_dur_sum = 0_u64;
    let mut written_samples = 0_u64;

    for sample_id in 1..=sample_count {
        let Some(mut sample) = reader.read_sample(src_track_id, sample_id).with_context(|| {
            format!("falha ao ler sample {sample_id} da trilha {src_track_id}")
        })?
        else {
            continue;
        };

        let scaled_start = rescale_u64(sample.start_time, src_timescale, meta.out_timescale);
        let scaled_dur = rescale_u32(sample.duration, src_timescale, meta.out_timescale);
        let scaled_cts = rescale_i32(sample.rendering_offset, src_timescale, meta.out_timescale);

        sample.start_time = base_offset.saturating_add(scaled_start);
        sample.duration = scaled_dur;
        sample.rendering_offset = scaled_cts;

        writer.write_sample(meta.out_track_id, &sample).with_context(|| {
            format!(
                "falha ao gravar sample {sample_id} na trilha de saída {}",
                meta.out_track_id
            )
        })?;

        let sample_end = scaled_start.saturating_add(u64::from(scaled_dur));
        if sample_end > seg_max_end {
            seg_max_end = sample_end;
        }
        seg_dur_sum = seg_dur_sum.saturating_add(u64::from(scaled_dur));
        written_samples = written_samples.saturating_add(1);
    }

    let advance = seg_max_end.max(seg_dur_sum);
    *pts_offset = base_offset.saturating_add(advance);
    *total_duration_ticks = total_duration_ticks.saturating_add(seg_dur_sum);
    Ok(written_samples)
}

fn remux_multiple_segments(segments: &[CompletedSegment], tmp_path: &Path) -> Result<(f64, u64)> {
    let first_reader = open_mp4_reader(&segments[0].path)?;
    let first_video_id = find_track_id(&first_reader, TrackType::Video).ok_or_else(|| {
        anyhow!(
            "nenhuma trilha H.264 encontrada no primeiro segmento '{}'",
            segments[0].path.display()
        )
    })?;
    let video_track_cfg = build_video_track_config(&first_reader, first_video_id)?;

    let first_audio_id = find_track_id(&first_reader, TrackType::Audio);
    let audio_track_cfg = match first_audio_id {
        Some(aid) => match build_audio_track_config(&first_reader, aid) {
            Ok(cfg) => Some(cfg),
            Err(err) => {
                tracing::warn!(
                    error = %format!("{err:#}"),
                    "Trilha de áudio AAC do segmento ignorada no remux; prosseguindo apenas com vídeo."
                );
                None
            }
        },
        None => None,
    };

    let movie_timescale = first_reader.timescale().max(1_000);
    drop(first_reader);

    let mp4_config = Mp4Config {
        major_brand: FourCC { value: *b"isom" },
        minor_version: 512,
        compatible_brands: vec![
            FourCC { value: *b"isom" },
            FourCC { value: *b"iso2" },
            FourCC { value: *b"avc1" },
            FourCC { value: *b"mp41" },
        ],
        timescale: movie_timescale,
    };

    let out_file = File::create(tmp_path)
        .with_context(|| format!("falha ao criar arquivo temporário '{}'", tmp_path.display()))?;
    let mut writer = Mp4Writer::write_start(BufWriter::new(out_file), &mp4_config)
        .context("falha ao inicializar Mp4Writer")?;

    let video_meta = RemuxTrackMeta {
        out_track_id: 1,
        out_timescale: video_track_cfg.timescale,
    };
    writer
        .add_track(&video_track_cfg)
        .context("falha ao adicionar trilha de vídeo H.264 no MP4 de saída")?;

    let audio_meta = if let Some(ref audio_cfg) = audio_track_cfg {
        writer
            .add_track(audio_cfg)
            .context("falha ao adicionar trilha de áudio AAC no MP4 de saída")?;
        Some(RemuxTrackMeta {
            out_track_id: 2,
            out_timescale: audio_cfg.timescale,
        })
    } else {
        None
    };

    let mut video_offset_ticks = 0_u64;
    let mut audio_offset_ticks = 0_u64;
    let mut video_total_ticks = 0_u64;
    let mut audio_total_ticks = 0_u64;
    let mut total_video_samples = 0_u64;

    for seg in segments {
        let mut reader = open_mp4_reader(&seg.path)?;

        if let Some(src_vid_id) = find_track_id(&reader, TrackType::Video) {
            total_video_samples = total_video_samples.saturating_add(copy_track_samples(
                &mut reader,
                src_vid_id,
                &mut writer,
                &video_meta,
                &mut video_offset_ticks,
                &mut video_total_ticks,
            )?);
        }

        if let Some(ref a_meta) = audio_meta {
            if let Some(src_aud_id) = find_track_id(&reader, TrackType::Audio) {
                let _ = copy_track_samples(
                    &mut reader,
                    src_aud_id,
                    &mut writer,
                    a_meta,
                    &mut audio_offset_ticks,
                    &mut audio_total_ticks,
                )?;
            }
        }
    }

    if total_video_samples == 0 {
        bail!("nenhum quadro H.264 válido encontrado nos segmentos do Replay Buffer");
    }

    writer
        .write_end()
        .context("falha ao finalizar cabeçalho moov do clipe MP4")?;

    let mut buf_writer = writer.into_writer();
    buf_writer
        .flush()
        .context("falha ao descarregar buffer de escrita do clipe MP4")?;
    let file = buf_writer
        .into_inner()
        .map_err(|err| anyhow!("falha ao recuperar handle do clipe MP4: {}", err.error()))?;
    let size_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);

    let video_secs = video_total_ticks as f64 / f64::from(video_meta.out_timescale.max(1));
    let audio_secs = audio_meta
        .as_ref()
        .map(|a| audio_total_ticks as f64 / f64::from(a.out_timescale.max(1)))
        .unwrap_or(0.0);

    Ok((video_secs.max(audio_secs), size_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mp4::{AudioObjectType, Bytes, ChannelConfig, Mp4Sample, SampleFreqIndex};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_test_dir(label: &str) -> PathBuf {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "capture_viewer_stitcher_{}_{}_{}",
            std::process::id(),
            id,
            label
        ));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        dir
    }

    fn write_synthetic_mp4_segment(
        path: &Path,
        video_frames: u32,
        audio_frames: u32,
    ) -> CompletedSegment {
        let cfg = Mp4Config {
            major_brand: FourCC { value: *b"isom" },
            minor_version: 512,
            compatible_brands: vec![
                FourCC { value: *b"isom" },
                FourCC { value: *b"iso2" },
                FourCC { value: *b"avc1" },
                FourCC { value: *b"mp41" },
            ],
            timescale: 1_000,
        };

        let file = File::create(path).expect("criar segmento sintético de teste");
        let mut writer =
            Mp4Writer::write_start(BufWriter::new(file), &cfg).expect("write_start teste");

        // SPS/PPS mínimos válidos para AvcCBox (4+ bytes)
        let video_cfg = TrackConfig {
            track_type: TrackType::Video,
            timescale: 60_000,
            language: "und".to_string(),
            media_conf: MediaConfig::AvcConfig(AvcConfig {
                width: 1920,
                height: 1080,
                seq_param_set: vec![0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9],
                pic_param_set: vec![0x68, 0xEE, 0x3C, 0x80],
            }),
        };
        writer.add_track(&video_cfg).expect("add video track teste");

        let audio_cfg = TrackConfig {
            track_type: TrackType::Audio,
            timescale: 48_000,
            language: "und".to_string(),
            media_conf: MediaConfig::AacConfig(AacConfig {
                bitrate: 192_000,
                profile: AudioObjectType::AacLowComplexity,
                freq_index: SampleFreqIndex::Freq48000,
                chan_conf: ChannelConfig::Stereo,
            }),
        };
        writer.add_track(&audio_cfg).expect("add audio track teste");

        for i in 0..video_frames {
            let sample = Mp4Sample {
                start_time: u64::from(i) * 1_000,
                duration: 1_000,
                rendering_offset: 0,
                is_sync: i == 0,
                bytes: Bytes::from_static(&[0x00, 0x00, 0x00, 0x04, 0x65, 0x88, 0x84, 0x01]),
            };
            writer.write_sample(1, &sample).expect("write video sample");
        }

        for i in 0..audio_frames {
            let sample = Mp4Sample {
                start_time: u64::from(i) * 1_024,
                duration: 1_024,
                rendering_offset: 0,
                is_sync: true,
                bytes: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C]),
            };
            writer.write_sample(2, &sample).expect("write audio sample");
        }

        writer.write_end().expect("write_end teste");
        let mut bw = writer.into_writer();
        bw.flush().expect("flush teste");
        let size_bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);

        CompletedSegment {
            seq_id: 1,
            path: path.to_path_buf(),
            duration_secs: f64::from(video_frames) / 60.0,
            width: 1920,
            height: 1080,
            fps: 60,
            has_audio: true,
            audio_sample_rate: 48_000,
            audio_channels: 2,
            size_bytes,
        }
    }

    #[test]
    fn generate_clip_filename_is_valid_windows_mp4() {
        let dt = LocalDateTime {
            year: 2026,
            month: 11,
            day: 30,
            hour: 14,
            minute: 5,
            second: 9,
        };
        let name = generate_clip_filename(dt);
        assert_eq!(name, "clip_20261130_140509.mp4");
        assert!(name.ends_with(".mp4"));
        assert!(!name.contains([':', '/', '\\', '*', '?', '"', '<', '>', '|']));
    }

    #[test]
    fn estimate_buffer_size_mb_matches_expected_bitrate_math() {
        // 60s @ 14 Mbps + 192 kbps AAC ≈ 101.4 MB
        let mb_60s = estimate_buffer_size_mb(60, 14, true);
        assert!(
            (100..=115).contains(&mb_60s),
            "esperado entre 100 e 115 MB para 60s @ 14 Mbps, obtido {mb_60s} MB"
        );

        let mb_no_audio = estimate_buffer_size_mb(60, 14, false);
        assert!(mb_no_audio < mb_60s);
        assert_eq!(estimate_buffer_size_mb(0, 14, true), 0);
    }

    #[test]
    fn stitch_segments_to_mp4_rejects_empty_slice() {
        let dir = temp_test_dir("empty");
        let out = dir.join("clip_empty.mp4");
        let res = stitch_segments_to_mp4(&[], &out);
        assert!(res.is_err());
        assert!(!out.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stitch_segments_to_mp4_single_segment_fast_path_copies_atomically() {
        let dir = temp_test_dir("single");
        let src_path = dir.join("seg_000001.mp4");
        let payload = b"synthetic-single-segment-mp4-payload-bytes";
        assert!(fs::write(&src_path, payload).is_ok());

        let seg = CompletedSegment {
            seq_id: 1,
            path: src_path.clone(),
            duration_secs: 4.5,
            width: 1920,
            height: 1080,
            fps: 60,
            has_audio: true,
            audio_sample_rate: 48_000,
            audio_channels: 2,
            size_bytes: payload.len() as u64,
        };

        // Pasta aninhada inexistente deve ser criada automaticamente
        let out_path = dir.join("nested").join("clips").join("clip_single.mp4");
        let tmp_path = temporary_output_path(&out_path);

        let summary = stitch_segments_to_mp4(&[seg], &out_path)
            .expect("single-segment fast path deve ter sucesso");

        assert_eq!(summary.path, out_path);
        assert_eq!(summary.segment_count, 1);
        assert_eq!(summary.size_bytes, payload.len() as u64);
        assert!((summary.duration_secs - 4.5).abs() < 1e-6);
        assert!(out_path.is_file());
        assert!(!tmp_path.exists(), "arquivo .tmp residual não pode permanecer");
        assert_eq!(fs::read(&out_path).ok().as_deref(), Some(payload.as_slice()));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stitch_segments_to_mp4_remuxes_multiple_segments_losslessly() {
        let dir = temp_test_dir("multi");
        let seg1_path = dir.join("seg_000001.mp4");
        let seg2_path = dir.join("seg_000002.mp4");

        let mut seg1 = write_synthetic_mp4_segment(&seg1_path, 30, 24);
        seg1.seq_id = 1;
        let mut seg2 = write_synthetic_mp4_segment(&seg2_path, 45, 36);
        seg2.seq_id = 2;

        let out_path = dir.join("out").join("clip_multi.mp4");
        let tmp_path = temporary_output_path(&out_path);

        let summary = stitch_segments_to_mp4(&[seg1, seg2], &out_path)
            .expect("remux de múltiplos segmentos deve ter sucesso");

        assert_eq!(summary.segment_count, 2);
        assert!(summary.size_bytes > 0);
        assert!((summary.duration_secs - 1.25).abs() < 0.05);
        assert!(out_path.is_file());
        assert!(!tmp_path.exists());

        // Valida o MP4 concatenado relendo com Mp4Reader
        let reader = open_mp4_reader(&out_path).expect("reler clipe MP4 concatenado");
        let vid_id = find_track_id(&reader, TrackType::Video).expect("trilha de vídeo presente");
        let aud_id = find_track_id(&reader, TrackType::Audio).expect("trilha de áudio presente");
        assert_eq!(reader.tracks().get(&vid_id).map(|t| t.sample_count()), Some(75));
        assert_eq!(reader.tracks().get(&aud_id).map(|t| t.sample_count()), Some(60));

        let _ = fs::remove_dir_all(&dir);
    }
}
