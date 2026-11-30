use anyhow::{anyhow, bail, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    Device, Host, SampleFormat, SampleRate, Stream, StreamConfig, SupportedStreamConfig,
    SupportedStreamConfigRange,
};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Instant;

pub const MIN_BUFFER_MS: u32 = 10;
pub const MAX_BUFFER_MS: u32 = 50;
pub const DEFAULT_BUFFER_MS: u32 = 20;

pub const MIN_VOLUME: f32 = 0.0;
pub const MAX_VOLUME: f32 = 1.5;
pub const DEFAULT_VOLUME: f32 = 1.0;

pub const MIN_DELAY_OFFSET_MS: i32 = -20;
pub const MAX_DELAY_OFFSET_MS: i32 = 200;

pub const MIN_EFFECTIVE_TARGET_MS: u32 = 5;
pub const MAX_EFFECTIVE_TARGET_MS: u32 = 250;

const PREFERRED_SAMPLE_RATE: u32 = 48_000;
const STEREO_CHANNELS: usize = 2;
const GAIN_RAMP_MS: f32 = 8.0;
const MIN_RING_CAPACITY_MS: u64 = 500;
/// ~1.0s em estéreo a 48 kHz (ou 500 ms a 96 kHz) para absorver jitter do encoder de Replay Buffer.
const REPLAY_AUDIO_TAP_CAPACITY_SAMPLES: usize = 48_000 * STEREO_CHANNELS;

/// Configuração do pipeline de áudio WASAPI desacoplado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPassthroughConfig {
    pub input_device_name: String,
    /// `None` seleciona o dispositivo de saída padrão WASAPI.
    pub output_device_name: Option<String>,
    /// Latência-alvo base do buffer intermediário em milissegundos (clampada em `10..=50`, default `20`).
    pub target_buffer_ms: u32,
}

impl AudioPassthroughConfig {
    pub fn clamped_buffer_ms(&self) -> u32 {
        clamp_buffer_ms(self.target_buffer_ms)
    }
}

/// Estado atual do motor de áudio WASAPI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioStatus {
    Stopped,
    Running {
        input_name: String,
        output_name: String,
        input_rate: u32,
        output_rate: u32,
        channels: u16,
        buffer_ms: u32,
    },
    Error(String),
}

/// Snapshot leve de telemetria lido sem bloqueio a partir de contadores atômicos.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioTelemetrySnapshot {
    pub buffered_frames: usize,
    pub target_frames: usize,
    pub effective_target_ms: u32,
    pub underruns: u64,
    pub overruns: u64,
    pub resets: u64,
    pub sample_rate: u32,
}

enum AudioCommand {
    Start(AudioPassthroughConfig),
    Reset,
    #[allow(dead_code)]
    SwitchDevices {
        input_device_name: String,
        output_device_name: Option<String>,
    },
    #[allow(dead_code)]
    Stop,
    StreamError {
        generation: u64,
        message: String,
    },
    Shutdown,
}

/// Controles em tempo real puramente atômicos compartilhados entre a UI thread e o callback WASAPI.
struct AudioLiveControls {
    volume_bits: AtomicU32,
    muted: AtomicBool,
    delay_offset_ms: AtomicI32,
    base_buffer_ms: AtomicU32,
}

impl AudioLiveControls {
    fn new(base_buffer_ms: u32) -> Self {
        Self {
            volume_bits: AtomicU32::new(DEFAULT_VOLUME.to_bits()),
            muted: AtomicBool::new(false),
            delay_offset_ms: AtomicI32::new(0),
            base_buffer_ms: AtomicU32::new(clamp_buffer_ms(base_buffer_ms)),
        }
    }

    fn set_volume(&self, volume: f32) {
        if !volume.is_finite() {
            return;
        }
        let clamped = clamp_volume(volume);
        self.volume_bits.store(clamped.to_bits(), Ordering::Relaxed);
    }

    fn volume(&self) -> f32 {
        clamp_volume(f32::from_bits(self.volume_bits.load(Ordering::Relaxed)))
    }

    #[allow(dead_code)]
    fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    fn toggle_mute(&self) -> bool {
        let was_muted = self.muted.fetch_xor(true, Ordering::AcqRel);
        !was_muted
    }

    fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    fn set_buffer_ms(&self, ms: u32) {
        self.base_buffer_ms
            .store(clamp_buffer_ms(ms), Ordering::Relaxed);
    }

    fn buffer_ms(&self) -> u32 {
        clamp_buffer_ms(self.base_buffer_ms.load(Ordering::Relaxed))
    }

    #[allow(dead_code)]
    fn set_delay_offset_ms(&self, offset_ms: i32) {
        self.delay_offset_ms
            .store(clamp_delay_offset_ms(offset_ms), Ordering::Relaxed);
    }

    fn nudge_delay_ms(&self, delta_ms: i32) -> i32 {
        let mut current = self.delay_offset_ms.load(Ordering::Acquire);
        loop {
            let next = clamp_delay_offset_ms(current.saturating_add(delta_ms));
            match self.delay_offset_ms.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return next,
                Err(observed) => current = observed,
            }
        }
    }

    fn delay_offset_ms(&self) -> i32 {
        clamp_delay_offset_ms(self.delay_offset_ms.load(Ordering::Relaxed))
    }

    fn effective_target_ms(&self) -> u32 {
        effective_target_ms(self.buffer_ms(), self.delay_offset_ms())
    }
}

#[derive(Default)]
struct SharedTelemetry {
    buffered_frames: AtomicUsize,
    target_frames: AtomicUsize,
    effective_target_ms: AtomicU32,
    underruns: AtomicU64,
    overruns: AtomicU64,
    resets: AtomicU64,
    sample_rate: AtomicU32,
}

impl SharedTelemetry {
    fn reset_session(&self, target_frames: usize, effective_ms: u32, sample_rate: u32) {
        self.buffered_frames.store(0, Ordering::Relaxed);
        self.target_frames.store(target_frames, Ordering::Relaxed);
        self.effective_target_ms
            .store(effective_ms, Ordering::Relaxed);
        self.underruns.store(0, Ordering::Relaxed);
        self.overruns.store(0, Ordering::Relaxed);
        self.sample_rate.store(sample_rate, Ordering::Relaxed);
    }

    fn snapshot(&self) -> AudioTelemetrySnapshot {
        AudioTelemetrySnapshot {
            buffered_frames: self.buffered_frames.load(Ordering::Relaxed),
            target_frames: self.target_frames.load(Ordering::Relaxed),
            effective_target_ms: self.effective_target_ms.load(Ordering::Relaxed),
            underruns: self.underruns.load(Ordering::Relaxed),
            overruns: self.overruns.load(Ordering::Relaxed),
            resets: self.resets.load(Ordering::Relaxed),
            sample_rate: self.sample_rate.load(Ordering::Relaxed),
        }
    }
}

/// Clampa o volume para o intervalo suportado (`0.0..=1.5`).
#[inline]
pub fn clamp_volume(volume: f32) -> f32 {
    if !volume.is_finite() {
        DEFAULT_VOLUME
    } else {
        volume.clamp(MIN_VOLUME, MAX_VOLUME)
    }
}

/// Clampa a latência base do buffer de áudio para o intervalo seguro (`10..=50` ms).
#[inline]
pub fn clamp_buffer_ms(ms: u32) -> u32 {
    ms.clamp(MIN_BUFFER_MS, MAX_BUFFER_MS)
}

/// Clampa o offset fino de atraso de áudio para `-20..=200` ms.
#[inline]
pub fn clamp_delay_offset_ms(offset_ms: i32) -> i32 {
    offset_ms.clamp(MIN_DELAY_OFFSET_MS, MAX_DELAY_OFFSET_MS)
}

/// Calcula o alvo efetivo de latência (`base_buffer_ms + delay_offset_ms`) clampado em `5..=250` ms.
#[inline]
pub fn effective_target_ms(base_buffer_ms: u32, delay_offset_ms: i32) -> u32 {
    let base = i64::from(clamp_buffer_ms(base_buffer_ms));
    let offset = i64::from(clamp_delay_offset_ms(delay_offset_ms));
    (base + offset).clamp(
        i64::from(MIN_EFFECTIVE_TARGET_MS),
        i64::from(MAX_EFFECTIVE_TARGET_MS),
    ) as u32
}

/// Calcula o ganho-alvo (`0.0` quando mutado; caso contrário volume clampado em `0.0..=1.5`).
#[inline]
pub fn target_gain(volume: f32, muted: bool) -> f32 {
    if muted || !volume.is_finite() || volume <= 0.0 {
        0.0
    } else {
        clamp_volume(volume)
    }
}

/// Avança suavemente `current` em direção a `target` limitado por `max_step` (evita estalos de volume/mute).
#[inline]
pub fn ramp_gain(current: f32, target: f32, max_step: f32) -> f32 {
    if !max_step.is_finite() || max_step <= 0.0 {
        return target;
    }
    let diff = target - current;
    if diff.abs() <= max_step {
        target
    } else if diff > 0.0 {
        current + max_step
    } else {
        current - max_step
    }
}

/// Calcula o passo máximo de ganho por frame para concluir uma transição em ~8 ms.
#[inline]
pub fn gain_step_for_sample_rate(sample_rate: u32) -> f32 {
    if sample_rate == 0 {
        return 1.0;
    }
    let ramp_frames = (sample_rate as f32 * (GAIN_RAMP_MS / 1_000.0)).max(1.0);
    1.0 / ramp_frames
}

/// Soft-clipping transparente até `0.9`, comprimindo suavemente picos acima de `0.9` em `[-1.0, 1.0]`.
#[inline]
pub fn soft_clip(sample: f32) -> f32 {
    let abs = sample.abs();
    if abs <= 0.9 {
        sample
    } else {
        let excess = abs - 0.9;
        let compressed = 0.9 + 0.1 * (excess / (0.1 + excess));
        compressed.copysign(sample).clamp(-1.0, 1.0)
    }
}

/// Calcula o número de frames para um `sample_rate` e duração em ms já validada (`5..=250` ms).
#[inline]
pub fn compute_frames_for_ms(sample_rate: u32, duration_ms: u32) -> usize {
    if sample_rate == 0 {
        return 0;
    }
    let clamped_ms = duration_ms.clamp(MIN_EFFECTIVE_TARGET_MS, MAX_EFFECTIVE_TARGET_MS);
    let frames = (u64::from(sample_rate) * u64::from(clamped_ms)) / 1_000;
    (frames as usize).max(1)
}

/// Calcula o número de frames alvo para um `sample_rate` e latência base (`10..=50` ms).
#[allow(dead_code)]
pub fn compute_target_frames(sample_rate: u32, buffer_ms: u32) -> usize {
    if sample_rate == 0 {
        return 0;
    }
    let clamped_ms = clamp_buffer_ms(buffer_ms);
    let frames = (u64::from(sample_rate) * u64::from(clamped_ms)) / 1_000;
    (frames as usize).max(1)
}

/// Calcula o limite superior de frames antes do descarte de excesso por clock drift.
pub fn compute_max_buffered_frames(sample_rate: u32, target_frames: usize) -> usize {
    let jitter_margin = ((u64::from(sample_rate) * 10) / 1_000) as usize;
    target_frames
        .saturating_mul(2)
        .saturating_add(jitter_margin.max(64))
}

/// Converte amostra `i16` para `f32` normalizado em `-1.0..=1.0`.
#[inline]
pub fn i16_to_f32(sample: i16) -> f32 {
    (f32::from(sample) / 32_768.0_f32).clamp(-1.0, 1.0)
}

/// Converte amostra `u16` (offset binary centrado em `32768`) para `f32` em `-1.0..=1.0`.
#[inline]
pub fn u16_to_f32(sample: u16) -> f32 {
    ((f32::from(sample) - 32_768.0_f32) / 32_768.0_f32).clamp(-1.0, 1.0)
}

/// Converte `f32` normalizado (`-1.0..=1.0`) para `i16`.
#[inline]
pub fn f32_to_i16(sample: f32) -> i16 {
    let clamped = sample.clamp(-1.0, 1.0);
    if clamped >= 1.0 {
        i16::MAX
    } else if clamped <= -1.0 {
        i16::MIN
    } else {
        (clamped * 32_768.0_f32).round() as i16
    }
}

/// Converte `f32` normalizado (`-1.0..=1.0`) para `u16` (offset binary).
#[inline]
pub fn f32_to_u16(sample: f32) -> u16 {
    let clamped = sample.clamp(-1.0, 1.0);
    ((clamped + 1.0) * 32_767.5_f32).round().clamp(0.0, 65_535.0) as u16
}

/// Mapeia um único frame de entrada (`0`, `1`, `2` ou mais canais) para estéreo `[L, R]` sem alocações.
#[inline]
pub fn map_input_frame_to_stereo(frame: &[f32]) -> [f32; 2] {
    match frame.len() {
        0 => [0.0, 0.0],
        1 => [frame[0], frame[0]],
        _ => [frame[0], frame[1]],
    }
}

/// Escreve um frame estéreo `[L, R]` em um frame de saída de `N` canais sem alocações.
#[inline]
pub fn write_stereo_to_output_frame(stereo: [f32; 2], out_frame: &mut [f32]) {
    write_stereo_to_slice(stereo, out_frame, &|s| s);
}

#[inline]
fn map_input_slice_to_stereo<T: Copy, F: Fn(T) -> f32>(frame: &[T], to_f32: &F) -> [f32; 2] {
    match frame.len() {
        0 => [0.0, 0.0],
        1 => {
            let s = to_f32(frame[0]);
            [s, s]
        }
        _ => [to_f32(frame[0]), to_f32(frame[1])],
    }
}

#[inline]
fn write_stereo_to_slice<T: Copy, F: Fn(f32) -> T>(
    stereo: [f32; 2],
    out_frame: &mut [T],
    from_f32: &F,
) {
    match out_frame.len() {
        0 => {}
        1 => {
            out_frame[0] = from_f32(0.5 * (stereo[0] + stereo[1]));
        }
        2 => {
            out_frame[0] = from_f32(stereo[0]);
            out_frame[1] = from_f32(stereo[1]);
        }
        _ => {
            out_frame[0] = from_f32(stereo[0]);
            out_frame[1] = from_f32(stereo[1]);
            let zero = from_f32(0.0);
            for sample in &mut out_frame[2..] {
                *sample = zero;
            }
        }
    }
}

/// Reamostrador linear estéreo streaming de alocação zero para cobrir mismatch de taxa de amostragem.
struct LinearStereoResampler {
    active: bool,
    step: f64,
    phase: f64,
    prev: [f32; 2],
    has_prev: bool,
}

impl LinearStereoResampler {
    fn new(input_rate: u32, output_rate: u32) -> Self {
        let active = input_rate > 0 && output_rate > 0 && input_rate != output_rate;
        let step = if active {
            f64::from(input_rate) / f64::from(output_rate)
        } else {
            1.0
        };
        Self {
            active,
            step,
            phase: 0.0,
            prev: [0.0, 0.0],
            has_prev: false,
        }
    }

    #[inline]
    fn process_frame<F: FnMut([f32; 2])>(&mut self, curr: [f32; 2], mut emit: F) {
        if !self.active {
            emit(curr);
            return;
        }

        if !self.has_prev {
            self.prev = curr;
            self.has_prev = true;
            return;
        }

        while self.phase < 1.0 {
            let frac = self.phase as f32;
            let out = [
                self.prev[0] + (curr[0] - self.prev[0]) * frac,
                self.prev[1] + (curr[1] - self.prev[1]) * frac,
            ];
            emit(out);
            self.phase += self.step;
        }
        self.phase -= 1.0;
        self.prev = curr;
    }
}

/// Empurra um frame estéreo no `ringbuf` sem bloqueio; contabiliza overrun se o buffer estiver cheio.
#[inline]
fn push_stereo_frame(prod: &mut HeapProd<f32>, frame: [f32; 2], overruns: &AtomicU64) {
    if prod.vacant_len() < STEREO_CHANNELS {
        overruns.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let _ = prod.try_push(frame[0]);
    let _ = prod.try_push(frame[1]);
}

/// Estado do consumidor em tempo real (callback de saída WASAPI), sem alocações nem locks.
struct OutputConsumerState {
    cons: HeapCons<f32>,
    sample_rate: u32,
    last_target_frames: usize,
    primed: bool,
    current_gain: f32,
    gain_step: f32,
    controls: Arc<AudioLiveControls>,
    telemetry: Arc<SharedTelemetry>,
}

impl OutputConsumerState {
    fn new(
        cons: HeapCons<f32>,
        sample_rate: u32,
        initial_target_frames: usize,
        controls: Arc<AudioLiveControls>,
        telemetry: Arc<SharedTelemetry>,
    ) -> Self {
        Self {
            cons,
            sample_rate,
            last_target_frames: initial_target_frames,
            primed: false,
            current_gain: 0.0,
            gain_step: gain_step_for_sample_rate(sample_rate),
            controls,
            telemetry,
        }
    }

    #[inline]
    fn next_gained_stereo(&mut self, desired_gain: f32, had_underrun: &mut bool) -> [f32; 2] {
        if let (Some(l), Some(r)) = (self.cons.try_pop(), self.cons.try_pop()) {
            self.current_gain = ramp_gain(self.current_gain, desired_gain, self.gain_step);
            [
                soft_clip(l * self.current_gain),
                soft_clip(r * self.current_gain),
            ]
        } else {
            self.current_gain = ramp_gain(self.current_gain, 0.0, self.gain_step);
            *had_underrun = true;
            [0.0, 0.0]
        }
    }

    /// Atualiza alvo dinâmico de delay, checa pre-fill e aplica descarte controlado de excesso.
    /// Retorna `true` se o buffer está pronto para drenagem ou `false` se deve emitir silêncio (pre-fill).
    fn prepare_block(&mut self) -> bool {
        let eff_ms = self.controls.effective_target_ms();
        let target_frames = compute_frames_for_ms(self.sample_rate, eff_ms);

        self.telemetry
            .effective_target_ms
            .store(eff_ms, Ordering::Relaxed);
        self.telemetry
            .target_frames
            .store(target_frames, Ordering::Relaxed);

        let avail_frames = self.cons.occupied_len() / STEREO_CHANNELS;

        // Se o usuário aumentou o delay-alvo e o buffer está abaixo do novo alvo, entra em pre-fill.
        if target_frames > self.last_target_frames && avail_frames < target_frames {
            self.primed = false;
        }

        if !self.primed {
            self.last_target_frames = target_frames;
            if avail_frames < target_frames {
                self.current_gain = 0.0;
                self.telemetry
                    .buffered_frames
                    .store(avail_frames, Ordering::Relaxed);
                return false;
            }
            self.primed = true;
        }

        let jitter_margin = ((u64::from(self.sample_rate) * 10) / 1_000).max(64) as usize;
        let max_steady_frames = compute_max_buffered_frames(self.sample_rate, target_frames);
        let delay_decreased = target_frames < self.last_target_frames;
        let trim_threshold = if delay_decreased {
            target_frames.saturating_add(jitter_margin)
        } else {
            max_steady_frames
        };

        if avail_frames > trim_threshold {
            let excess_frames = avail_frames.saturating_sub(target_frames);
            let _ = self.cons.skip(excess_frames * STEREO_CHANNELS);
            if !delay_decreased || avail_frames > max_steady_frames {
                self.telemetry.overruns.fetch_add(1, Ordering::Relaxed);
            }
        }

        self.last_target_frames = target_frames;
        true
    }

    /// Especialização direta `f32` (formato nativo padrão WASAPI) usando `write_stereo_to_output_frame`.
    fn fill_output_f32(&mut self, output: &mut [f32], out_channels: usize) {
        if out_channels == 0 || output.is_empty() {
            return;
        }

        if !self.prepare_block() {
            output.fill(0.0);
            return;
        }

        let desired_gain = target_gain(self.controls.volume(), self.controls.is_muted());
        let mut had_underrun = false;

        for out_frame in output.chunks_exact_mut(out_channels) {
            let stereo = self.next_gained_stereo(desired_gain, &mut had_underrun);
            write_stereo_to_output_frame(stereo, out_frame);
        }

        if had_underrun {
            self.telemetry.underruns.fetch_add(1, Ordering::Relaxed);
            self.primed = false;
        }

        let remaining_frames = self.cons.occupied_len() / STEREO_CHANNELS;
        self.telemetry
            .buffered_frames
            .store(remaining_frames, Ordering::Relaxed);
    }

    /// Preenche o buffer de saída do callback `cpal` para formatos inteiros (`i16`/`u16`).
    fn fill_output<T: Copy, F: Fn(f32) -> T>(
        &mut self,
        output: &mut [T],
        out_channels: usize,
        from_f32: &F,
    ) {
        if out_channels == 0 || output.is_empty() {
            return;
        }

        if !self.prepare_block() {
            output.fill(from_f32(0.0));
            return;
        }

        let desired_gain = target_gain(self.controls.volume(), self.controls.is_muted());
        let mut had_underrun = false;

        for out_frame in output.chunks_exact_mut(out_channels) {
            let stereo = self.next_gained_stereo(desired_gain, &mut had_underrun);
            write_stereo_to_slice(stereo, out_frame, from_f32);
        }

        if had_underrun {
            self.telemetry.underruns.fetch_add(1, Ordering::Relaxed);
            self.primed = false;
        }

        let remaining_frames = self.cons.occupied_len() / STEREO_CHANNELS;
        self.telemetry
            .buffered_frames
            .store(remaining_frames, Ordering::Relaxed);
    }
}

/// Consumidor lock-free do tap de áudio de Replay Buffer.
///
/// Recebe amostras estéreo `f32` já normalizadas e reamostradas para a taxa da sessão WASAPI
/// **antes do mute local do fone**, garantindo que silenciar o áudio nos fones não deixe
/// o clipe gravado mudo. Sobrevive automaticamente a `AudioCommand::Reset` (`Ctrl+R`).
#[allow(dead_code)]
pub struct AudioReplayTap {
    consumer: HeapCons<f32>,
    sample_rate: Arc<AtomicU32>,
    channels: Arc<AtomicU16>,
    dropped_samples: Arc<AtomicU64>,
}

#[allow(dead_code)]
impl AudioReplayTap {
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate.load(Ordering::Acquire)
    }

    pub fn channels(&self) -> u16 {
        self.channels.load(Ordering::Acquire)
    }

    pub fn dropped_samples(&self) -> u64 {
        self.dropped_samples.load(Ordering::Relaxed)
    }

    pub fn occupied_samples(&self) -> usize {
        self.consumer.occupied_len()
    }

    /// Drena amostras estéreo `f32` intercaladas (`[L, R, L, R, ...]`) sem bloquear.
    pub fn pop_slice(&mut self, dst: &mut [f32]) -> usize {
        self.consumer.pop_slice(dst)
    }
}

/// Estado compartilhado do tap de áudio de replay acoplado ao `AudioEngine`.
///
/// Quando `enabled == false` (padrão), o callback WASAPI faz apenas um único `load(Relaxed)`
/// com custo estritamente zero (sem lock, sem alocação e sem cópia).
struct SharedReplayAudioTap {
    enabled: AtomicBool,
    sample_rate: Arc<AtomicU32>,
    channels: Arc<AtomicU16>,
    dropped_samples: Arc<AtomicU64>,
    producer: Mutex<Option<HeapProd<f32>>>,
}

impl Default for SharedReplayAudioTap {
    fn default() -> Self {
        Self {
            enabled: AtomicBool::new(false),
            sample_rate: Arc::new(AtomicU32::new(PREFERRED_SAMPLE_RATE)),
            channels: Arc::new(AtomicU16::new(STEREO_CHANNELS as u16)),
            dropped_samples: Arc::new(AtomicU64::new(0)),
            producer: Mutex::new(None),
        }
    }
}

impl SharedReplayAudioTap {
    #[inline]
    fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    fn set_sample_rate(&self, rate: u32) {
        if rate > 0 {
            self.sample_rate.store(rate, Ordering::Release);
        }
    }

    fn enable(&self, initial_sample_rate: u32) -> AudioReplayTap {
        let rb = HeapRb::<f32>::new(REPLAY_AUDIO_TAP_CAPACITY_SAMPLES);
        let (prod, cons) = rb.split();

        let rate = if initial_sample_rate > 0 {
            initial_sample_rate
        } else {
            PREFERRED_SAMPLE_RATE
        };
        self.sample_rate.store(rate, Ordering::Release);
        self.channels
            .store(STEREO_CHANNELS as u16, Ordering::Release);
        self.dropped_samples.store(0, Ordering::Relaxed);

        match self.producer.lock() {
            Ok(mut guard) => *guard = Some(prod),
            Err(poisoned) => *poisoned.into_inner() = Some(prod),
        }
        self.enabled.store(true, Ordering::Release);

        AudioReplayTap {
            consumer: cons,
            sample_rate: Arc::clone(&self.sample_rate),
            channels: Arc::clone(&self.channels),
            dropped_samples: Arc::clone(&self.dropped_samples),
        }
    }

    fn disable(&self) {
        self.enabled.store(false, Ordering::Release);
        match self.producer.lock() {
            Ok(mut guard) => {
                let _ = guard.take();
            }
            Err(poisoned) => {
                let _ = poisoned.into_inner().take();
            }
        }
    }
}

/// Envia um frame estéreo `[L, R]` ao tap de replay sem bloquear nem alocar, preservando
/// alinhamento de canais (nunca insere apenas L sem R em caso de saturação).
#[inline]
fn push_replay_tap_stereo_frame(
    tap_prod: &mut HeapProd<f32>,
    stereo: [f32; 2],
    dropped_samples: &AtomicU64,
) {
    if tap_prod.vacant_len() >= STEREO_CHANNELS {
        let _ = tap_prod.push_slice(&stereo);
    } else {
        dropped_samples.fetch_add(STEREO_CHANNELS as u64, Ordering::Relaxed);
    }
}

/// Handle thread-safe (`Send`) para o pipeline de áudio WASAPI em thread dedicada.
///
/// Todos os `cpal::Stream`s residem exclusivamente na thread worker interna.
pub struct AudioEngine {
    cmd_tx: Option<Sender<AudioCommand>>,
    worker: Option<JoinHandle<()>>,
    status: Arc<RwLock<AudioStatus>>,
    controls: Arc<AudioLiveControls>,
    telemetry: Arc<SharedTelemetry>,
    replay_tap: Arc<SharedReplayAudioTap>,
}

impl AudioEngine {
    /// Inicializa o motor e sobe a thread worker dedicada de áudio WASAPI.
    pub fn new() -> Result<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<AudioCommand>();
        let status = Arc::new(RwLock::new(AudioStatus::Stopped));
        let controls = Arc::new(AudioLiveControls::new(DEFAULT_BUFFER_MS));
        let telemetry = Arc::new(SharedTelemetry::default());
        let replay_tap = Arc::new(SharedReplayAudioTap::default());

        let worker_tx = cmd_tx.clone();
        let worker_status = Arc::clone(&status);
        let worker_controls = Arc::clone(&controls);
        let worker_telemetry = Arc::clone(&telemetry);
        let worker_replay_tap = Arc::clone(&replay_tap);

        let worker = thread::Builder::new()
            .name("audio-wasapi".to_string())
            .spawn(move || {
                audio_worker_loop(
                    cmd_rx,
                    worker_tx,
                    worker_status,
                    worker_controls,
                    worker_telemetry,
                    worker_replay_tap,
                );
            })
            .map_err(|err| anyhow!("falha ao criar thread dedicada de áudio WASAPI: {err}"))?;

        Ok(Self {
            cmd_tx: Some(cmd_tx),
            worker: Some(worker),
            status,
            controls,
            telemetry,
            replay_tap,
        })
    }

    /// Solicita o início (ou troca) do passthrough de áudio de forma não-bloqueante.
    pub fn start(&self, config: AudioPassthroughConfig) -> Result<()> {
        let Some(tx) = &self.cmd_tx else {
            bail!("AudioEngine já foi encerrado");
        };
        self.controls.set_buffer_ms(config.clamped_buffer_ms());
        tx.send(AudioCommand::Start(config))
            .map_err(|_| anyhow!("thread dedicada de áudio não está mais ativa"))?;
        Ok(())
    }

    /// Alterna dispositivos de entrada/saída mantendo os controles de volume/mute/buffer ativos.
    #[allow(dead_code)]
    pub fn switch_devices(
        &self,
        input_device_name: String,
        output_device_name: Option<String>,
    ) -> Result<()> {
        let Some(tx) = &self.cmd_tx else {
            bail!("AudioEngine já foi encerrado");
        };
        tx.send(AudioCommand::SwitchDevices {
            input_device_name,
            output_device_name,
        })
        .map_err(|_| anyhow!("thread dedicada de áudio não está mais ativa"))?;
        Ok(())
    }

    /// Solicita parada do passthrough de áudio mantendo a thread pronta para novo `start()`.
    #[allow(dead_code)]
    pub fn stop(&self) {
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(AudioCommand::Stop);
        }
    }

    /// Dispara Audio Reset instantâneo (`Ctrl+R`) apenas na thread WASAPI sem tocar no vídeo.
    pub fn reset_audio(&self) {
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(AudioCommand::Reset);
        }
    }

    /// Define o volume em tempo real (`0.0..=1.5`) sem bloquear o callback WASAPI.
    pub fn set_volume(&self, volume: f32) {
        self.controls.set_volume(volume);
    }

    /// Retorna o volume atual (`0.0..=1.5`).
    pub fn volume(&self) -> f32 {
        self.controls.volume()
    }

    /// Define explicitamente o estado de mute sem bloquear o callback WASAPI.
    #[allow(dead_code)]
    pub fn set_muted(&self, muted: bool) {
        self.controls.set_muted(muted);
    }

    /// Alterna o estado de mute e retorna o novo valor (`true` = mutado).
    pub fn toggle_mute(&self) -> bool {
        self.controls.toggle_mute()
    }

    /// Indica se o áudio está atualmente mutado.
    pub fn is_muted(&self) -> bool {
        self.controls.is_muted()
    }

    /// Ajusta dinamicamente o buffer-alvo base (`10..=50` ms) sem reiniciar o stream.
    #[allow(dead_code)]
    pub fn set_buffer_ms(&self, ms: u32) {
        self.controls.set_buffer_ms(ms);
    }

    /// Retorna o buffer-alvo base atual (`10..=50` ms).
    #[allow(dead_code)]
    pub fn buffer_ms(&self) -> u32 {
        self.controls.buffer_ms()
    }

    /// Define o offset fino de atraso de áudio (`-20..=200` ms) sem reiniciar o stream.
    #[allow(dead_code)]
    pub fn set_delay_offset_ms(&self, offset_ms: i32) {
        self.controls.set_delay_offset_ms(offset_ms);
    }

    /// Ajusta o delay fino de áudio em passos relativos (ex.: `-10` / `+10` ms) e retorna o novo offset.
    pub fn nudge_delay_ms(&self, delta_ms: i32) -> i32 {
        self.controls.nudge_delay_ms(delta_ms)
    }

    /// Retorna o offset fino atual de atraso de áudio (`-20..=200` ms).
    pub fn delay_offset_ms(&self) -> i32 {
        self.controls.delay_offset_ms()
    }

    /// Retorna a latência-alvo efetiva (`base_buffer_ms + delay_offset_ms`, clampada em `5..=250` ms).
    pub fn effective_target_ms(&self) -> u32 {
        self.controls.effective_target_ms()
    }

    /// Retorna o estado atual do motor de áudio sem bloquear a UI em caso de erro de lock.
    pub fn status(&self) -> AudioStatus {
        match self.status.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Retorna snapshot lock-free da telemetria de buffer/underruns/overruns/resets.
    #[allow(dead_code)]
    pub fn telemetry(&self) -> AudioTelemetrySnapshot {
        self.telemetry.snapshot()
    }

    /// Ativa o tap lock-free de áudio para o Replay Buffer e retorna o consumidor `AudioReplayTap`.
    ///
    /// Funciona sem panic mesmo com o motor parado (as amostras começam a fluir assim que o stream
    /// iniciar e sobrevivem automaticamente a `AudioCommand::Reset` / `Ctrl+R`).
    #[allow(dead_code)]
    pub fn enable_replay_tap(&self) -> Option<AudioReplayTap> {
        let current_rate = self.telemetry.sample_rate.load(Ordering::Relaxed);
        Some(self.replay_tap.enable(current_rate))
    }

    /// Desativa imediatamente o tap de áudio de replay, restaurando custo zero no callback WASAPI.
    #[allow(dead_code)]
    pub fn disable_replay_tap(&self) {
        self.replay_tap.disable();
    }

    /// Encerra explicitamente os streams e realiza `join()` na thread worker. Idempotente.
    pub fn shutdown(&mut self) {
        self.replay_tap.disable();
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(AudioCommand::Shutdown);
        }
        if let Some(handle) = self.worker.take() {
            if let Err(err) = handle.join() {
                tracing::error!(?err, "Thread dedicada de áudio finalizou com erro inesperado.");
            }
        }
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct ActiveAudioSession {
    _input_stream: Stream,
    _output_stream: Stream,
}

fn set_status(status: &Arc<RwLock<AudioStatus>>, new_status: AudioStatus) {
    match status.write() {
        Ok(mut guard) => *guard = new_status,
        Err(poisoned) => *poisoned.into_inner() = new_status,
    }
}

fn audio_worker_loop(
    cmd_rx: Receiver<AudioCommand>,
    self_tx: Sender<AudioCommand>,
    status: Arc<RwLock<AudioStatus>>,
    controls: Arc<AudioLiveControls>,
    telemetry: Arc<SharedTelemetry>,
    replay_tap: Arc<SharedReplayAudioTap>,
) {
    let _com_guard = init_worker_com();

    let mut active_session: Option<ActiveAudioSession> = None;
    let mut last_config: Option<AudioPassthroughConfig> = None;
    let mut generation: u64 = 0;

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            AudioCommand::Start(config) => {
                drop(active_session.take());
                generation = generation.wrapping_add(1);
                controls.set_buffer_ms(config.clamped_buffer_ms());
                last_config = Some(config.clone());

                match open_audio_session(
                    &config,
                    generation,
                    &self_tx,
                    Arc::clone(&controls),
                    Arc::clone(&telemetry),
                    Arc::clone(&replay_tap),
                ) {
                    Ok((session, running_status)) => {
                        tracing::info!(?running_status, "Pipeline de áudio WASAPI iniciado.");
                        set_status(&status, running_status);
                        active_session = Some(session);
                    }
                    Err(err) => {
                        let msg = format!("{err:#}");
                        tracing::warn!(error = %msg, "Falha ao iniciar pipeline de áudio WASAPI.");
                        telemetry.reset_session(0, controls.effective_target_ms(), 0);
                        set_status(&status, AudioStatus::Error(msg));
                    }
                }
            }
            AudioCommand::Reset => {
                let Some(mut cfg) = last_config.clone() else {
                    tracing::debug!(
                        "Audio Reset ignorado: nenhuma configuração de áudio anterior em memória."
                    );
                    continue;
                };

                let started_at = Instant::now();
                cfg.target_buffer_ms = controls.buffer_ms();
                last_config = Some(cfg.clone());

                drop(active_session.take());
                generation = generation.wrapping_add(1);
                let total_resets = telemetry.resets.fetch_add(1, Ordering::Relaxed) + 1;

                match open_audio_session(
                    &cfg,
                    generation,
                    &self_tx,
                    Arc::clone(&controls),
                    Arc::clone(&telemetry),
                    Arc::clone(&replay_tap),
                ) {
                    Ok((session, running_status)) => {
                        let elapsed_ms = started_at.elapsed().as_secs_f64() * 1_000.0;
                        tracing::info!(
                            elapsed_ms = format_args!("{elapsed_ms:.2}"),
                            resets = total_resets,
                            ?running_status,
                            "Audio Reset WASAPI concluído."
                        );
                        set_status(&status, running_status);
                        active_session = Some(session);
                    }
                    Err(err) => {
                        let elapsed_ms = started_at.elapsed().as_secs_f64() * 1_000.0;
                        let msg = format!("{err:#}");
                        tracing::warn!(
                            elapsed_ms = format_args!("{elapsed_ms:.2}"),
                            resets = total_resets,
                            error = %msg,
                            "Audio Reset WASAPI falhou ao reabrir streams."
                        );
                        telemetry.reset_session(0, controls.effective_target_ms(), 0);
                        set_status(&status, AudioStatus::Error(msg));
                    }
                }
            }
            AudioCommand::SwitchDevices {
                input_device_name,
                output_device_name,
            } => {
                let cfg = AudioPassthroughConfig {
                    input_device_name,
                    output_device_name,
                    target_buffer_ms: controls.buffer_ms(),
                };
                drop(active_session.take());
                generation = generation.wrapping_add(1);
                last_config = Some(cfg.clone());

                match open_audio_session(
                    &cfg,
                    generation,
                    &self_tx,
                    Arc::clone(&controls),
                    Arc::clone(&telemetry),
                    Arc::clone(&replay_tap),
                ) {
                    Ok((session, running_status)) => {
                        tracing::info!(
                            ?running_status,
                            "Dispositivos de áudio WASAPI alternados."
                        );
                        set_status(&status, running_status);
                        active_session = Some(session);
                    }
                    Err(err) => {
                        let msg = format!("{err:#}");
                        tracing::warn!(error = %msg, "Falha ao alternar dispositivos WASAPI.");
                        telemetry.reset_session(0, controls.effective_target_ms(), 0);
                        set_status(&status, AudioStatus::Error(msg));
                    }
                }
            }
            AudioCommand::Stop => {
                drop(active_session.take());
                generation = generation.wrapping_add(1);
                telemetry.reset_session(0, controls.effective_target_ms(), 0);
                set_status(&status, AudioStatus::Stopped);
                tracing::info!("Pipeline de áudio WASAPI interrompido.");
            }
            AudioCommand::StreamError {
                generation: err_gen,
                message,
            } => {
                if err_gen != generation {
                    continue;
                }
                tracing::warn!(error = %message, "Erro em runtime no stream de áudio WASAPI.");
                drop(active_session.take());
                telemetry.reset_session(0, controls.effective_target_ms(), 0);
                set_status(&status, AudioStatus::Error(message));
            }
            AudioCommand::Shutdown => {
                drop(active_session.take());
                telemetry.reset_session(0, controls.effective_target_ms(), 0);
                set_status(&status, AudioStatus::Stopped);
                tracing::debug!("Thread dedicada de áudio WASAPI encerrada.");
                break;
            }
        }
    }
    drop(active_session.take());
}

#[cfg(target_os = "windows")]
struct WorkerComGuard {
    should_uninitialize: bool,
}

#[cfg(target_os = "windows")]
impl Drop for WorkerComGuard {
    fn drop(&mut self) {
        if self.should_uninitialize {
            unsafe {
                windows::Win32::System::Com::CoUninitialize();
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn init_worker_com() -> Option<WorkerComGuard> {
    use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if hr == S_OK || hr == S_FALSE {
        Some(WorkerComGuard {
            should_uninitialize: true,
        })
    } else if hr == RPC_E_CHANGED_MODE {
        Some(WorkerComGuard {
            should_uninitialize: false,
        })
    } else {
        tracing::warn!(
            hresult = format_args!("0x{:08X}", hr.0 as u32),
            "CoInitializeEx retornou aviso na thread de áudio WASAPI."
        );
        None
    }
}

#[cfg(not(target_os = "windows"))]
fn init_worker_com() -> Option<()> {
    None
}

#[cfg(target_os = "windows")]
fn select_wasapi_host() -> Host {
    match cpal::host_from_id(cpal::HostId::Wasapi) {
        Ok(host) => host,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "Host WASAPI indisponível; usando cpal::default_host()."
            );
            cpal::default_host()
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn select_wasapi_host() -> Host {
    cpal::default_host()
}

fn find_input_device(host: &Host, target_name: &str) -> Result<(Device, String)> {
    let trimmed = target_name.trim();
    if trimmed.is_empty() {
        bail!("nome do dispositivo de entrada de áudio vazio");
    }

    let devices = host
        .input_devices()
        .map_err(|err| anyhow!("falha ao listar entradas de áudio WASAPI: {err}"))?;

    let target_lower = trimmed.to_lowercase();
    let mut fallback: Option<(Device, String)> = None;

    for device in devices {
        let Ok(name) = device.name() else {
            continue;
        };
        if name == trimmed {
            return Ok((device, name));
        }
        if fallback.is_none() && name.to_lowercase() == target_lower {
            fallback = Some((device, name));
        }
    }

    fallback.ok_or_else(|| anyhow!("entrada de áudio WASAPI não encontrada: '{trimmed}'"))
}

fn find_output_device(host: &Host, target_name: Option<&str>) -> Result<(Device, String)> {
    if let Some(name) = target_name.map(str::trim).filter(|s| !s.is_empty()) {
        let devices = host
            .output_devices()
            .map_err(|err| anyhow!("falha ao listar saídas de áudio WASAPI: {err}"))?;

        let target_lower = name.to_lowercase();
        let mut fallback: Option<(Device, String)> = None;

        for device in devices {
            let Ok(dev_name) = device.name() else {
                continue;
            };
            if dev_name == name {
                return Ok((device, dev_name));
            }
            if fallback.is_none() && dev_name.to_lowercase() == target_lower {
                fallback = Some((device, dev_name));
            }
        }

        return fallback.ok_or_else(|| anyhow!("saída de áudio WASAPI não encontrada: '{name}'"));
    }

    let default_out = host
        .default_output_device()
        .ok_or_else(|| anyhow!("nenhuma saída de áudio padrão WASAPI disponível"))?;
    let name = default_out
        .name()
        .unwrap_or_else(|_| "Saída Padrão WASAPI".to_string());
    Ok((default_out, name))
}

fn sample_format_rank(fmt: SampleFormat) -> Option<u8> {
    match fmt {
        SampleFormat::F32 => Some(0),
        SampleFormat::I16 => Some(1),
        SampleFormat::U16 => Some(2),
        _ => None,
    }
}

fn pick_supported_config_for_rate<I>(ranges: I, target_rate: u32) -> Option<SupportedStreamConfig>
where
    I: Iterator<Item = SupportedStreamConfigRange>,
{
    let rate = SampleRate(target_rate);
    ranges
        .filter(|r| {
            r.min_sample_rate() <= rate
                && r.max_sample_rate() >= rate
                && sample_format_rank(r.sample_format()).is_some()
        })
        .min_by_key(|r| {
            let ch_rank = match r.channels() {
                2 => 0_u8,
                1 => 1,
                _ => 2,
            };
            let fmt_rank = sample_format_rank(r.sample_format()).unwrap_or(u8::MAX);
            (ch_rank, fmt_rank, r.channels())
        })
        .map(|r| r.with_sample_rate(rate))
}

fn negotiate_stream_configs(
    input_dev: &Device,
    output_dev: &Device,
) -> Result<(SupportedStreamConfig, SupportedStreamConfig)> {
    let default_in = input_dev
        .default_input_config()
        .map_err(|err| anyhow!("falha ao obter configuração padrão de entrada WASAPI: {err}"))?;
    let default_out = output_dev
        .default_output_config()
        .map_err(|err| anyhow!("falha ao obter configuração padrão de saída WASAPI: {err}"))?;

    let in_ranges: Vec<SupportedStreamConfigRange> = input_dev
        .supported_input_configs()
        .map(|iter| iter.collect())
        .unwrap_or_default();
    let out_ranges: Vec<SupportedStreamConfigRange> = output_dev
        .supported_output_configs()
        .map(|iter| iter.collect())
        .unwrap_or_default();

    if let (Some(in_48), Some(out_48)) = (
        pick_supported_config_for_rate(in_ranges.iter().cloned(), PREFERRED_SAMPLE_RATE),
        pick_supported_config_for_rate(out_ranges.iter().cloned(), PREFERRED_SAMPLE_RATE),
    ) {
        return Ok((in_48, out_48));
    }

    let out_default_rate = default_out.sample_rate().0;
    if sample_format_rank(default_out.sample_format()).is_some() {
        if let Some(in_matched) =
            pick_supported_config_for_rate(in_ranges.iter().cloned(), out_default_rate)
        {
            return Ok((in_matched, default_out));
        }
    }

    let in_default_rate = default_in.sample_rate().0;
    if sample_format_rank(default_in.sample_format()).is_some() {
        if let Some(out_matched) =
            pick_supported_config_for_rate(out_ranges.iter().cloned(), in_default_rate)
        {
            return Ok((default_in, out_matched));
        }
    }

    Ok((default_in, default_out))
}

fn open_audio_session(
    config: &AudioPassthroughConfig,
    generation: u64,
    cmd_tx: &Sender<AudioCommand>,
    controls: Arc<AudioLiveControls>,
    telemetry: Arc<SharedTelemetry>,
    replay_tap: Arc<SharedReplayAudioTap>,
) -> Result<(ActiveAudioSession, AudioStatus)> {
    let host = select_wasapi_host();
    let (input_dev, input_name) = find_input_device(&host, &config.input_device_name)?;
    let (output_dev, output_name) =
        find_output_device(&host, config.output_device_name.as_deref())?;

    let (negotiated_in, negotiated_out) = negotiate_stream_configs(&input_dev, &output_dev)?;
    let buffer_ms = config.clamped_buffer_ms();

    match start_streams_with_configs(
        &input_dev,
        &input_name,
        &negotiated_in,
        &output_dev,
        &output_name,
        &negotiated_out,
        buffer_ms,
        generation,
        cmd_tx,
        Arc::clone(&controls),
        Arc::clone(&telemetry),
        Arc::clone(&replay_tap),
    ) {
        Ok(res) => Ok(res),
        Err(first_err) => {
            let default_in = input_dev.default_input_config().map_err(|_| first_err)?;
            let default_out = output_dev.default_output_config().map_err(|err| {
                anyhow!("falha ao obter mix format padrão de saída WASAPI: {err}")
            })?;

            if default_in.sample_rate() == negotiated_in.sample_rate()
                && default_out.sample_rate() == negotiated_out.sample_rate()
                && default_in.sample_format() == negotiated_in.sample_format()
                && default_out.sample_format() == negotiated_out.sample_format()
                && default_in.channels() == negotiated_in.channels()
                && default_out.channels() == negotiated_out.channels()
            {
                bail!("falha ao abrir streams WASAPI para '{input_name}' -> '{output_name}'");
            }

            tracing::warn!(
                "Reabrindo streams WASAPI usando mix format padrão dos endpoints (fallback)."
            );

            start_streams_with_configs(
                &input_dev,
                &input_name,
                &default_in,
                &output_dev,
                &output_name,
                &default_out,
                buffer_ms,
                generation,
                cmd_tx,
                controls,
                telemetry,
                replay_tap,
            )
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn start_streams_with_configs(
    input_dev: &Device,
    input_name: &str,
    in_cfg: &SupportedStreamConfig,
    output_dev: &Device,
    output_name: &str,
    out_cfg: &SupportedStreamConfig,
    buffer_ms: u32,
    generation: u64,
    cmd_tx: &Sender<AudioCommand>,
    controls: Arc<AudioLiveControls>,
    telemetry: Arc<SharedTelemetry>,
    replay_tap: Arc<SharedReplayAudioTap>,
) -> Result<(ActiveAudioSession, AudioStatus)> {
    let input_rate = in_cfg.sample_rate().0;
    let output_rate = out_cfg.sample_rate().0;
    let in_channels = usize::from(in_cfg.channels());
    let out_channels = usize::from(out_cfg.channels());

    if in_channels == 0 || out_channels == 0 {
        bail!("contagem de canais inválida (in={in_channels}, out={out_channels})");
    }

    let eff_ms = controls.effective_target_ms();
    let target_frames = compute_frames_for_ms(output_rate, eff_ms);

    // Capacidade mínima de 500 ms em frames estéreo para suportar teto de delay (250 ms) sem saturação.
    let min_500ms_frames = ((u64::from(output_rate) * MIN_RING_CAPACITY_MS) / 1_000) as usize;
    let ring_capacity_frames = min_500ms_frames
        .max(target_frames.saturating_mul(2))
        .max(2048);

    telemetry.reset_session(target_frames, eff_ms, output_rate);
    replay_tap.set_sample_rate(output_rate);

    let rb = HeapRb::<f32>::new(ring_capacity_frames * STEREO_CHANNELS);
    let (prod, cons) = rb.split();

    let in_stream_cfg: StreamConfig = (*in_cfg).clone().into();
    let out_stream_cfg: StreamConfig = (*out_cfg).clone().into();

    let input_stream = build_input_stream(
        input_dev,
        &in_stream_cfg,
        in_cfg.sample_format(),
        in_channels,
        input_rate,
        output_rate,
        prod,
        Arc::clone(&telemetry),
        replay_tap,
        generation,
        cmd_tx.clone(),
    )?;

    let consumer_state = OutputConsumerState::new(
        cons,
        output_rate,
        target_frames,
        controls,
        Arc::clone(&telemetry),
    );

    let output_stream = build_output_stream(
        output_dev,
        &out_stream_cfg,
        out_cfg.sample_format(),
        out_channels,
        consumer_state,
        generation,
        cmd_tx.clone(),
    )?;

    input_stream
        .play()
        .map_err(|err| anyhow!("falha ao iniciar captura WASAPI em '{input_name}': {err}"))?;
    output_stream
        .play()
        .map_err(|err| anyhow!("falha ao iniciar reprodução WASAPI em '{output_name}': {err}"))?;

    let status = AudioStatus::Running {
        input_name: input_name.to_string(),
        output_name: output_name.to_string(),
        input_rate,
        output_rate,
        channels: out_cfg.channels(),
        buffer_ms,
    };

    Ok((
        ActiveAudioSession {
            _input_stream: input_stream,
            _output_stream: output_stream,
        },
        status,
    ))
}

#[allow(clippy::too_many_arguments)]
fn build_input_stream(
    device: &Device,
    config: &StreamConfig,
    format: SampleFormat,
    in_channels: usize,
    input_rate: u32,
    output_rate: u32,
    mut prod: HeapProd<f32>,
    telemetry: Arc<SharedTelemetry>,
    replay_tap: Arc<SharedReplayAudioTap>,
    generation: u64,
    err_tx: Sender<AudioCommand>,
) -> Result<Stream> {
    let mut resampler = LinearStereoResampler::new(input_rate, output_rate);
    let err_fn = move |err: cpal::StreamError| {
        let _ = err_tx.send(AudioCommand::StreamError {
            generation,
            message: format!("Erro na entrada de áudio WASAPI: {err}"),
        });
    };

    let stream = match format {
        SampleFormat::F32 => device.build_input_stream(
            config,
            move |data: &[f32], _| {
                let mut tap_guard = if replay_tap.is_enabled() {
                    replay_tap.producer.try_lock().ok()
                } else {
                    None
                };
                for frame in data.chunks_exact(in_channels) {
                    let stereo = map_input_frame_to_stereo(frame);
                    resampler.process_frame(stereo, |out_frame| {
                        push_stereo_frame(&mut prod, out_frame, &telemetry.overruns);
                        if let Some(tap_prod) = tap_guard.as_deref_mut().and_then(Option::as_mut) {
                            push_replay_tap_stereo_frame(
                                tap_prod,
                                out_frame,
                                &replay_tap.dropped_samples,
                            );
                        }
                    });
                }
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_input_stream(
            config,
            move |data: &[i16], _| {
                let mut tap_guard = if replay_tap.is_enabled() {
                    replay_tap.producer.try_lock().ok()
                } else {
                    None
                };
                for frame in data.chunks_exact(in_channels) {
                    let stereo = map_input_slice_to_stereo(frame, &i16_to_f32);
                    resampler.process_frame(stereo, |out_frame| {
                        push_stereo_frame(&mut prod, out_frame, &telemetry.overruns);
                        if let Some(tap_prod) = tap_guard.as_deref_mut().and_then(Option::as_mut) {
                            push_replay_tap_stereo_frame(
                                tap_prod,
                                out_frame,
                                &replay_tap.dropped_samples,
                            );
                        }
                    });
                }
            },
            err_fn,
            None,
        ),
        SampleFormat::U16 => device.build_input_stream(
            config,
            move |data: &[u16], _| {
                let mut tap_guard = if replay_tap.is_enabled() {
                    replay_tap.producer.try_lock().ok()
                } else {
                    None
                };
                for frame in data.chunks_exact(in_channels) {
                    let stereo = map_input_slice_to_stereo(frame, &u16_to_f32);
                    resampler.process_frame(stereo, |out_frame| {
                        push_stereo_frame(&mut prod, out_frame, &telemetry.overruns);
                        if let Some(tap_prod) = tap_guard.as_deref_mut().and_then(Option::as_mut) {
                            push_replay_tap_stereo_frame(
                                tap_prod,
                                out_frame,
                                &replay_tap.dropped_samples,
                            );
                        }
                    });
                }
            },
            err_fn,
            None,
        ),
        other => bail!("formato de amostra de entrada WASAPI não suportado: {other:?}"),
    };

    stream.map_err(|err| anyhow!("falha ao criar stream de entrada WASAPI: {err}"))
}

fn build_output_stream(
    device: &Device,
    config: &StreamConfig,
    format: SampleFormat,
    out_channels: usize,
    mut consumer_state: OutputConsumerState,
    generation: u64,
    err_tx: Sender<AudioCommand>,
) -> Result<Stream> {
    let err_fn = move |err: cpal::StreamError| {
        let _ = err_tx.send(AudioCommand::StreamError {
            generation,
            message: format!("Erro na saída de áudio WASAPI: {err}"),
        });
    };

    let stream = match format {
        SampleFormat::F32 => device.build_output_stream(
            config,
            move |data: &mut [f32], _| {
                consumer_state.fill_output_f32(data, out_channels);
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_output_stream(
            config,
            move |data: &mut [i16], _| {
                consumer_state.fill_output(data, out_channels, &f32_to_i16);
            },
            err_fn,
            None,
        ),
        SampleFormat::U16 => device.build_output_stream(
            config,
            move |data: &mut [u16], _| {
                consumer_state.fill_output(data, out_channels, &f32_to_u16);
            },
            err_fn,
            None,
        ),
        other => bail!("formato de amostra de saída WASAPI não suportado: {other:?}"),
    };

    stream.map_err(|err| anyhow!("falha ao criar stream de saída WASAPI: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_format_conversions_match_expected_bounds() {
        assert!((i16_to_f32(i16::MIN) - (-1.0)).abs() < 1e-6);
        assert_eq!(i16_to_f32(0), 0.0);
        assert!((i16_to_f32(i16::MAX) - 1.0).abs() < 1e-4);

        assert!((u16_to_f32(0) - (-1.0)).abs() < 1e-6);
        assert_eq!(u16_to_f32(32_768), 0.0);
        assert!((u16_to_f32(u16::MAX) - 1.0).abs() < 1e-4);

        assert_eq!(f32_to_i16(-1.0), i16::MIN);
        assert_eq!(f32_to_i16(0.0), 0);
        assert_eq!(f32_to_i16(1.0), i16::MAX);

        assert_eq!(f32_to_u16(-1.0), 0);
        assert_eq!(f32_to_u16(0.0), 32_768);
        assert_eq!(f32_to_u16(1.0), u16::MAX);
    }

    #[test]
    fn channel_mapping_handles_mono_stereo_and_multichannel() {
        assert_eq!(map_input_frame_to_stereo(&[]), [0.0, 0.0]);
        assert_eq!(map_input_frame_to_stereo(&[0.5]), [0.5, 0.5]);
        assert_eq!(map_input_frame_to_stereo(&[0.25, -0.75]), [0.25, -0.75]);
        assert_eq!(
            map_input_frame_to_stereo(&[0.1, 0.2, 0.3, 0.4, 0.5, 0.6]),
            [0.1, 0.2]
        );

        let mut mono = [0.0_f32; 1];
        write_stereo_to_output_frame([0.4, 0.8], &mut mono);
        assert!((mono[0] - 0.6).abs() < 1e-6);

        let mut stereo = [0.0_f32; 2];
        write_stereo_to_output_frame([-0.25, 0.75], &mut stereo);
        assert_eq!(stereo, [-0.25, 0.75]);

        let mut surround = [9.0_f32; 6];
        write_stereo_to_output_frame([0.3, -0.3], &mut surround);
        assert_eq!(surround, [0.3, -0.3, 0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn buffer_ms_clamping_and_target_frames_calculation() {
        assert_eq!(clamp_buffer_ms(0), 10);
        assert_eq!(clamp_buffer_ms(5), 10);
        assert_eq!(clamp_buffer_ms(10), 10);
        assert_eq!(clamp_buffer_ms(20), 20);
        assert_eq!(clamp_buffer_ms(50), 50);
        assert_eq!(clamp_buffer_ms(120), 50);

        assert_eq!(compute_target_frames(48_000, 20), 960);
        assert_eq!(compute_target_frames(48_000, 10), 480);
        assert_eq!(compute_target_frames(48_000, 50), 2_400);
        assert_eq!(compute_target_frames(44_100, 20), 882);
        assert_eq!(compute_target_frames(48_000, 1), 480);
        assert_eq!(compute_target_frames(48_000, 500), 2_400);
        assert_eq!(compute_target_frames(0, 20), 0);
    }

    #[test]
    fn gain_ramp_transitions_smoothly_for_mute_and_unmute() {
        let step = 0.25_f32;

        // Mute: 1.0 -> 0.0 gradual sem saltos abruptos até atingir 0.0 exato
        let mut g = 1.0_f32;
        let target_mute = target_gain(1.0, true);
        assert_eq!(target_mute, 0.0);

        let mut mute_steps = Vec::new();
        while g != target_mute {
            let next = ramp_gain(g, target_mute, step);
            assert!(next < g);
            assert!((g - next) <= step + 1e-6);
            g = next;
            mute_steps.push(g);
        }
        assert_eq!(mute_steps, vec![0.75, 0.5, 0.25, 0.0]);

        // Unmute: 0.0 -> 1.0 gradual até 1.0 exato
        let target_unmute = target_gain(1.0, false);
        assert_eq!(target_unmute, 1.0);
        let mut unmute_steps = Vec::new();
        while g != target_unmute {
            let next = ramp_gain(g, target_unmute, step);
            assert!(next > g);
            assert!((next - g) <= step + 1e-6);
            g = next;
            unmute_steps.push(g);
        }
        assert_eq!(unmute_steps, vec![0.25, 0.5, 0.75, 1.0]);

        // Soft-clip preserva faixa linear <= 0.9 e limita ganho > 1.0 em [-1.0, 1.0]
        assert_eq!(soft_clip(0.5), 0.5);
        assert_eq!(soft_clip(-0.9), -0.9);
        assert!(soft_clip(1.5) > 0.9 && soft_clip(1.5) <= 1.0);
        assert!(soft_clip(-2.0) < -0.9 && soft_clip(-2.0) >= -1.0);
    }

    #[test]
    fn effective_target_ms_clamps_negative_and_upper_bounds() {
        assert_eq!(effective_target_ms(20, 0), 20);
        assert_eq!(effective_target_ms(20, -10), 10);
        assert_eq!(effective_target_ms(20, -20), 5);
        assert_eq!(effective_target_ms(10, -20), 5);
        assert_eq!(effective_target_ms(20, 30), 50);
        assert_eq!(effective_target_ms(50, 200), 250);
        assert_eq!(effective_target_ms(50, 500), 250);
        assert_eq!(effective_target_ms(100, 100), 150); // base clampada em 50 -> 50 + 100 = 150
    }

    #[test]
    fn stopped_audio_engine_updates_controls_and_resets_without_panic() {
        let engine_res = AudioEngine::new();
        assert!(engine_res.is_ok(), "falha ao instanciar AudioEngine");

        if let Ok(mut engine) = engine_res {
            assert_eq!(engine.status(), AudioStatus::Stopped);
            assert!((engine.volume() - 1.0).abs() < 1e-6);
            assert!(!engine.is_muted());
            assert_eq!(engine.delay_offset_ms(), 0);
            assert_eq!(engine.effective_target_ms(), 20);

            engine.set_volume(2.5);
            assert!((engine.volume() - 1.5).abs() < 1e-6);
            engine.set_volume(-0.5);
            assert_eq!(engine.volume(), 0.0);
            engine.set_volume(0.85);
            assert!((engine.volume() - 0.85).abs() < 1e-6);

            assert!(engine.toggle_mute());
            assert!(engine.is_muted());
            assert!(!engine.toggle_mute());
            assert!(!engine.is_muted());

            assert_eq!(engine.nudge_delay_ms(10), 10);
            assert_eq!(engine.effective_target_ms(), 30);
            assert_eq!(engine.nudge_delay_ms(-50), -20);
            assert_eq!(engine.effective_target_ms(), 5);
            assert_eq!(engine.nudge_delay_ms(300), 200);
            assert_eq!(engine.effective_target_ms(), 220);

            // Reset quando parado não deve dar panic nem alterar para erro
            engine.reset_audio();
            engine.shutdown();
            assert_eq!(engine.status(), AudioStatus::Stopped);
        }
    }

    #[test]
    fn ring_buffer_prefill_drain_and_overrun_drift_control() {
        let sample_rate = 48_000_u32;
        let target_frames = compute_target_frames(sample_rate, 20); // 960 frames
        let max_buffered_frames = compute_max_buffered_frames(sample_rate, target_frames);
        let rb = HeapRb::<f32>::new(24_000 * STEREO_CHANNELS);
        let (mut prod, cons) = rb.split();
        let controls = Arc::new(AudioLiveControls::new(20));
        let telemetry = Arc::new(SharedTelemetry::default());
        telemetry.reset_session(target_frames, 20, sample_rate);

        let mut consumer = OutputConsumerState::new(
            cons,
            sample_rate,
            target_frames,
            Arc::clone(&controls),
            Arc::clone(&telemetry),
        );

        // 1. Antes de atingir target_frames (pre-fill), a saída produz silêncio sem contar underrun.
        for _ in 0..(target_frames / 2) {
            push_stereo_frame(&mut prod, [0.5, -0.5], &telemetry.overruns);
        }
        let mut out_block = vec![1.0_f32; 512 * STEREO_CHANNELS];
        consumer.fill_output_f32(&mut out_block, STEREO_CHANNELS);
        assert!(out_block.iter().all(|&s| s == 0.0));
        assert_eq!(telemetry.snapshot().underruns, 0);

        // 2. Completando target_frames, o consumidor rampa suavemente o ganho de 0.0 até 1.0 e drena.
        for _ in 0..(target_frames / 2) {
            push_stereo_frame(&mut prod, [0.5, -0.5], &telemetry.overruns);
        }
        consumer.fill_output_f32(&mut out_block, STEREO_CHANNELS);
        // Último frame do bloco (512 frames > 384 frames de rampa) já atingiu ganho pleno 1.0
        let last_l = out_block[(512 - 1) * 2];
        let last_r = out_block[(512 - 1) * 2 + 1];
        assert!((last_l - 0.5).abs() < 1e-5);
        assert!((last_r - (-0.5)).abs() < 1e-5);
        assert_eq!(telemetry.snapshot().underruns, 0);

        // 3. Simulando produtor mais rápido que consumidor (clock drift): o buffer nunca cresce sem limite.
        for _ in 0..40 {
            for _ in 0..480 {
                push_stereo_frame(&mut prod, [0.25, 0.25], &telemetry.overruns);
            }
            let mut small_out = vec![0.0_f32; 240 * STEREO_CHANNELS];
            consumer.fill_output_f32(&mut small_out, STEREO_CHANNELS);
            let snap = telemetry.snapshot();
            assert!(
                snap.buffered_frames <= max_buffered_frames,
                "buffer ultrapassou teto de drift: {} > {}",
                snap.buffered_frames,
                max_buffered_frames
            );
        }

        let snap = telemetry.snapshot();
        assert!(snap.overruns > 0, "esperado ao menos 1 evento de overrun controlado");
        assert!(snap.buffered_frames <= max_buffered_frames);
    }

    #[test]
    fn dynamic_delay_adjustment_expands_and_trims_ring_without_restart() {
        let sample_rate = 48_000_u32;
        let rb = HeapRb::<f32>::new(24_000 * STEREO_CHANNELS);
        let (mut prod, cons) = rb.split();
        let controls = Arc::new(AudioLiveControls::new(20)); // alvo inicial: 20 ms = 960 frames
        let telemetry = Arc::new(SharedTelemetry::default());
        telemetry.reset_session(960, 20, sample_rate);

        let mut consumer = OutputConsumerState::new(
            cons,
            sample_rate,
            960,
            Arc::clone(&controls),
            Arc::clone(&telemetry),
        );

        // Aumenta delay para +60 ms (alvo efetivo = 80 ms = 3840 frames) e preenche 4800 frames (~100 ms)
        controls.set_delay_offset_ms(60);
        for _ in 0..4_800 {
            push_stereo_frame(&mut prod, [0.4, -0.4], &telemetry.overruns);
        }
        let mut block = vec![0.0_f32; 256 * STEREO_CHANNELS];
        consumer.fill_output_f32(&mut block, STEREO_CHANNELS);
        assert_eq!(telemetry.snapshot().effective_target_ms, 80);
        assert_eq!(telemetry.snapshot().target_frames, 3_840);
        assert!(telemetry.snapshot().buffered_frames >= 3_840);

        // Diminui delay de volta para 0 ms (alvo efetivo = 20 ms = 960 frames):
        // consumidor deve descartar o excesso imediatamente para puxar a latência para baixo.
        controls.set_delay_offset_ms(0);
        consumer.fill_output_f32(&mut block, STEREO_CHANNELS);
        let snap = telemetry.snapshot();
        assert_eq!(snap.effective_target_ms, 20);
        assert_eq!(snap.target_frames, 960);
        assert!(
            snap.buffered_frames <= 960,
            "latência deveria ter sido puxada para <= 960 frames, obtido {}",
            snap.buffered_frames
        );
    }

    #[test]
    fn linear_resampler_converts_between_44100_and_48000() {
        let mut up = LinearStereoResampler::new(44_100, 48_000);
        let mut up_count = 0usize;
        for i in 0..44_100 {
            let v = (i as f32 / 44_100.0).sin();
            up.process_frame([v, -v], |_| up_count += 1);
        }
        assert!(
            up_count.abs_diff(48_000) <= 2,
            "esperado ~48000 frames em 44.1k->48k, obtido {up_count}"
        );

        let mut down = LinearStereoResampler::new(48_000, 44_100);
        let mut down_count = 0usize;
        for i in 0..48_000 {
            let v = (i as f32 / 48_000.0).sin();
            down.process_frame([v, -v], |_| down_count += 1);
        }
        assert!(
            down_count.abs_diff(44_100) <= 2,
            "esperado ~44100 frames em 48k->44.1k, obtido {down_count}"
        );
    }

    #[test]
    fn replay_tap_enable_disable_and_nonblocking_push_work_when_stopped() {
        let engine_res = AudioEngine::new();
        assert!(
            engine_res.is_ok(),
            "AudioEngine::new falhou: {:?}",
            engine_res.err()
        );

        if let Ok(mut engine) = engine_res {
            assert_eq!(engine.status(), AudioStatus::Stopped);

            // Habilitar e desabilitar com o motor parado não gera panic
            let tap_opt = engine.enable_replay_tap();
            assert!(tap_opt.is_some());
            if let Some(mut tap) = tap_opt {
                assert_eq!(tap.sample_rate(), PREFERRED_SAMPLE_RATE);
                assert_eq!(tap.channels(), STEREO_CHANNELS as u16);
                assert_eq!(tap.occupied_samples(), 0);
                assert_eq!(tap.dropped_samples(), 0);

                // Simula envio direto pelo produtor interno (pré-mute) e drenagem pelo consumidor
                if let Ok(mut guard) = engine.replay_tap.producer.try_lock() {
                    if let Some(prod) = guard.as_mut() {
                        push_replay_tap_stereo_frame(
                            prod,
                            [0.25, -0.5],
                            &engine.replay_tap.dropped_samples,
                        );
                    }
                }
                let mut out = [0.0_f32; 4];
                let popped = tap.pop_slice(&mut out);
                assert_eq!(popped, 2);
                assert_eq!(&out[..2], &[0.25, -0.5]);
            }

            engine.disable_replay_tap();
            assert!(!engine.replay_tap.is_enabled());
            // Chamada redundante de disable permanece segura
            engine.disable_replay_tap();

            engine.shutdown();
        }
    }
}
