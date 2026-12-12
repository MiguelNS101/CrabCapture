use crate::config::schema::AppConfig;
use anyhow::{Context, Result};
use std::fmt;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const CONFIG_FILENAME: &str = "config.json";
const APPDATA_SUBDIR: &str = "capture-viewer";
const SAVE_DEBOUNCE: Duration = Duration::from_millis(400);
const BACKGROUND_RETRY_DELAY: Duration = Duration::from_millis(1_000);
const MAX_BACKGROUND_RETRIES: u32 = 3;
const RENAME_RETRY_BACKOFF_MS: &[u64] = &[15, 30, 60, 120, 200];

/// Modo de persistência resolvido segundo o ADR-06.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigMode {
    Portable,
    AppData,
}

impl fmt::Display for ConfigMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Portable => f.write_str("Portátil"),
            Self::AppData => f.write_str("%APPDATA%"),
        }
    }
}

/// Função pura e testável de resolução do caminho do `config.json` (ADR-06).
///
/// - Se `portable_exists` for `true` e `exe_dir` estiver disponível, retorna `<exe_dir>/config.json`.
/// - Caso contrário, usa `<appdata_dir>/capture-viewer/config.json`.
/// - Se `appdata_dir` não estiver disponível, cai com segurança para `<exe_dir>/config.json` (ou `./config.json`).
pub fn resolve_config_path_with(
    exe_dir: Option<&Path>,
    appdata_dir: Option<&Path>,
    portable_exists: bool,
) -> PathBuf {
    if portable_exists {
        if let Some(dir) = exe_dir {
            return dir.join(CONFIG_FILENAME);
        }
    }

    if let Some(appdata) = appdata_dir {
        return appdata.join(APPDATA_SUBDIR).join(CONFIG_FILENAME);
    }

    if let Some(dir) = exe_dir {
        return dir.join(CONFIG_FILENAME);
    }

    PathBuf::from(CONFIG_FILENAME)
}

/// Resolve o caminho real de persistência e o modo ativo (`Portable` vs `AppData`).
pub fn resolve_config_path() -> (PathBuf, ConfigMode) {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));

    let portable_exists = exe_dir
        .as_deref()
        .is_some_and(|dir| dir.join(CONFIG_FILENAME).is_file());

    let appdata_dir = std::env::var_os("APPDATA")
        .filter(|val| !val.is_empty())
        .map(PathBuf::from);

    let path = resolve_config_path_with(exe_dir.as_deref(), appdata_dir.as_deref(), portable_exists);
    let mode = if portable_exists || appdata_dir.is_none() {
        ConfigMode::Portable
    } else {
        ConfigMode::AppData
    };

    (path, mode)
}

/// Carrega e sanitiza `AppConfig` de forma resiliente, nunca gerando panic.
///
/// - Se o arquivo não existir, retorna `AppConfig::default()`.
/// - Remove eventual UTF-8 BOM (`\u{FEFF}`) caso editado no Bloco de Notas do Windows.
/// - Se estiver corrompido ou ilegível, faz backup melhor-esforço para `config.json.bak`
///   e retorna `AppConfig::default()`.
pub fn load_config(path: &Path) -> AppConfig {
    if !path.exists() {
        tracing::info!(
            path = %path.display(),
            "Arquivo de configuração não encontrado; utilizando padrões iniciais."
        );
        return AppConfig::default();
    }

    let raw_contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "Falha ao ler arquivo de configuração; tentando backup e retornando padrões."
            );
            backup_corrupt_config(path);
            return AppConfig::default();
        }
    };

    let json_text = raw_contents.trim_start_matches('\u{FEFF}');
    match serde_json::from_str::<AppConfig>(json_text) {
        Ok(cfg) => cfg.sanitized(),
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "Arquivo de configuração inválido/corrompido; criando backup .bak e retornando padrões."
            );
            backup_corrupt_config(path);
            AppConfig::default()
        }
    }
}

/// Persiste `AppConfig` de forma atômica e resiliente no Windows:
/// 1. Grava em `config.json.tmp` com `sync_all()` e fecha o handle.
/// 2. Substitui `config.json` via `fs::rename` com retries curtos (tolerando locks transitórios
///    de Windows Defender / OneDrive / indexador).
/// 3. Se `rename` direto falhar sobre destino existente, aplica fallback seguro de troca
///    com backup ou sobrescrita direta sincronizada antes de desistir.
pub fn save_config_atomic(path: &Path, cfg: &AppConfig) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "falha ao criar diretório de configuração '{}'",
                parent.display()
            )
        })?;
    }

    let sanitized = cfg.clone().sanitized();
    let payload = serde_json::to_string_pretty(&sanitized)
        .context("falha ao serializar AppConfig para JSON")?;

    let tmp_path = temp_config_path(path);
    write_file_synced(&tmp_path, payload.as_bytes())?;

    if let Err(rename_err) = replace_file_with_retries(&tmp_path, path) {
        // Fallback final: caso o filesystem/sincronizador (ex.: pasta OneDrive/antivírus) bloqueie
        // rename entre arquivos mas permita sobrescrita direta do destino já aberto.
        tracing::warn!(
            path = %path.display(),
            error = %rename_err,
            "Rename atômico de config.json falhou após retries; tentando gravação direta de fallback."
        );
        let _ = fs::remove_file(&tmp_path);
        write_file_synced(path, payload.as_bytes()).with_context(|| {
            format!(
                "falha ao substituir '{}' (rename: {}; escrita direta também falhou)",
                path.display(),
                rename_err
            )
        })?;
    }

    Ok(())
}

fn write_file_synced(path: &Path, bytes: &[u8]) -> Result<()> {
    let write_res: Result<()> = (|| {
        let mut file = File::create(path)
            .with_context(|| format!("falha ao criar/abrir '{}'", path.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("falha ao escrever dados em '{}'", path.display()))?;
        file.sync_all()
            .with_context(|| format!("falha ao sincronizar (sync_all) '{}'", path.display()))?;
        Ok(())
    })();

    if let Err(err) = write_res {
        // Remove apenas se for um arquivo temporário (nunca apaga um config.json já existente)
        if path.extension().and_then(|e| e.to_str()) == Some("tmp") {
            let _ = fs::remove_file(path);
        }
        return Err(err);
    }

    Ok(())
}

fn replace_file_with_retries(tmp_path: &Path, target_path: &Path) -> std::io::Result<()> {
    let mut last_err = match fs::rename(tmp_path, target_path) {
        Ok(()) => return Ok(()),
        Err(err) => err,
    };

    for &delay_ms in RENAME_RETRY_BACKOFF_MS {
        thread::sleep(Duration::from_millis(delay_ms));
        match fs::rename(tmp_path, target_path) {
            Ok(()) => return Ok(()),
            Err(err) => last_err = err,
        }
    }

    // Se o arquivo destino já existe (ex.: atributo somente leitura ou FS que não suporta ReplaceIfExists),
    // tenta troca com backup temporário e rollback em caso de erro.
    if target_path.exists() {
        let swap_bak = swap_backup_path(target_path);
        let _ = fs::remove_file(&swap_bak);
        if fs::rename(target_path, &swap_bak).is_ok() {
            match fs::rename(tmp_path, target_path) {
                Ok(()) => {
                    let _ = fs::remove_file(&swap_bak);
                    return Ok(());
                }
                Err(err) => {
                    last_err = err;
                    let _ = fs::rename(&swap_bak, target_path);
                }
            }
        }
    }

    Err(last_err)
}

fn temp_config_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".tmp");
    PathBuf::from(os)
}

fn swap_backup_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".prev");
    PathBuf::from(os)
}

fn backup_config_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".bak");
    PathBuf::from(os)
}

fn backup_corrupt_config(path: &Path) {
    let bak_path = backup_config_path(path);
    if fs::rename(path, &bak_path).is_err() {
        let _ = fs::copy(path, &bak_path);
    }
}

enum SaverCommand {
    Schedule(AppConfig),
    SaveNow {
        cfg: AppConfig,
        reply: Sender<Result<()>>,
    },
    #[allow(dead_code)]
    Flush(Sender<Result<()>>),
    Shutdown,
}

/// Gravador assíncrono com debounce (~400 ms) em thread dedicada para nunca bloquear a UI thread.
///
/// Em falhas transitórias de disco/antivírus, mantém o snapshot pendente e agenda retries
/// automáticos em background, além de reportar o último erro para feedback visível na UI.
pub struct ConfigSaver {
    tx: Option<Sender<SaverCommand>>,
    worker: Option<JoinHandle<()>>,
    last_error: Arc<Mutex<Option<String>>>,
}

impl ConfigSaver {
    pub fn new(path: PathBuf) -> Result<Self> {
        let (tx, rx) = mpsc::channel::<SaverCommand>();
        let last_error = Arc::new(Mutex::new(None));
        let worker_error = Arc::clone(&last_error);

        let worker = thread::Builder::new()
            .name("config-saver".to_string())
            .spawn(move || {
                saver_worker_loop(path, rx, worker_error);
            })
            .context("falha ao iniciar thread de salvamento de configuração")?;

        Ok(Self {
            tx: Some(tx),
            worker: Some(worker),
            last_error,
        })
    }

    /// Agenda uma gravação atômica com debounce sem bloquear a UI thread.
    pub fn schedule_save(&self, cfg: AppConfig) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(SaverCommand::Schedule(cfg));
        }
    }

    /// Grava imediatamente o snapshot fornecido de forma síncrona (ideal para `on_exit`),
    /// garantindo persistência mesmo se uma gravação debounced anterior tiver falhado.
    pub fn save_now(&self, cfg: AppConfig) -> Result<()> {
        let Some(tx) = &self.tx else {
            return Err(anyhow::anyhow!("ConfigSaver já foi encerrado"));
        };
        let (ack_tx, ack_rx) = mpsc::channel::<Result<()>>();
        tx.send(SaverCommand::SaveNow { cfg, reply: ack_tx })
            .map_err(|_| anyhow::anyhow!("Thread config-saver indisponível"))?;
        ack_rx
            .recv()
            .map_err(|_| anyhow::anyhow!("Thread config-saver encerrou antes de confirmar salvamento"))?
    }

    /// Força gravação síncrona de qualquer alteração pendente na fila.
    #[allow(dead_code)]
    pub fn flush(&self) {
        let Some(tx) = &self.tx else {
            return;
        };
        let (ack_tx, ack_rx) = mpsc::channel::<Result<()>>();
        if tx.send(SaverCommand::Flush(ack_tx)).is_ok() {
            if let Ok(Err(err)) = ack_rx.recv() {
                tracing::warn!(
                    error = %format!("{err:#}"),
                    "Erro ao executar flush final de configuração."
                );
            }
        }
    }

    /// Consome eventual erro de gravação em background para exibição não-bloqueante na UI.
    pub fn take_last_error(&self) -> Option<String> {
        match self.last_error.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        }
    }

    /// Garante flush de pendências e encerra a thread background de forma idempotente.
    pub fn shutdown(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(SaverCommand::Shutdown);
        }
        if let Some(handle) = self.worker.take() {
            if let Err(err) = handle.join() {
                tracing::error!(?err, "Thread config-saver finalizou com erro inesperado.");
            }
        }
    }
}

impl Drop for ConfigSaver {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn set_last_error(slot: &Arc<Mutex<Option<String>>>, err: Option<String>) {
    match slot.lock() {
        Ok(mut guard) => *guard = err,
        Err(poisoned) => *poisoned.into_inner() = err,
    }
}

fn saver_worker_loop(
    path: PathBuf,
    rx: Receiver<SaverCommand>,
    last_error: Arc<Mutex<Option<String>>>,
) {
    let mut pending: Option<AppConfig> = None;
    let mut deadline: Option<Instant> = None;
    let mut retry_count: u32 = 0;

    loop {
        let msg = match deadline {
            None => match rx.recv() {
                Ok(cmd) => Some(cmd),
                Err(_) => break,
            },
            Some(due) => {
                let now = Instant::now();
                let timeout = due.saturating_duration_since(now);
                match rx.recv_timeout(timeout) {
                    Ok(cmd) => Some(cmd),
                    Err(RecvTimeoutError::Timeout) => {
                        if let Some(cfg) = pending.take() {
                            match save_config_atomic(&path, &cfg) {
                                Ok(()) => {
                                    retry_count = 0;
                                    deadline = None;
                                    set_last_error(&last_error, None);
                                    tracing::debug!(path = %path.display(), "config.json salvo.");
                                }
                                Err(err) => {
                                    let msg = format!("{err:#}");
                                    tracing::warn!(
                                        path = %path.display(),
                                        attempt = retry_count + 1,
                                        error = %msg,
                                        "Falha ao salvar config.json em background."
                                    );
                                    if retry_count < MAX_BACKGROUND_RETRIES {
                                        retry_count += 1;
                                        pending = Some(cfg);
                                        deadline = Some(Instant::now() + BACKGROUND_RETRY_DELAY);
                                    } else {
                                        retry_count = 0;
                                        deadline = None;
                                        set_last_error(&last_error, Some(msg));
                                    }
                                }
                            }
                        } else {
                            deadline = None;
                        }
                        None
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        };

        let Some(cmd) = msg else {
            continue;
        };

        match cmd {
            SaverCommand::Schedule(cfg) => {
                pending = Some(cfg);
                retry_count = 0;
                deadline = Some(Instant::now() + SAVE_DEBOUNCE);
            }
            SaverCommand::SaveNow { cfg, reply } => {
                pending = None;
                deadline = None;
                retry_count = 0;
                let res = save_config_atomic(&path, &cfg);
                if res.is_ok() {
                    set_last_error(&last_error, None);
                }
                let _ = reply.send(res);
            }
            SaverCommand::Flush(ack_tx) => {
                let res = if let Some(cfg) = pending.take() {
                    save_config_atomic(&path, &cfg)
                } else {
                    Ok(())
                };
                deadline = None;
                retry_count = 0;
                let _ = ack_tx.send(res);
            }
            SaverCommand::Shutdown => {
                if let Some(cfg) = pending.take() {
                    if let Err(err) = save_config_atomic(&path, &cfg) {
                        tracing::warn!(
                            path = %path.display(),
                            error = %format!("{err:#}"),
                            "Falha ao gravar config.json durante encerramento."
                        );
                    }
                }
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::device_enum::PixelFormat;
    use crate::capture::mpv_engine::{AspectRatio, ColorRange};
    use crate::config::schema::{ConsoleProfile, DeinterlaceMode, DisplayMode, ShaderPreset, ThemeMode};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_dir(label: &str) -> PathBuf {
        let id = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "capture_viewer_test_{}_{}_{}",
            std::process::id(),
            id,
            label
        ));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn resolve_config_path_prefers_portable_when_present_else_appdata() {
        let exe_dir = Path::new(r"C:\Apps\CaptureViewer");
        let appdata = Path::new(r"C:\Users\Player\AppData\Roaming");

        let portable = resolve_config_path_with(Some(exe_dir), Some(appdata), true);
        assert_eq!(portable, PathBuf::from(r"C:\Apps\CaptureViewer\config.json"));

        let appdata_path = resolve_config_path_with(Some(exe_dir), Some(appdata), false);
        assert_eq!(
            appdata_path,
            PathBuf::from(r"C:\Users\Player\AppData\Roaming\capture-viewer\config.json")
        );

        let no_appdata = resolve_config_path_with(Some(exe_dir), None, false);
        assert_eq!(no_appdata, PathBuf::from(r"C:\Apps\CaptureViewer\config.json"));
    }

    #[test]
    fn atomic_save_and_load_round_trip_leaves_no_tmp_file() {
        let dir = unique_temp_dir("roundtrip");
        let cfg_path = dir.join("nested").join("config.json");

        let mut cfg = AppConfig::default();
        cfg.video.device_id = Some("@device_pnp_test".to_string());
        cfg.video.device_friendly_name = Some("USB3.0 Capture".to_string());
        cfg.video.width = Some(1920);
        cfg.video.height = Some(1080);
        cfg.video.fps = Some(60.0);
        cfg.video.pixel_format = Some(PixelFormat::Nv12);
        cfg.video.aspect_ratio = AspectRatio::Ratio4x3;
        cfg.video.shader_preset = ShaderPreset::FsrUpscale;
        cfg.video.anti_aliasing = true;
        cfg.video.overscan_percent = 2.5;
        cfg.video.deinterlace = DeinterlaceMode::Bob;
        cfg.color.brightness = 12;
        cfg.color.contrast = -5;
        cfg.color.saturation = 18;
        cfg.color.gamma = 4;
        cfg.color.color_range = ColorRange::Full;
        cfg.audio.input_device = Some("Digital Audio Interface".to_string());
        cfg.audio.output_device = Some("Headphones".to_string());
        cfg.audio.volume = 1.25;
        cfg.audio.muted = true;
        cfg.audio.buffer_ms = 30;
        cfg.audio.delay_offset_ms = 10;
        cfg.window.theme = ThemeMode::CatppuccinMacchiato;
        cfg.window.display_mode = DisplayMode::BorderlessWindowed;
        cfg.window.last_window_size = Some([1600.0, 900.0]);
        cfg.window.always_on_top = true;
        cfg.window.prevent_sleep = false;
        cfg.window.auto_reconnect = false;
        cfg.window.show_telemetry = true;
        cfg.window.show_fps_counter = true;
        cfg.window.discord_friendly_title = false;
        cfg.window.auto_check_updates = false;
        cfg.replay.enabled = true;
        cfg.replay.duration_secs = 300;
        cfg.replay.bitrate_mbps = 20;
        cfg.replay.fps = 30;
        cfg.replay.include_audio = false;
        cfg.upsert_profile(ConsoleProfile {
            name: "Switch".to_string(),
            video: cfg.video.clone(),
            color: cfg.color,
            audio: cfg.audio.clone(),
        });
        cfg.active_profile = Some("Switch".to_string());

        let save_res = save_config_atomic(&cfg_path, &cfg);
        assert!(save_res.is_ok(), "save_config_atomic falhou: {save_res:?}");
        assert!(cfg_path.is_file());
        assert!(!temp_config_path(&cfg_path).exists());

        let loaded = load_config(&cfg_path);
        assert_eq!(loaded, cfg);

        // Sobrescrita repetida sobre config.json já existente deve persistir sem deixar .tmp/.prev
        let mut cfg2 = cfg.clone();
        cfg2.window.theme = ThemeMode::OledDark;
        cfg2.audio.volume = 0.65;
        cfg2.replay.enabled = false;
        let save_res2 = save_config_atomic(&cfg_path, &cfg2);
        assert!(save_res2.is_ok(), "2ª escrita atômica falhou: {save_res2:?}");
        assert!(!temp_config_path(&cfg_path).exists());
        assert!(!swap_backup_path(&cfg_path).exists());
        assert_eq!(load_config(&cfg_path), cfg2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_config_accepts_utf8_bom_saved_by_windows_notepad() {
        let dir = unique_temp_dir("utf8_bom");
        let cfg_path = dir.join("config.json");
        let bom_json = "\u{FEFF}{\"window\":{\"theme\":\"RetroTerminal\",\"always_on_top\":true}}";
        assert!(fs::write(&cfg_path, bom_json).is_ok());

        let loaded = load_config(&cfg_path);
        assert_eq!(loaded.window.theme, ThemeMode::RetroTerminal);
        assert!(loaded.window.always_on_top);
        assert!(!backup_config_path(&cfg_path).exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_json_recovers_to_default_and_creates_bak() {
        let dir = unique_temp_dir("corrupt");
        let cfg_path = dir.join("config.json");
        let write_res = fs::write(&cfg_path, "{ json corrompido !!!");
        assert!(write_res.is_ok());

        let loaded = load_config(&cfg_path);
        assert_eq!(loaded, AppConfig::default());
        assert!(backup_config_path(&cfg_path).is_file());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_saver_flushes_and_save_now_persists_latest_snapshot() {
        let dir = unique_temp_dir("saver");
        let cfg_path = dir.join("config.json");

        let saver_res = ConfigSaver::new(cfg_path.clone());
        assert!(saver_res.is_ok());

        if let Ok(mut saver) = saver_res {
            let mut cfg1 = AppConfig::default();
            cfg1.audio.volume = 0.75;
            cfg1.window.always_on_top = true;

            saver.schedule_save(cfg1.clone());
            saver.flush();
            assert_eq!(load_config(&cfg_path), cfg1);

            let mut cfg2 = cfg1.clone();
            cfg2.window.theme = ThemeMode::CrabLight;
            cfg2.replay.enabled = true;
            assert!(saver.save_now(cfg2.clone()).is_ok());
            saver.shutdown();

            let loaded = load_config(&cfg_path);
            assert_eq!(loaded, cfg2);
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
