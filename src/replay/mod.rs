//! Infraestrutura do Replay Buffer (Instant Replay): tipos de frame, pool reciclável BGRA8,
//! gerenciador de buffer rolante de segmentos (5s), encoder GPU Media Foundation e worker dedicado.

pub mod encoder;
pub mod engine;
pub mod ring;
pub mod stitcher;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[allow(dead_code)]
pub const DEFAULT_FRAME_QUEUE_CAPACITY: usize = 4;
#[allow(dead_code)]
pub const DEFAULT_POOL_CAPACITY: usize = 6;

/// Frame cru de vídeo capturado de forma assíncrona via PBO OpenGL (BGRA8, orientação do FBO,
/// sem flip nem conversão na CPU).
#[allow(dead_code)]
#[derive(Debug)]
pub struct ReplayVideoFrame {
    pub width: u32,
    pub height: u32,
    pub timestamp: Instant,
    pub bgra_pixels: Vec<u8>,
}

/// Pool reciclável de buffers `Vec<u8>` baseado em canal limitado para evitar realocações
/// de ~8 MB por frame (~1080p BGRA8) durante a gravação contínua do Replay Buffer.
#[derive(Clone)]
pub struct FrameBufferPool {
    return_tx: SyncSender<Vec<u8>>,
    acquire_rx: Arc<Mutex<Receiver<Vec<u8>>>>,
}

impl FrameBufferPool {
    /// Cria um pool com capacidade fixa (ex.: `6` buffers).
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        let (return_tx, acquire_rx) = mpsc::sync_channel::<Vec<u8>>(cap);
        Self {
            return_tx,
            acquire_rx: Arc::new(Mutex::new(acquire_rx)),
        }
    }

    /// Obtém um buffer reciclado (sem bloquear) ajustado para `byte_len`, ou aloca um novo se vazio.
    pub fn acquire(&self, byte_len: usize) -> Vec<u8> {
        let recycled = self
            .acquire_rx
            .try_lock()
            .ok()
            .and_then(|rx| rx.try_recv().ok());

        match recycled {
            Some(mut buf) => {
                buf.resize(byte_len, 0);
                buf
            }
            None => vec![0_u8; byte_len],
        }
    }

    /// Devolve um buffer ao pool sem bloquear (mantendo sua capacidade alocada).
    /// Se o pool já estiver cheio, descarta o buffer silenciosamente.
    pub fn recycle(&self, mut buf: Vec<u8>) {
        buf.clear();
        let _ = self.return_tx.try_send(buf);
    }
}

/// Sink não-bloqueante acoplado ao `MpvEngine` para enviar frames do tap PBO ao encoder de replay.
///
/// - Nunca bloqueia a renderização OpenGL ou a UI thread (`try_send`).
/// - Quando a fila enche, devolve o `Vec<u8>` imediatamente ao `FrameBufferPool` e conta `dropped_frames`.
/// - Aplica pacing simples de `target_fps` (ex.: captura a 30 fps mesmo com o jogo rodando a 60 fps).
pub struct ReplayFrameSink {
    sender: SyncSender<ReplayVideoFrame>,
    pool: FrameBufferPool,
    target_fps: u32,
    last_submitted: Option<Instant>,
    submitted_frames: Arc<AtomicU64>,
    dropped_frames: Arc<AtomicU64>,
}

#[allow(dead_code)]
impl ReplayFrameSink {
    /// Cria o par `(ReplayFrameSink, Receiver<ReplayVideoFrame>, FrameBufferPool)` com fila limitada.
    pub fn channel(
        target_fps: u32,
        queue_capacity: usize,
        pool_capacity: usize,
    ) -> (Self, Receiver<ReplayVideoFrame>, FrameBufferPool) {
        let q_cap = queue_capacity.max(1);
        let (sender, receiver) = mpsc::sync_channel::<ReplayVideoFrame>(q_cap);
        let pool = FrameBufferPool::new(pool_capacity);
        let sink = Self {
            sender,
            pool: pool.clone(),
            target_fps: target_fps.max(1),
            last_submitted: None,
            submitted_frames: Arc::new(AtomicU64::new(0)),
            dropped_frames: Arc::new(AtomicU64::new(0)),
        };
        (sink, receiver, pool)
    }

    /// Verifica se o intervalo mínimo de pacing para `target_fps` já decorreu em `now`.
    ///
    /// Usa margem de 85% do período nominal para tolerar jitter de vsync/DWM sem perder metade
    /// dos quadros quando jogo e replay operam na mesma taxa (ex.: 60 fps / 60 fps), mas ainda
    /// descartando quadros intermediários com precisão (ex.: jogo a 60 fps com replay a 30 fps).
    pub fn should_capture_at(&self, now: Instant) -> bool {
        let Some(last) = self.last_submitted else {
            return true;
        };
        let min_interval = Duration::from_secs_f64(0.85_f64 / f64::from(self.target_fps.max(1)));
        now.saturating_duration_since(last) >= min_interval
    }

    /// Versão conveniente de `should_capture_at` usando `Instant::now()`.
    pub fn should_capture_now(&self) -> bool {
        self.should_capture_at(Instant::now())
    }

    /// Solicita um buffer do `FrameBufferPool` com `byte_len` bytes.
    pub fn acquire_buffer(&self, byte_len: usize) -> Vec<u8> {
        self.pool.acquire(byte_len)
    }

    /// Devolve um buffer ao `FrameBufferPool` caso uma leitura seja abortada antes do envio.
    pub fn recycle_buffer(&self, buf: Vec<u8>) {
        self.pool.recycle(buf);
    }

    /// Marca o instante de pacing quando um quadro é agendado no pipeline PBO assíncrono.
    pub fn mark_capture_scheduled(&mut self, now: Instant) {
        self.last_submitted = Some(now);
    }

    /// Envia um frame de vídeo sem jamais bloquear.
    ///
    /// Se o canal estiver cheio (ou desconectado), devolve o `Vec<u8>` imediatamente ao pool
    /// e incrementa `dropped_frames`.
    pub fn try_submit(&mut self, frame: ReplayVideoFrame) -> bool {
        let ts = frame.timestamp;
        match self.sender.try_send(frame) {
            Ok(()) => {
                if self.last_submitted.is_none_or(|prev| ts > prev) {
                    self.last_submitted = Some(ts);
                }
                self.submitted_frames.fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(TrySendError::Full(rejected) | TrySendError::Disconnected(rejected)) => {
                self.pool.recycle(rejected.bgra_pixels);
                self.dropped_frames.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    pub fn target_fps(&self) -> u32 {
        self.target_fps
    }

    pub fn submitted_frames(&self) -> u64 {
        self.submitted_frames.load(Ordering::Relaxed)
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }

    pub fn submitted_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.submitted_frames)
    }

    pub fn dropped_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.dropped_frames)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_buffer_pool_recycles_allocated_memory_without_blocking() {
        let pool = FrameBufferPool::new(2);
        let buf = pool.acquire(1024);
        let original_ptr = buf.as_ptr();
        let original_cap = buf.capacity();
        assert_eq!(buf.len(), 1024);

        pool.recycle(buf);

        // Próxima aquisição deve reaproveitar exatamente o mesmo buffer alocado (zero realocação)
        let reused = pool.acquire(1024);
        assert_eq!(reused.len(), 1024);
        assert_eq!(reused.as_ptr(), original_ptr);
        assert_eq!(reused.capacity(), original_cap);

        // Encher o pool além da capacidade não bloqueia
        pool.recycle(reused);
        pool.recycle(vec![1_u8; 512]);
        pool.recycle(vec![2_u8; 512]);
        pool.recycle(vec![3_u8; 512]);
    }

    #[test]
    fn replay_frame_sink_drops_recycles_and_paces_fps_without_blocking() {
        let (mut sink, rx, pool) = ReplayFrameSink::channel(30, 2, 4);
        let t0 = Instant::now();

        // Primeiro quadro sempre permitido pelo pacing
        assert!(sink.should_capture_at(t0));

        // Envia 2 quadros preenchendo a fila de capacidade 2
        let b1 = sink.acquire_buffer(64);
        assert!(sink.try_submit(ReplayVideoFrame {
            width: 4,
            height: 4,
            timestamp: t0,
            bgra_pixels: b1,
        }));

        // 16 ms depois (< 85% de 33.3 ms para 30 fps) -> pacing segura o quadro intermediário
        assert!(!sink.should_capture_at(t0 + Duration::from_millis(16)));
        // 33 ms depois -> pacing libera próximo quadro
        let t1 = t0 + Duration::from_millis(33);
        assert!(sink.should_capture_at(t1));

        let b2 = sink.acquire_buffer(64);
        assert!(sink.try_submit(ReplayVideoFrame {
            width: 4,
            height: 4,
            timestamp: t1,
            bgra_pixels: b2,
        }));

        // 3º quadro com a fila cheia NÃO bloqueia, incrementa dropped_frames e recicla o Vec<u8>
        let b3 = sink.acquire_buffer(64);
        let b3_ptr = b3.as_ptr();
        let t2 = t1 + Duration::from_millis(34);
        assert!(!sink.try_submit(ReplayVideoFrame {
            width: 4,
            height: 4,
            timestamp: t2,
            bgra_pixels: b3,
        }));

        assert_eq!(sink.submitted_frames(), 2);
        assert_eq!(sink.dropped_frames(), 1);

        // O buffer rejeitado foi devolvido imediatamente ao pool
        let recycled = sink.acquire_buffer(64);
        assert_eq!(recycled.as_ptr(), b3_ptr);
        pool.recycle(recycled);

        // Drena a fila e recicla pelo lado do consumidor
        let f1 = rx.try_recv();
        let f2 = rx.try_recv();
        assert!(f1.is_ok() && f2.is_ok());
        if let Ok(frame) = f1 {
            pool.recycle(frame.bgra_pixels);
        }
        if let Ok(frame) = f2 {
            pool.recycle(frame.bgra_pixels);
        }
    }
}
