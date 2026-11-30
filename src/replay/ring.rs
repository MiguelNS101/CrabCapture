use crate::platform::runtime_bootstrap::local_capture_viewer_dir;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

/// Duração-alvo de cada segmento `.mp4` no buffer circular (5 segundos).
pub const SEGMENT_DURATION_SECS: u32 = 5;

/// Resolve o diretório de cache temporário de segmentos do Replay Buffer:
/// `%LOCALAPPDATA%\capture-viewer\replay_cache` com fallback para `<temp>\capture-viewer-replay`.
pub fn resolve_replay_cache_dir() -> PathBuf {
    if std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .is_some()
    {
        return local_capture_viewer_dir().join("replay_cache");
    }
    std::env::temp_dir().join("capture-viewer-replay")
}

/// Remove arquivos `.mp4` e `.tmp` residuais deixados no cache por encerramentos abruptos anteriores.
pub fn cleanup_stale_cache(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };

    let mut removed = 0_usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_stale_ext = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4") || ext.eq_ignore_ascii_case("tmp"));
        if is_stale_ext && fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }

    if removed > 0 {
        tracing::info!(
            dir = %dir.display(),
            removed,
            "Segmentos residuais do cache de Replay Buffer removidos."
        );
    }
}

/// Metadados de um segmento `.mp4` já finalizado em disco (`moov` gravado).
#[derive(Debug, Clone, PartialEq)]
pub struct CompletedSegment {
    pub seq_id: u64,
    pub path: PathBuf,
    pub duration_secs: f64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub has_audio: bool,
    pub audio_sample_rate: u32,
    pub audio_channels: u16,
    pub size_bytes: u64,
}

impl CompletedSegment {
    /// Verifica se dois segmentos compartilham exatamente a mesma geometria/taxa/áudio
    /// para concatenação limpa sem re-encode no stitcher (M6F3).
    pub fn is_format_compatible(&self, other: &Self) -> bool {
        self.width == other.width
            && self.height == other.height
            && self.fps == other.fps
            && self.has_audio == other.has_audio
            && (!self.has_audio
                || (self.audio_sample_rate == other.audio_sample_rate
                    && self.audio_channels == other.audio_channels))
    }
}

/// Snapshot pinado de segmentos recentes protegidos contra poda enquanto o clipe é salvo.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct SegmentSnapshot {
    pub pin_id: u64,
    pub segments: Vec<CompletedSegment>,
    pub total_duration_secs: f64,
}

/// Gerenciador de buffer circular de segmentos de 5s com poda automática e pinning seguro.
#[allow(dead_code)]
pub struct ReplayRing {
    cache_dir: PathBuf,
    target_duration_secs: u32,
    next_seq_id: u64,
    next_pin_id: u64,
    segments: VecDeque<CompletedSegment>,
    active_pins: HashMap<u64, HashSet<u64>>,
    deferred_deletions: HashMap<u64, PathBuf>,
}

#[allow(dead_code)]
impl ReplayRing {
    pub fn new(cache_dir: PathBuf, target_duration_secs: u32) -> Self {
        Self {
            cache_dir,
            target_duration_secs: target_duration_secs.max(SEGMENT_DURATION_SECS),
            next_seq_id: 1,
            next_pin_id: 1,
            segments: VecDeque::new(),
            active_pins: HashMap::new(),
            deferred_deletions: HashMap::new(),
        }
    }

    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    pub fn target_duration_secs(&self) -> u32 {
        self.target_duration_secs
    }

    pub fn set_target_duration_secs(&mut self, secs: u32) {
        self.target_duration_secs = secs.max(SEGMENT_DURATION_SECS);
    }

    /// Gera o próximo `(seq_id, seg_{seq_id:06}.mp4)` monotonicamente crescente.
    pub fn next_segment_path(&mut self) -> (u64, PathBuf) {
        let seq_id = self.next_seq_id;
        self.next_seq_id = self.next_seq_id.saturating_add(1);
        let path = self.cache_dir.join(format!("seg_{seq_id:06}.mp4"));
        (seq_id, path)
    }

    /// Registra um segmento finalizado e poda segmentos expirados (apagando do disco os não-pinados).
    ///
    /// Retorna a lista de caminhos efetivamente removidos do disco nesta chamada.
    pub fn push_completed(&mut self, seg: CompletedSegment) -> Vec<PathBuf> {
        self.segments.push_back(seg);
        self.prune_expired()
    }

    /// Quantidade mínima de segmentos mantidos para cobrir `target_duration_secs` com folga de 1 bloco.
    fn min_segments_to_keep(&self) -> usize {
        let blocks = self.target_duration_secs.div_ceil(SEGMENT_DURATION_SECS);
        (blocks as usize).saturating_add(1)
    }

    fn is_pinned(&self, seq_id: u64) -> bool {
        self.active_pins.values().any(|set| set.contains(&seq_id))
    }

    fn prune_expired(&mut self) -> Vec<PathBuf> {
        let min_keep = self.min_segments_to_keep();
        let mut deleted = Vec::new();

        while self.segments.len() > min_keep {
            let Some(oldest) = self.segments.pop_front() else {
                break;
            };
            if self.is_pinned(oldest.seq_id) {
                self.deferred_deletions.insert(oldest.seq_id, oldest.path);
            } else {
                let _ = fs::remove_file(&oldest.path);
                deleted.push(oldest.path);
            }
        }

        deleted
    }

    /// Cria um snapshot pinado dos segmentos mais recentes que cobrem até `max_duration_secs`,
    /// restringindo ao sufixo contíguo de mesma resolução/formato caso tenha havido troca no meio.
    pub fn create_snapshot(&mut self, max_duration_secs: u32) -> SegmentSnapshot {
        let target = f64::from(max_duration_secs.max(SEGMENT_DURATION_SECS));
        let mut chosen_rev: Vec<CompletedSegment> = Vec::new();
        let mut total_duration = 0.0_f64;

        if let Some(latest) = self.segments.back() {
            let anchor = latest.clone();
            for seg in self.segments.iter().rev() {
                if !seg.is_format_compatible(&anchor) {
                    break;
                }
                chosen_rev.push(seg.clone());
                total_duration += seg.duration_secs.max(0.0);
                if total_duration >= target {
                    break;
                }
            }
        }

        chosen_rev.reverse();

        let pin_id = self.next_pin_id;
        self.next_pin_id = self.next_pin_id.saturating_add(1);

        let pinned_ids: HashSet<u64> = chosen_rev.iter().map(|s| s.seq_id).collect();
        if !pinned_ids.is_empty() {
            self.active_pins.insert(pin_id, pinned_ids);
        }

        SegmentSnapshot {
            pin_id,
            segments: chosen_rev,
            total_duration_secs: total_duration,
        }
    }

    /// Libera um pin de snapshot e apaga imediatamente quaisquer arquivos expirados aguardando remoção.
    pub fn release_snapshot(&mut self, pin_id: u64) {
        let Some(released_ids) = self.active_pins.remove(&pin_id) else {
            return;
        };

        for seq_id in released_ids {
            if !self.is_pinned(seq_id) {
                if let Some(path) = self.deferred_deletions.remove(&seq_id) {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }

    /// Remove todos os segmentos da fila e apaga do disco os que não estão pinados.
    pub fn clear_all(&mut self) {
        while let Some(seg) = self.segments.pop_front() {
            if self.is_pinned(seg.seq_id) {
                self.deferred_deletions.insert(seg.seq_id, seg.path);
            } else {
                let _ = fs::remove_file(&seg.path);
            }
        }

        let unpinned_deferred: Vec<u64> = self
            .deferred_deletions
            .keys()
            .copied()
            .filter(|id| !self.is_pinned(*id))
            .collect();
        for seq_id in unpinned_deferred {
            if let Some(path) = self.deferred_deletions.remove(&seq_id) {
                let _ = fs::remove_file(&path);
            }
        }
    }

    pub fn buffered_duration_secs(&self) -> f64 {
        self.segments.iter().map(|s| s.duration_secs.max(0.0)).sum()
    }

    pub fn total_bytes(&self) -> u64 {
        self.segments
            .iter()
            .fold(0_u64, |acc, s| acc.saturating_add(s.size_bytes))
    }

    pub fn segment_count(&self) -> usize {
        self.segments.len()
    }

    pub fn has_active_pins(&self) -> bool {
        !self.active_pins.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_cache_dir(label: &str) -> PathBuf {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "capture_viewer_ring_{}_{}_{}",
            std::process::id(),
            id,
            label
        ));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        dir
    }

    fn make_dummy_segment(
        ring: &mut ReplayRing,
        width: u32,
        height: u32,
        duration_secs: f64,
    ) -> CompletedSegment {
        let (seq_id, path) = ring.next_segment_path();
        assert!(fs::write(&path, b"mp4-segment-placeholder").is_ok());
        CompletedSegment {
            seq_id,
            path,
            duration_secs,
            width,
            height,
            fps: 60,
            has_audio: true,
            audio_sample_rate: 48_000,
            audio_channels: 2,
            size_bytes: 23,
        }
    }

    #[test]
    fn prune_keeps_target_plus_one_segments_and_deletes_expired_files() {
        let dir = temp_cache_dir("prune");
        // target = 15s (5s por bloco) -> mantém ceil(15/5) + 1 = 4 segmentos (20s)
        let mut ring = ReplayRing::new(dir.clone(), 15);

        let mut paths = Vec::new();
        for _ in 0..6 {
            let seg = make_dummy_segment(&mut ring, 1920, 1080, 5.0);
            paths.push(seg.path.clone());
            ring.push_completed(seg);
        }

        assert_eq!(ring.segment_count(), 4);
        assert!((ring.buffered_duration_secs() - 20.0).abs() < 1e-6);
        assert_eq!(ring.total_bytes(), 4 * 23);

        // Os 2 mais antigos (seg 1 e 2) devem ter sido removidos do disco; segs 3..=6 preservados
        assert!(!paths[0].exists());
        assert!(!paths[1].exists());
        assert!(paths[2].is_file());
        assert!(paths[3].is_file());
        assert!(paths[4].is_file());
        assert!(paths[5].is_file());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_pinning_protects_expired_segments_until_release() {
        let dir = temp_cache_dir("pinning");
        let mut ring = ReplayRing::new(dir.clone(), 15);

        // Cria 4 segmentos (1..=4)
        let mut created = Vec::new();
        for _ in 0..4 {
            let seg = make_dummy_segment(&mut ring, 1920, 1080, 5.0);
            created.push(seg.path.clone());
            ring.push_completed(seg);
        }

        // Snapshot de 20s pina os segmentos 1..=4
        let snap = ring.create_snapshot(20);
        assert_eq!(snap.segments.len(), 4);

        // Adiciona mais 2 segmentos (5 e 6) -> segmentos 1 e 2 expiram, mas estão pinados!
        for _ in 0..2 {
            let seg = make_dummy_segment(&mut ring, 1920, 1080, 5.0);
            ring.push_completed(seg);
        }
        assert_eq!(ring.segment_count(), 4);
        assert!(
            created[0].is_file() && created[1].is_file(),
            "segmentos expirados NÃO devem ser removidos enquanto estiverem pinados"
        );

        // Ao liberar o snapshot, os arquivos expirados devem ser removidos imediatamente
        ring.release_snapshot(snap.pin_id);
        assert!(!created[0].exists());
        assert!(!created[1].exists());
        // Segmentos 3 e 4 ainda estão ativos no anel e permanecem em disco
        assert!(created[2].is_file());
        assert!(created[3].is_file());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_respects_resolution_change_and_keeps_newest_compatible_suffix() {
        let dir = temp_cache_dir("res_change");
        let mut ring = ReplayRing::new(dir.clone(), 30);

        // 2 segmentos em 720p seguidos de 2 segmentos em 1080p
        for _ in 0..2 {
            let seg = make_dummy_segment(&mut ring, 1280, 720, 5.0);
            ring.push_completed(seg);
        }
        for _ in 0..2 {
            let seg = make_dummy_segment(&mut ring, 1920, 1080, 5.0);
            ring.push_completed(seg);
        }

        // Mesmo pedindo 30s, snapshot retorna apenas o sufixo contíguo compatível (os 2 de 1080p)
        let snap = ring.create_snapshot(30);
        assert_eq!(snap.segments.len(), 2);
        assert!(snap.segments.iter().all(|s| s.width == 1920 && s.height == 1080));
        assert!((snap.total_duration_secs - 10.0).abs() < 1e-6);

        ring.release_snapshot(snap.pin_id);
        ring.clear_all();
        assert_eq!(ring.segment_count(), 0);

        let _ = fs::remove_dir_all(&dir);
    }
}
