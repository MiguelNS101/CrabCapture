use anyhow::{anyhow, bail, Context, Result};
use std::path::{Path, PathBuf};

/// Unidades de 100 nanossegundos por segundo usadas pelos timestamps do Media Foundation (HNS).
pub const HNS_PER_SEC: i64 = 10_000_000;

/// Taxa de bits padrão para codificação AAC via Media Foundation (192 kbps = 24.000 bytes/s).
#[cfg(target_os = "windows")]
const AAC_AVG_BYTES_PER_SECOND: u32 = 24_000;

/// Empacota dois `u32` (`high`, `low`) no formato `UINT64` exigido por `MF_MT_FRAME_SIZE`,
/// `MF_MT_FRAME_RATE` e `MF_MT_PIXEL_ASPECT_RATIO`.
#[inline]
pub fn pack_u64_pair(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

/// Copia uma imagem `BGRA8` bottom-up (origem OpenGL FBO) para um buffer top-down
/// linha a linha durante a cópia para `IMFMediaBuffer` (zero passe extra na CPU,
/// 100% compatível com NVENC, AMD AMF, Intel QuickSync e software MFT).
pub fn copy_bgra_bottom_up_to_top_down(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    height: usize,
) -> Result<()> {
    copy_bgra_bottom_up_to_top_down_strided(src, dst, width, height, width, height)
}

/// Variante com recorte opcional para dimensões pares (`dst_w <= src_w`, `dst_h <= src_h`)
/// exigidas por encoders H.264 de hardware quando a janela tem dimensões ímpares.
pub fn copy_bgra_bottom_up_to_top_down_strided(
    src: &[u8],
    dst: &mut [u8],
    src_width: usize,
    src_height: usize,
    dst_width: usize,
    dst_height: usize,
) -> Result<()> {
    if src_width == 0 || src_height == 0 || dst_width == 0 || dst_height == 0 {
        bail!("dimensões inválidas para cópia BGRA");
    }
    if dst_width > src_width || dst_height > src_height {
        bail!("dimensões de destino excedem origem na cópia BGRA");
    }

    let src_stride = src_width
        .checked_mul(4)
        .ok_or_else(|| anyhow!("overflow no stride de origem BGRA"))?;
    let dst_stride = dst_width
        .checked_mul(4)
        .ok_or_else(|| anyhow!("overflow no stride de destino BGRA"))?;
    let expected_src = src_stride
        .checked_mul(src_height)
        .ok_or_else(|| anyhow!("overflow no tamanho de origem BGRA"))?;
    let expected_dst = dst_stride
        .checked_mul(dst_height)
        .ok_or_else(|| anyhow!("overflow no tamanho de destino BGRA"))?;

    if src.len() < expected_src || dst.len() < expected_dst {
        bail!(
            "buffers BGRA insuficientes (src={} < {}, dst={} < {})",
            src.len(),
            expected_src,
            dst.len(),
            expected_dst
        );
    }

    for y in 0..dst_height {
        let src_row = src_height - 1 - y;
        let src_off = src_row * src_stride;
        let dst_off = y * dst_stride;
        dst[dst_off..dst_off + dst_stride].copy_from_slice(&src[src_off..src_off + dst_stride]);
    }

    Ok(())
}

/// Converte amostras de áudio `f32` normalizadas (`-1.0..=1.0`) para PCM 16-bit little-endian,
/// clampando valores fora da faixa e tratando não-finitos como silêncio (`0`).
pub fn convert_f32_to_pcm_i16(src: &[f32], dst: &mut Vec<i16>) {
    dst.clear();
    dst.reserve(src.len());
    for &sample in src {
        let pcm = if !sample.is_finite() {
            0_i16
        } else {
            let clamped = sample.clamp(-1.0_f32, 1.0_f32);
            if clamped >= 1.0_f32 {
                i16::MAX
            } else if clamped <= -1.0_f32 {
                i16::MIN
            } else {
                (clamped * 32_767.0_f32).round() as i16
            }
        };
        dst.push(pcm);
    }
}

/// Converte tempo decorrido em segundos para HNS (100 ns) garantindo monotonicidade estrita (`>= last + 1`).
pub fn compute_monotonic_hns(elapsed_secs: f64, last_hns: Option<i64>) -> i64 {
    let clamped = if elapsed_secs.is_finite() && elapsed_secs > 0.0 {
        elapsed_secs
    } else {
        0.0
    };
    let raw = (clamped * (HNS_PER_SEC as f64)).round() as i64;
    match last_hns {
        Some(prev) if raw <= prev => prev.saturating_add(1),
        _ => raw,
    }
}

/// Verifica se a taxa de amostragem e canais são aceitos pelo encoder AAC MFT nativo do Windows.
pub fn is_mf_aac_supported_audio(sample_rate: u32, channels: u16) -> bool {
    (sample_rate == 44_100 || sample_rate == 48_000) && (channels == 1 || channels == 2)
}

/// Parâmetros de codificação de um segmento `.mp4` de 5 segundos.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentEncodeParams {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_mbps: u32,
    pub include_audio: bool,
    pub audio_sample_rate: u32,
    pub audio_channels: u16,
}

/// Guard RAII que inicializa COM (MTA) + Windows Media Foundation na thread worker e libera no `Drop`.
#[cfg(target_os = "windows")]
pub struct MfSessionGuard {
    com_initialized: bool,
    mf_started: bool,
}

#[cfg(target_os = "windows")]
impl MfSessionGuard {
    pub fn start() -> Result<Self> {
        use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
        use windows::Win32::Media::MediaFoundation::{MFStartup, MFSTARTUP_NOSOCKET, MF_VERSION};
        use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_initialized = if hr == S_OK || hr == S_FALSE {
            true
        } else if hr == RPC_E_CHANGED_MODE {
            false
        } else {
            bail!(
                "CoInitializeEx falhou na thread do Replay Buffer (HRESULT=0x{:08X})",
                hr.0 as u32
            );
        };

        if let Err(err) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) } {
            if com_initialized {
                unsafe { CoUninitialize() };
            }
            return Err(anyhow!("MFStartup falhou no Replay Buffer: {err}"));
        }

        Ok(Self {
            com_initialized,
            mf_started: true,
        })
    }
}

#[cfg(target_os = "windows")]
impl Drop for MfSessionGuard {
    fn drop(&mut self) {
        use windows::Win32::Media::MediaFoundation::MFShutdown;
        use windows::Win32::System::Com::CoUninitialize;

        if self.mf_started {
            let _ = unsafe { MFShutdown() };
            self.mf_started = false;
        }
        if self.com_initialized {
            unsafe { CoUninitialize() };
            self.com_initialized = false;
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub struct MfSessionGuard;

#[cfg(not(target_os = "windows"))]
impl MfSessionGuard {
    pub fn start() -> Result<Self> {
        bail!("Media Foundation só é suportado no Windows")
    }
}

/// Escritor de um segmento `.mp4` individual (H.264 GPU + AAC opcional) via `IMFSinkWriter`.
#[cfg(target_os = "windows")]
pub struct SegmentWriter {
    writer: windows::Win32::Media::MediaFoundation::IMFSinkWriter,
    path: PathBuf,
    video_stream_idx: u32,
    audio_stream_idx: Option<u32>,
    src_width: u32,
    src_height: u32,
    enc_width: u32,
    enc_height: u32,
    audio_channels: u16,
    finalized: bool,
}

#[cfg(target_os = "windows")]
impl SegmentWriter {
    /// Abre um novo segmento `.mp4` tentando primeiro aceleração por hardware (NVENC/AMF/QSV)
    /// e fazendo fallback automático para o encoder H.264 MFT em software se necessário.
    ///
    /// Retorna `(SegmentWriter, used_hw_accel)`.
    pub fn open(path: &Path, params: &SegmentEncodeParams) -> Result<(Self, bool)> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "falha ao criar diretório de segmentos '{}'",
                    parent.display()
                )
            })?;
        }

        match Self::open_with_accel(path, params, true) {
            Ok(writer) => Ok((writer, true)),
            Err(hw_err) => {
                tracing::warn!(
                    error = %format!("{hw_err:#}"),
                    path = %path.display(),
                    "Encoder H.264 hardware indisponível no Media Foundation; aplicando fallback para software MFT."
                );
                let _ = std::fs::remove_file(path);
                let sw_writer = Self::open_with_accel(path, params, false).with_context(|| {
                    format!(
                        "falha ao abrir SegmentWriter H.264 em software após erro de hardware ({hw_err:#})"
                    )
                })?;
                Ok((sw_writer, false))
            }
        }
    }

    fn open_with_accel(
        path: &Path,
        params: &SegmentEncodeParams,
        enable_hw: bool,
    ) -> Result<Self> {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Media::MediaFoundation::{
            IMFAttributes, MFCreateAttributes, MFCreateMediaType, MFCreateSinkWriterFromURL,
            MFAudioFormat_AAC, MFAudioFormat_PCM, MFMediaType_Audio, MFMediaType_Video,
            MFVideoFormat_H264, MFVideoFormat_RGB32, MFVideoInterlace_Progressive,
            MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
            MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS,
            MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE,
            MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
            MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
            MF_SINK_WRITER_DISABLE_THROTTLING,
        };

        if params.width < 2 || params.height < 2 {
            bail!(
                "dimensões de vídeo inválidas para codificação: {}x{}",
                params.width,
                params.height
            );
        }

        // H.264 exige dimensões pares; garante recorte seguro de 1 px caso a janela seja ímpar.
        let enc_width = (params.width & !1).max(2);
        let enc_height = (params.height & !1).max(2);
        let fps = params.fps.max(1);
        let bitrate_bps = params.bitrate_mbps.clamp(4, 30).saturating_mul(1_000_000);

        let mut attrs_opt: Option<IMFAttributes> = None;
        unsafe { MFCreateAttributes(&mut attrs_opt, 2) }
            .map_err(|err| anyhow!("MFCreateAttributes falhou: {err}"))?;
        let attrs = attrs_opt.ok_or_else(|| anyhow!("MFCreateAttributes retornou None"))?;

        unsafe {
            attrs
                .SetUINT32(
                    &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
                    u32::from(enable_hw),
                )
                .map_err(|err| anyhow!("falha ao definir ENABLE_HARDWARE_TRANSFORMS: {err}"))?;
            attrs
                .SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)
                .map_err(|err| anyhow!("falha ao definir DISABLE_THROTTLING: {err}"))?;
        }

        let mut wide_url: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide_url.push(0);

        let writer =
            unsafe { MFCreateSinkWriterFromURL(PCWSTR::from_raw(wide_url.as_ptr()), None, &attrs) }
                .map_err(|err| {
                    anyhow!(
                        "MFCreateSinkWriterFromURL falhou para '{}': {err}",
                        path.display()
                    )
                })?;

        // --- 1. Stream de vídeo: H.264 saída / RGB32 (BGRA8 top-down) entrada ---
        let video_out = unsafe { MFCreateMediaType() }
            .map_err(|err| anyhow!("MFCreateMediaType (video_out) falhou: {err}"))?;
        unsafe {
            video_out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            video_out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            video_out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)?;
            video_out.SetUINT32(
                &MF_MT_INTERLACE_MODE,
                MFVideoInterlace_Progressive.0 as u32,
            )?;
            video_out.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64_pair(enc_width, enc_height))?;
            video_out.SetUINT64(&MF_MT_FRAME_RATE, pack_u64_pair(fps, 1))?;
            video_out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64_pair(1, 1))?;
        }

        let video_stream_idx = unsafe { writer.AddStream(&video_out) }
            .map_err(|err| anyhow!("IMFSinkWriter::AddStream(H.264) falhou: {err}"))?;

        let video_in = unsafe { MFCreateMediaType() }
            .map_err(|err| anyhow!("MFCreateMediaType (video_in) falhou: {err}"))?;
        let default_stride = enc_width
            .checked_mul(4)
            .ok_or_else(|| anyhow!("overflow no stride de vídeo"))?;
        unsafe {
            video_in.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            video_in.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            video_in.SetUINT32(
                &MF_MT_INTERLACE_MODE,
                MFVideoInterlace_Progressive.0 as u32,
            )?;
            video_in.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64_pair(enc_width, enc_height))?;
            video_in.SetUINT64(&MF_MT_FRAME_RATE, pack_u64_pair(fps, 1))?;
            video_in.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64_pair(1, 1))?;
            video_in.SetUINT32(&MF_MT_DEFAULT_STRIDE, default_stride)?;
        }

        unsafe { writer.SetInputMediaType(video_stream_idx, &video_in, None) }
            .map_err(|err| anyhow!("SetInputMediaType(RGB32->H.264) falhou: {err}"))?;

        // --- 2. Stream de áudio opcional: AAC 192 kbps saída / PCM 16-bit entrada ---
        let mut audio_stream_idx: Option<u32> = None;
        if params.include_audio {
            if is_mf_aac_supported_audio(params.audio_sample_rate, params.audio_channels) {
                let channels = u32::from(params.audio_channels);
                let sample_rate = params.audio_sample_rate;
                let block_align = channels.saturating_mul(2);
                let avg_bytes_pcm = sample_rate.saturating_mul(block_align);

                let audio_setup: Result<u32> = (|| {
                    let audio_out = unsafe { MFCreateMediaType() }
                        .map_err(|err| anyhow!("MFCreateMediaType (audio_out) falhou: {err}"))?;
                    unsafe {
                        audio_out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                        audio_out.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
                        audio_out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
                        audio_out.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)?;
                        audio_out.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                        audio_out.SetUINT32(
                            &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                            AAC_AVG_BYTES_PER_SECOND,
                        )?;
                    }

                    let stream_idx = unsafe { writer.AddStream(&audio_out) }
                        .map_err(|err| anyhow!("AddStream(AAC) falhou: {err}"))?;

                    let audio_in = unsafe { MFCreateMediaType() }
                        .map_err(|err| anyhow!("MFCreateMediaType (audio_in) falhou: {err}"))?;
                    unsafe {
                        audio_in.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                        audio_in.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
                        audio_in.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
                        audio_in.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)?;
                        audio_in.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                        audio_in.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align)?;
                        audio_in.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes_pcm)?;
                    }

                    unsafe { writer.SetInputMediaType(stream_idx, &audio_in, None) }
                        .map_err(|err| anyhow!("SetInputMediaType(PCM->AAC) falhou: {err}"))?;

                    Ok(stream_idx)
                })();

                match audio_setup {
                    Ok(idx) => audio_stream_idx = Some(idx),
                    Err(err) => {
                        tracing::warn!(
                            error = %format!("{err:#}"),
                            sample_rate,
                            channels,
                            "Stream de áudio AAC indisponível; segmento seguirá somente com vídeo."
                        );
                    }
                }
            } else {
                tracing::warn!(
                    sample_rate = params.audio_sample_rate,
                    channels = params.audio_channels,
                    "Taxa/canais de áudio não suportados pelo AAC MFT do Windows (aceita 44.1/48 kHz, 1-2 ch); gravando segmento somente com vídeo."
                );
            }
        }

        unsafe { writer.BeginWriting() }
            .map_err(|err| anyhow!("IMFSinkWriter::BeginWriting falhou: {err}"))?;

        Ok(Self {
            writer,
            path: path.to_path_buf(),
            video_stream_idx,
            audio_stream_idx,
            src_width: params.width,
            src_height: params.height,
            enc_width,
            enc_height,
            audio_channels: params.audio_channels,
            finalized: false,
        })
    }

    pub fn has_audio(&self) -> bool {
        self.audio_stream_idx.is_some()
    }

    pub fn encoded_dimensions(&self) -> (u32, u32) {
        (self.enc_width, self.enc_height)
    }

    pub fn source_dimensions(&self) -> (u32, u32) {
        (self.src_width, self.src_height)
    }

    /// Escreve um quadro BGRA8 (bottom-up do FBO) convertendo-o para top-down direto no `IMFMediaBuffer`.
    pub fn write_video_frame(
        &mut self,
        bgra: &[u8],
        pts_hns: i64,
        duration_hns: i64,
    ) -> Result<()> {
        use windows::Win32::Media::MediaFoundation::{MFCreateMemoryBuffer, MFCreateSample};

        let dst_bytes = (self.enc_width as usize)
            .checked_mul(self.enc_height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| anyhow!("overflow no buffer de vídeo"))?;
        let dst_bytes_u32 = u32::try_from(dst_bytes)
            .map_err(|_| anyhow!("tamanho do frame excede u32: {dst_bytes}"))?;

        let buffer = unsafe { MFCreateMemoryBuffer(dst_bytes_u32) }
            .map_err(|err| anyhow!("MFCreateMemoryBuffer(video) falhou: {err}"))?;

        let mut locked_ptr: *mut u8 = std::ptr::null_mut();
        unsafe { buffer.Lock(&mut locked_ptr, None, None) }
            .map_err(|err| anyhow!("IMFMediaBuffer::Lock(video) falhou: {err}"))?;

        let copy_res = if locked_ptr.is_null() {
            Err(anyhow!("IMFMediaBuffer::Lock retornou ponteiro nulo"))
        } else {
            let dst_slice = unsafe { std::slice::from_raw_parts_mut(locked_ptr, dst_bytes) };
            if self.src_width == self.enc_width && self.src_height == self.enc_height {
                copy_bgra_bottom_up_to_top_down(
                    bgra,
                    dst_slice,
                    self.enc_width as usize,
                    self.enc_height as usize,
                )
            } else {
                copy_bgra_bottom_up_to_top_down_strided(
                    bgra,
                    dst_slice,
                    self.src_width as usize,
                    self.src_height as usize,
                    self.enc_width as usize,
                    self.enc_height as usize,
                )
            }
        };

        let _ = unsafe { buffer.Unlock() };
        copy_res?;

        unsafe { buffer.SetCurrentLength(dst_bytes_u32) }
            .map_err(|err| anyhow!("SetCurrentLength(video) falhou: {err}"))?;

        let sample = unsafe { MFCreateSample() }
            .map_err(|err| anyhow!("MFCreateSample(video) falhou: {err}"))?;
        unsafe {
            sample
                .AddBuffer(&buffer)
                .map_err(|err| anyhow!("IMFSample::AddBuffer(video) falhou: {err}"))?;
            sample
                .SetSampleTime(pts_hns)
                .map_err(|err| anyhow!("SetSampleTime(video) falhou: {err}"))?;
            sample
                .SetSampleDuration(duration_hns.max(1))
                .map_err(|err| anyhow!("SetSampleDuration(video) falhou: {err}"))?;
            self.writer
                .WriteSample(self.video_stream_idx, &sample)
                .map_err(|err| anyhow!("WriteSample(video) falhou: {err}"))?;
        }

        Ok(())
    }

    /// Escreve um bloco PCM 16-bit little-endian intercalado no stream AAC do segmento.
    pub fn write_audio_pcm(
        &mut self,
        samples_i16: &[i16],
        pts_hns: i64,
        duration_hns: i64,
    ) -> Result<()> {
        use windows::Win32::Media::MediaFoundation::{MFCreateMemoryBuffer, MFCreateSample};

        let Some(audio_idx) = self.audio_stream_idx else {
            return Ok(());
        };
        if samples_i16.is_empty() || self.audio_channels == 0 {
            return Ok(());
        }

        let byte_len = samples_i16
            .len()
            .checked_mul(2)
            .ok_or_else(|| anyhow!("overflow no buffer PCM de áudio"))?;
        let byte_len_u32 = u32::try_from(byte_len)
            .map_err(|_| anyhow!("tamanho do bloco PCM excede u32: {byte_len}"))?;

        let buffer = unsafe { MFCreateMemoryBuffer(byte_len_u32) }
            .map_err(|err| anyhow!("MFCreateMemoryBuffer(audio) falhou: {err}"))?;

        let mut locked_ptr: *mut u8 = std::ptr::null_mut();
        unsafe { buffer.Lock(&mut locked_ptr, None, None) }
            .map_err(|err| anyhow!("IMFMediaBuffer::Lock(audio) falhou: {err}"))?;

        if locked_ptr.is_null() {
            let _ = unsafe { buffer.Unlock() };
            bail!("IMFMediaBuffer::Lock(audio) retornou ponteiro nulo");
        }

        let dst_slice = unsafe { std::slice::from_raw_parts_mut(locked_ptr, byte_len) };
        for (idx, &sample) in samples_i16.iter().enumerate() {
            let le = sample.to_le_bytes();
            dst_slice[idx * 2] = le[0];
            dst_slice[idx * 2 + 1] = le[1];
        }

        let _ = unsafe { buffer.Unlock() };

        unsafe { buffer.SetCurrentLength(byte_len_u32) }
            .map_err(|err| anyhow!("SetCurrentLength(audio) falhou: {err}"))?;

        let sample = unsafe { MFCreateSample() }
            .map_err(|err| anyhow!("MFCreateSample(audio) falhou: {err}"))?;
        unsafe {
            sample
                .AddBuffer(&buffer)
                .map_err(|err| anyhow!("IMFSample::AddBuffer(audio) falhou: {err}"))?;
            sample
                .SetSampleTime(pts_hns)
                .map_err(|err| anyhow!("SetSampleTime(audio) falhou: {err}"))?;
            sample
                .SetSampleDuration(duration_hns.max(1))
                .map_err(|err| anyhow!("SetSampleDuration(audio) falhou: {err}"))?;
            self.writer
                .WriteSample(audio_idx, &sample)
                .map_err(|err| anyhow!("WriteSample(audio) falhou: {err}"))?;
        }

        Ok(())
    }

    /// Finaliza o contêiner `.mp4` (`moov`) e retorna o tamanho final em bytes.
    pub fn finalize(mut self) -> Result<u64> {
        self.finalized = true;
        unsafe { self.writer.Finalize() }
            .map_err(|err| anyhow!("IMFSinkWriter::Finalize falhou: {err}"))?;
        let size = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        Ok(size)
    }
}

#[cfg(not(target_os = "windows"))]
pub struct SegmentWriter;

#[cfg(not(target_os = "windows"))]
#[allow(dead_code)]
impl SegmentWriter {
    pub fn open(_path: &Path, _params: &SegmentEncodeParams) -> Result<(Self, bool)> {
        bail!("SegmentWriter via Media Foundation só é suportado no Windows")
    }

    pub fn has_audio(&self) -> bool {
        false
    }

    pub fn encoded_dimensions(&self) -> (u32, u32) {
        (0, 0)
    }

    pub fn source_dimensions(&self) -> (u32, u32) {
        (0, 0)
    }

    pub fn write_video_frame(&mut self, _bgra: &[u8], _pts_hns: i64, _dur: i64) -> Result<()> {
        bail!("não suportado fora do Windows")
    }

    pub fn write_audio_pcm(&mut self, _pcm: &[i16], _pts_hns: i64, _dur: i64) -> Result<()> {
        Ok(())
    }

    pub fn finalize(self) -> Result<u64> {
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_u64_pair_matches_media_foundation_layout() {
        assert_eq!(pack_u64_pair(1920, 1080), (1920_u64 << 32) | 1080_u64);
        assert_eq!(pack_u64_pair(60, 1), (60_u64 << 32) | 1_u64);
        assert_eq!(pack_u64_pair(1, 1), (1_u64 << 32) | 1_u64);
    }

    #[test]
    fn copy_bgra_bottom_up_to_top_down_flips_rows_preserving_pixel_order() {
        // Imagem 2x2 BGRA8 bottom-up:
        // Linha 0 (base): P00=(1,2,3,4), P10=(5,6,7,8)
        // Linha 1 (topo): P01=(9,10,11,12), P11=(13,14,15,16)
        let src: [u8; 16] = [
            1, 2, 3, 4, 5, 6, 7, 8, // row 0 (bottom)
            9, 10, 11, 12, 13, 14, 15, 16, // row 1 (top)
        ];
        let mut dst = [0_u8; 16];

        let res = copy_bgra_bottom_up_to_top_down(&src, &mut dst, 2, 2);
        assert!(res.is_ok());

        // Esperado top-down: linha 1 vem primeiro, linha 0 vem depois, ordem horizontal preservada
        let expected: [u8; 16] = [
            9, 10, 11, 12, 13, 14, 15, 16, // top row first
            1, 2, 3, 4, 5, 6, 7, 8, // bottom row second
        ];
        assert_eq!(dst, expected);
    }

    #[test]
    fn convert_f32_to_pcm_i16_scales_and_clamps_correctly() {
        let input = [-1.5_f32, -1.0, 0.0, 1.0, 1.5, f32::NAN];
        let mut out = Vec::new();
        convert_f32_to_pcm_i16(&input, &mut out);

        assert_eq!(out, vec![i16::MIN, i16::MIN, 0, i16::MAX, i16::MAX, 0]);
    }

    #[test]
    fn compute_monotonic_hns_enforces_strict_progression() {
        let t0 = compute_monotonic_hns(0.0, None);
        assert_eq!(t0, 0);

        // Timestamp repetido avança em +1 HNS
        let t1 = compute_monotonic_hns(0.0, Some(t0));
        assert_eq!(t1, 1);

        // Timestamp regressivo também avança em +1 HNS
        let t2 = compute_monotonic_hns(-0.5, Some(100));
        assert_eq!(t2, 101);

        // Timestamp normal de 1.5s = 15_000_000 HNS
        let t3 = compute_monotonic_hns(1.5, Some(t2));
        assert_eq!(t3, 15_000_000);
    }
}
