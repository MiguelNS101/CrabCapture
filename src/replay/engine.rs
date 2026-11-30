use crate::audio::passthrough::AudioReplayTap;
use crate::config::schema::ReplayConfig;
use crate::replay::encoder::{
    compute_monotonic_hns, convert_f32_to_pcm_i16, is_mf_aac_supported_audio, MfSessionGuard,
    SegmentEncodeParams, SegmentWriter, HNS_PER_SEC,
};
use crate::replay::ring::{
    cleanup_stale_cache, resolve_replay_cache_dir, CompletedSegment, ReplayRing, SegmentSnapshot,
    SEGMENT_DURATION_SECS,
};
use crate::replay::{
    FrameBufferPool, ReplayFrameSink, ReplayVideoFrame, DEFAULT_FRAME_QUEUE_CAPACITY,
    DEFAULT_POOL_CAPACITY,
};
use anyhow::{anyhow, Context, Result};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const WORKER_POLL_TIMEOUT: Duration = Duration::from_millis(25);
const AUDIO_DRAIN_CHUNK_SAMPLES: usize = 4_096;
const SNAPSHOT_FLUSH_TIMEOUT: Duration = Duration::from_secs(8);

/// Estado observável do motor de Replay Buffer (lido sem bloqueio pela UI thread).
#[derive(Debug, Clone, PartialEq)]
pub enum ReplayStatus {
    Stopped,
    Buffering {
        buffered_secs: f64,
        target_secs: u32,
        segment_count: usize,
        cache_bytes: u64,
        hw_accel: bool,
        dropped_frames: u64,
    },
    Error(String),
}

enum EngineCommand {
    SnapshotWithFlush {
        duration_secs: u32,
        reply: Sender<Result<SegmentSnapshot>>,
    },
    Stop,
}

/// Guard RAII que garante liberação incondicional do pin no `ReplayRing` em qualquer saída
/// (sucesso, erro ou cancelamento) durante o salvamento de um clipe em thread background.
pub struct SnapshotPinGuard {
    ring: Arc<Mutex<ReplayRing>>,
    pin_id: Option<u64>,
}

impl SnapshotPinGuard {
    pub fn new(ring: Arc<Mutex<ReplayRing>>, pin_id: u64) -> Self {
        Self {
            ring,
            pin_id: Some(pin_id),
        }
    }
}

impl Drop for SnapshotPinGuard {
    fn drop(&mut self) {
        if let Some(pin_id) = self.pin_id.take() {
            match self.ring.lock() {
                Ok(mut guard) => guard.release_snapshot(pin_id),
                Err(poisoned) => poisoned.into_inner().release_snapshot(pin_id),
            }
        }
    }
}

/// Cliente leve e `Send` para solicitar flush + snapshot pinado fora da UI thread.
#[derive(Clone)]
pub struct ReplaySnapshotClient {
    cmd_tx: Sender<EngineCommand>,
    ring: Arc<Mutex<ReplayRing>>,
}

impl ReplaySnapshotClient {
    /// Solicita flush imediato do segmento aberto e retorna `(SegmentSnapshot, SnapshotPinGuard)`.
    ///
    /// O `SnapshotPinGuard` mantém os arquivos protegidos contra poda enquanto estiver vivo e
    /// libera automaticamente o pin ao sair de escopo.
    pub fn snapshot_recent_with_flush(
        &self,
        duration_secs: u32,
    ) -> Result<(SegmentSnapshot, SnapshotPinGuard)> {
        let snap = request_snapshot_with_flush(&self.cmd_tx, duration_secs)?;
        let guard = SnapshotPinGuard::new(Arc::clone(&self.ring), snap.pin_id);
        Ok((snap, guard))
    }
}

fn request_snapshot_with_flush(
    cmd_tx: &Sender<EngineCommand>,
    duration_secs: u32,
) -> Result<SegmentSnapshot> {
    let (reply_tx, reply_rx) = mpsc::channel::<Result<SegmentSnapshot>>();
    cmd_tx
        .send(EngineCommand::SnapshotWithFlush {
            duration_secs,
            reply: reply_tx,
        })
        .map_err(|_| anyhow!("Worker do Replay Buffer não está em execução"))?;

    match reply_rx.recv_timeout(SNAPSHOT_FLUSH_TIMEOUT) {
        Ok(res) => res,
        Err(RecvTimeoutError::Timeout) => Err(anyhow!(
            "Tempo esgotado ao finalizar segmento atual do Replay Buffer"
        )),
        Err(RecvTimeoutError::Disconnected) => Err(anyhow!(
            "Worker do Replay Buffer encerrou antes de concluir o snapshot"
        )),
    }
}

/// Guard RAII que garante devolução incondicional do buffer BGRA8 ao `FrameBufferPool`
/// em qualquer caminho de retorno ou erro.
struct PooledFrameGuard<'a> {
    pool: &'a FrameBufferPool,
    pixels: Option<Vec<u8>>,
}

impl<'a> PooledFrameGuard<'a> {
    fn new(pool: &'a FrameBufferPool, pixels: Vec<u8>) -> Self {
        Self {
            pool,
            pixels: Some(pixels),
        }
    }

    fn as_slice(&self) -> &[u8] {
        self.pixels.as_deref().unwrap_or(&[])
    }
}

impl Drop for PooledFrameGuard<'_> {
    fn drop(&mut self) {
        if let Some(buf) = self.pixels.take() {
            self.pool.recycle(buf);
        }
    }
}

struct ActiveSegment {
    seq_id: u64,
    path: PathBuf,
    writer: SegmentWriter,
    hw_accel: bool,
    started_at: Instant,
    last_video_pts_hns: Option<i64>,
    video_frames_written: u64,
    audio_frames_written: u64,
    audio_sample_rate: u32,
    audio_channels: u16,
    fps: u32,
}

/// Controlador thread-safe (`Send`) do Replay Buffer em thread dedicada.
///
/// Toda codificação H.264/AAC via Media Foundation, rotação de segmentos de 5s e limpeza
/// de disco acontecem fora da UI thread e fora dos callbacks WASAPI.
#[allow(dead_code)]
pub struct ReplayEngine {
    cmd_tx: Option<Sender<EngineCommand>>,
    worker: Option<JoinHandle<()>>,
    status: Arc<RwLock<ReplayStatus>>,
    ring: Arc<Mutex<ReplayRing>>,
    cache_dir: PathBuf,
}

#[allow(dead_code)]
impl ReplayEngine {
    /// Inicializa o controlador e limpa eventuais sobras de cache de sessões anteriores.
    pub fn new() -> Self {
        let cache_dir = resolve_replay_cache_dir();
        cleanup_stale_cache(&cache_dir);

        Self {
            cmd_tx: None,
            worker: None,
            status: Arc::new(RwLock::new(ReplayStatus::Stopped)),
            ring: Arc::new(Mutex::new(ReplayRing::new(cache_dir.clone(), 120))),
            cache_dir,
        }
    }

    /// Inicia o worker de codificação de segmentos e retorna o `ReplayFrameSink` para acoplar ao `MpvEngine`.
    pub fn start(
        &mut self,
        cfg: ReplayConfig,
        audio_tap: Option<AudioReplayTap>,
    ) -> Result<ReplayFrameSink> {
        self.stop();

        let clean_cfg = cfg.sanitized();
        std::fs::create_dir_all(&self.cache_dir).with_context(|| {
            format!(
                "falha ao criar diretório de cache de replay '{}'",
                self.cache_dir.display()
            )
        })?;
        let has_active_pins = match self.ring.lock() {
            Ok(mut guard) => {
                guard.clear_all();
                guard.set_target_duration_secs(clean_cfg.duration_secs);
                guard.has_active_pins()
            }
            Err(poisoned) => {
                let mut guard = poisoned.into_inner();
                guard.clear_all();
                guard.set_target_duration_secs(clean_cfg.duration_secs);
                guard.has_active_pins()
            }
        };
        if !has_active_pins {
            cleanup_stale_cache(&self.cache_dir);
        }

        let (sink, frame_rx, pool) = ReplayFrameSink::channel(
            clean_cfg.fps,
            DEFAULT_FRAME_QUEUE_CAPACITY,
            DEFAULT_POOL_CAPACITY,
        );
        let dropped_counter = sink.dropped_counter();

        let (cmd_tx, cmd_rx) = mpsc::channel::<EngineCommand>();
        let worker_status = Arc::clone(&self.status);
        let worker_ring = Arc::clone(&self.ring);

        set_replay_status(
            &self.status,
            ReplayStatus::Buffering {
                buffered_secs: 0.0,
                target_secs: clean_cfg.duration_secs,
                segment_count: 0,
                cache_bytes: 0,
                hw_accel: true,
                dropped_frames: 0,
            },
        );

        let worker = thread::Builder::new()
            .name("replay-encoder".to_string())
            .spawn(move || {
                replay_worker_loop(
                    clean_cfg,
                    cmd_rx,
                    frame_rx,
                    pool,
                    audio_tap,
                    dropped_counter,
                    worker_ring,
                    worker_status,
                );
            })
            .context("falha ao criar thread worker replay-encoder")?;

        self.cmd_tx = Some(cmd_tx);
        self.worker = Some(worker);
        Ok(sink)
    }

    /// Encerra o worker de forma síncrona (`join()`), finalizando o segmento aberto e limpando o cache.
    pub fn stop(&mut self) {
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(EngineCommand::Stop);
        }
        if let Some(handle) = self.worker.take() {
            if let Err(err) = handle.join() {
                tracing::error!(?err, "Thread replay-encoder finalizou com erro inesperado.");
            }
        }
        if let Ok(mut guard) = self.ring.lock() {
            guard.clear_all();
        }
        set_replay_status(&self.status, ReplayStatus::Stopped);
    }

    /// Retorna o status atual do Replay Buffer sem bloquear a UI thread.
    pub fn status(&self) -> ReplayStatus {
        match self.status.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Cria um snapshot pinado dos segmentos mais recentes cobrindo até `duration_secs`
    /// após finalizar imediatamente o segmento aberto, capturando até o instante exato do clique.
    pub fn snapshot_recent_with_flush(&self, duration_secs: u32) -> Result<SegmentSnapshot> {
        let Some(tx) = &self.cmd_tx else {
            return Err(anyhow!("Replay Buffer não está ativo"));
        };
        request_snapshot_with_flush(tx, duration_secs)
    }

    /// Retorna um cliente leve (`Send + Clone`) para executar flush + snapshot em thread background
    /// sem bloquear a UI thread.
    pub fn snapshot_client(&self) -> Option<ReplaySnapshotClient> {
        self.cmd_tx.as_ref().map(|tx| ReplaySnapshotClient {
            cmd_tx: tx.clone(),
            ring: Arc::clone(&self.ring),
        })
    }

    /// Libera o pin de um snapshot criado por `snapshot_recent_with_flush`, permitindo remoção de segmentos expirados.
    pub fn release_snapshot(&self, pin_id: u64) {
        match self.ring.lock() {
            Ok(mut guard) => guard.release_snapshot(pin_id),
            Err(poisoned) => poisoned.into_inner().release_snapshot(pin_id),
        }
    }
}

impl Default for ReplayEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ReplayEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

fn set_replay_status(status: &Arc<RwLock<ReplayStatus>>, next: ReplayStatus) {
    match status.write() {
        Ok(mut guard) => *guard = next,
        Err(poisoned) => *poisoned.into_inner() = next,
    }
}

#[allow(clippy::too_many_arguments)]
fn replay_worker_loop(
    cfg: ReplayConfig,
    cmd_rx: Receiver<EngineCommand>,
    frame_rx: Receiver<ReplayVideoFrame>,
    pool: FrameBufferPool,
    mut audio_tap: Option<AudioReplayTap>,
    dropped_counter: Arc<AtomicU64>,
    ring: Arc<Mutex<ReplayRing>>,
    status: Arc<RwLock<ReplayStatus>>,
) {
    let _mf_guard = match MfSessionGuard::start() {
        Ok(g) => g,
        Err(err) => {
            let msg = format!("{err:#}");
            tracing::error!(error = %msg, "Falha ao inicializar Media Foundation no Replay Buffer.");
            set_replay_status(&status, ReplayStatus::Error(msg));
            drain_remaining_frames_to_pool(&frame_rx, &pool);
            return;
        }
    };

    let mut active: Option<ActiveSegment> = None;
    let mut audio_f32_buf = vec![0.0_f32; AUDIO_DRAIN_CHUNK_SAMPLES];
    let mut audio_i16_buf: Vec<i16> = Vec::with_capacity(AUDIO_DRAIN_CHUNK_SAMPLES);
    let mut last_hw_accel = true;
    let frame_dur_hns = (HNS_PER_SEC / i64::from(cfg.fps.max(1))).max(1);

    loop {
        // 1. Verifica comandos de controle com prioridade (Stop / SnapshotWithFlush)
        let mut stop_requested = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                EngineCommand::Stop => {
                    stop_requested = true;
                    break;
                }
                EngineCommand::SnapshotWithFlush {
                    duration_secs,
                    reply,
                } => {
                    if let Some(seg) = active.take() {
                        finalize_and_push_segment(
                            seg,
                            audio_tap.as_mut(),
                            &mut audio_f32_buf,
                            &mut audio_i16_buf,
                            &ring,
                        );
                    }
                    update_buffering_status(
                        &ring,
                        &status,
                        cfg.duration_secs,
                        0.0,
                        last_hw_accel,
                        dropped_counter.load(Ordering::Relaxed),
                    );
                    let snap_res = ring
                        .lock()
                        .map_err(|_| anyhow!("Mutex do ReplayRing envenenado ao criar snapshot"))
                        .map(|mut guard| guard.create_snapshot(duration_secs));
                    let _ = reply.send(snap_res);
                }
            }
        }
        if stop_requested {
            break;
        }

        // 2. Aguarda próximo quadro de vídeo com timeout curto para manter Stop responsivo
        let frame = match frame_rx.recv_timeout(WORKER_POLL_TIMEOUT) {
            Ok(f) => f,
            Err(RecvTimeoutError::Timeout) => {
                // Se já há segmento ativo, continua drenando áudio para não encher o ringbuf WASAPI
                if let Some(seg) = active.as_mut() {
                    if let Err(err) = drain_audio_into_segment(
                        seg,
                        audio_tap.as_mut(),
                        &mut audio_f32_buf,
                        &mut audio_i16_buf,
                    ) {
                        tracing::warn!(error = %format!("{err:#}"), "Erro ao drenar áudio durante idle de vídeo.");
                    }
                } else {
                    // Enquanto aguarda primeiro frame de vídeo, descarta amostras antigas para não acumular atraso
                    discard_pending_audio(audio_tap.as_mut(), &mut audio_f32_buf);
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };

        // Guard RAII garante devolução do Vec<u8> ao pool mesmo em caso de erro ou descarte!
        let pixels_guard = PooledFrameGuard::new(&pool, frame.bgra_pixels);

        // 3. Verifica necessidade de rotação (mudança de resolução ou >= SEGMENT_DURATION_SECS)
        let needs_rotation = match &active {
            None => false,
            Some(seg) => {
                let (src_w, src_h) = seg.writer.source_dimensions();
                let elapsed = frame
                    .timestamp
                    .saturating_duration_since(seg.started_at)
                    .as_secs_f64();
                src_w != frame.width
                    || src_h != frame.height
                    || elapsed >= f64::from(SEGMENT_DURATION_SECS)
            }
        };

        if needs_rotation {
            if let Some(seg) = active.take() {
                finalize_and_push_segment(
                    seg,
                    audio_tap.as_mut(),
                    &mut audio_f32_buf,
                    &mut audio_i16_buf,
                    &ring,
                );
            }
        }

        // 4. Abre novo segmento se necessário
        if active.is_none() {
            // Descarta amostras de áudio residuais anteriores ao início do novo segmento
            if audio_tap.is_some() {
                discard_pending_audio(audio_tap.as_mut(), &mut audio_f32_buf);
            }

            match open_next_segment(&cfg, frame.width, frame.height, frame.timestamp, audio_tap.as_ref(), &ring) {
                Ok(seg) => {
                    last_hw_accel = seg.hw_accel;
                    active = Some(seg);
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    tracing::error!(error = %msg, "Falha ao abrir segmento MP4 no Replay Buffer.");
                    set_replay_status(&status, ReplayStatus::Error(msg));
                    drop(pixels_guard);
                    drain_remaining_frames_to_pool(&frame_rx, &pool);
                    break;
                }
            }
        }

        // 5. Codifica o quadro de vídeo + amostras de áudio sincronizadas
        if let Some(seg) = active.as_mut() {
            let elapsed_secs = frame
                .timestamp
                .saturating_duration_since(seg.started_at)
                .as_secs_f64();
            let pts_hns = compute_monotonic_hns(elapsed_secs, seg.last_video_pts_hns);

            if let Err(err) =
                seg.writer
                    .write_video_frame(pixels_guard.as_slice(), pts_hns, frame_dur_hns)
            {
                let msg = format!("{err:#}");
                tracing::error!(error = %msg, "Erro ao codificar quadro de vídeo no Replay Buffer.");
                let broken = active.take();
                if let Some(b) = broken {
                    let _ = std::fs::remove_file(&b.path);
                }
                set_replay_status(&status, ReplayStatus::Error(msg));
                drop(pixels_guard);
                drain_remaining_frames_to_pool(&frame_rx, &pool);
                break;
            }

            seg.last_video_pts_hns = Some(pts_hns);
            seg.video_frames_written = seg.video_frames_written.saturating_add(1);

            // Devolve o buffer de pixels imediatamente após a cópia para IMFMediaBuffer
            drop(pixels_guard);

            if let Err(err) = drain_audio_into_segment(
                seg,
                audio_tap.as_mut(),
                &mut audio_f32_buf,
                &mut audio_i16_buf,
            ) {
                tracing::warn!(
                    error = %format!("{err:#}"),
                    "Erro ao gravar bloco de áudio AAC no segmento de replay."
                );
            }

            let active_elapsed_secs = seg
                .last_video_pts_hns
                .map(|hns| (hns as f64 / HNS_PER_SEC as f64) + (1.0 / f64::from(seg.fps.max(1))))
                .unwrap_or(0.0);

            update_buffering_status(
                &ring,
                &status,
                cfg.duration_secs,
                active_elapsed_secs,
                last_hw_accel,
                dropped_counter.load(Ordering::Relaxed),
            );
        }
    }

    // Encerramento limpo: finaliza segmento aberto e limpa cache não-pinado
    if let Some(seg) = active.take() {
        let _ = seg.writer.finalize();
        let _ = std::fs::remove_file(&seg.path);
    }
    if let Ok(mut guard) = ring.lock() {
        guard.clear_all();
    }
    drain_remaining_frames_to_pool(&frame_rx, &pool);
}

fn open_next_segment(
    cfg: &ReplayConfig,
    width: u32,
    height: u32,
    started_at: Instant,
    audio_tap: Option<&AudioReplayTap>,
    ring: &Arc<Mutex<ReplayRing>>,
) -> Result<ActiveSegment> {
    let (seq_id, path) = {
        let mut guard = ring
            .lock()
            .map_err(|_| anyhow!("Mutex do ReplayRing envenenado"))?;
        guard.next_segment_path()
    };

    let (audio_sample_rate, audio_channels) = match audio_tap {
        Some(tap) if cfg.include_audio => (tap.sample_rate(), tap.channels()),
        _ => (48_000, 2),
    };

    let include_audio =
        cfg.include_audio && audio_tap.is_some() && is_mf_aac_supported_audio(audio_sample_rate, audio_channels);

    let params = SegmentEncodeParams {
        width,
        height,
        fps: cfg.fps,
        bitrate_mbps: cfg.bitrate_mbps,
        include_audio: cfg.include_audio && audio_tap.is_some(),
        audio_sample_rate,
        audio_channels,
    };

    let (writer, hw_accel) = SegmentWriter::open(&path, &params)?;
    let has_audio = writer.has_audio() && include_audio;

    tracing::debug!(
        seq_id,
        path = %path.display(),
        width,
        height,
        fps = cfg.fps,
        hw_accel,
        has_audio,
        "Novo segmento de Replay Buffer aberto."
    );

    Ok(ActiveSegment {
        seq_id,
        path,
        writer,
        hw_accel,
        started_at,
        last_video_pts_hns: None,
        video_frames_written: 0,
        audio_frames_written: 0,
        audio_sample_rate,
        audio_channels,
        fps: cfg.fps,
    })
}

fn drain_audio_into_segment(
    seg: &mut ActiveSegment,
    audio_tap: Option<&mut AudioReplayTap>,
    f32_buf: &mut [f32],
    i16_buf: &mut Vec<i16>,
) -> Result<()> {
    let Some(tap) = audio_tap else {
        return Ok(());
    };
    if !seg.writer.has_audio() || seg.audio_channels == 0 || seg.audio_sample_rate == 0 {
        discard_pending_audio(Some(tap), f32_buf);
        return Ok(());
    }

    let ch = usize::from(seg.audio_channels);
    // Garante leitura sempre em múltiplos exatos da contagem de canais
    let aligned_cap = (f32_buf.len() / ch) * ch;
    if aligned_cap == 0 {
        return Ok(());
    }

    loop {
        let avail = tap.occupied_samples();
        let to_read = ((avail / ch) * ch).min(aligned_cap);
        if to_read == 0 {
            break;
        }
        let n = tap.pop_slice(&mut f32_buf[..to_read]);
        let aligned_n = (n / ch) * ch;
        if aligned_n == 0 {
            break;
        }

        let frames_in_chunk = (aligned_n / ch) as u64;
        let pts_hns = ((seg.audio_frames_written.saturating_mul(HNS_PER_SEC as u64))
            / u64::from(seg.audio_sample_rate)) as i64;
        let dur_hns = ((frames_in_chunk.saturating_mul(HNS_PER_SEC as u64))
            / u64::from(seg.audio_sample_rate))
        .max(1) as i64;

        convert_f32_to_pcm_i16(&f32_buf[..aligned_n], i16_buf);
        seg.writer.write_audio_pcm(i16_buf, pts_hns, dur_hns)?;
        seg.audio_frames_written = seg.audio_frames_written.saturating_add(frames_in_chunk);

        if n < to_read {
            break;
        }
    }

    Ok(())
}

fn discard_pending_audio(audio_tap: Option<&mut AudioReplayTap>, scratch: &mut [f32]) {
    let Some(tap) = audio_tap else {
        return;
    };
    while tap.pop_slice(scratch) > 0 {}
}

fn finalize_and_push_segment(
    mut seg: ActiveSegment,
    audio_tap: Option<&mut AudioReplayTap>,
    f32_buf: &mut [f32],
    i16_buf: &mut Vec<i16>,
    ring: &Arc<Mutex<ReplayRing>>,
) {
    let _ = drain_audio_into_segment(&mut seg, audio_tap, f32_buf, i16_buf);

    let (enc_w, enc_h) = seg.writer.encoded_dimensions();
    let has_audio = seg.writer.has_audio();
    let duration_secs = seg
        .last_video_pts_hns
        .map(|hns| (hns as f64 / HNS_PER_SEC as f64) + (1.0 / f64::from(seg.fps.max(1))))
        .unwrap_or(0.0);

    if seg.video_frames_written == 0 {
        let _ = seg.writer.finalize();
        let _ = std::fs::remove_file(&seg.path);
        return;
    }

    match seg.writer.finalize() {
        Ok(size_bytes) => {
            let completed = CompletedSegment {
                seq_id: seg.seq_id,
                path: seg.path,
                duration_secs,
                width: enc_w,
                height: enc_h,
                fps: seg.fps,
                has_audio,
                audio_sample_rate: seg.audio_sample_rate,
                audio_channels: seg.audio_channels,
                size_bytes,
            };
            if let Ok(mut guard) = ring.lock() {
                let _ = guard.push_completed(completed);
            }
        }
        Err(err) => {
            tracing::warn!(
                seq_id = seg.seq_id,
                path = %seg.path.display(),
                error = %format!("{err:#}"),
                "Falha ao finalizar segmento MP4 do Replay Buffer; removendo arquivo parcial."
            );
            let _ = std::fs::remove_file(&seg.path);
        }
    }
}

fn update_buffering_status(
    ring: &Arc<Mutex<ReplayRing>>,
    status: &Arc<RwLock<ReplayStatus>>,
    target_secs: u32,
    active_elapsed_secs: f64,
    hw_accel: bool,
    dropped_frames: u64,
) {
    let (ring_secs, segment_count, cache_bytes) = match ring.lock() {
        Ok(guard) => (
            guard.buffered_duration_secs(),
            guard.segment_count(),
            guard.total_bytes(),
        ),
        Err(poisoned) => {
            let g = poisoned.into_inner();
            (g.buffered_duration_secs(), g.segment_count(), g.total_bytes())
        }
    };

    let buffered_secs = ring_secs + active_elapsed_secs.max(0.0);

    set_replay_status(
        status,
        ReplayStatus::Buffering {
            buffered_secs,
            target_secs,
            segment_count,
            cache_bytes,
            hw_accel,
            dropped_frames,
        },
    );
}

fn drain_remaining_frames_to_pool(frame_rx: &Receiver<ReplayVideoFrame>, pool: &FrameBufferPool) {
    while let Ok(frame) = frame_rx.try_recv() {
        pool.recycle(frame.bgra_pixels);
    }
}
