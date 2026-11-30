use crate::config::schema::AppConfig;
use anyhow::{Context, Result};
use std::fmt;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const CONFIG_FILENAME: &str = "config.json";
const APPDATA_SUBDIR: &str = "capture-viewer";
const SAVE_DEBOUNCE: Duration = Duration::from_millis(400);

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

    match serde_json::from_str::<AppConfig>(&raw_contents) {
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

/// Persiste `AppConfig` de forma atômica: grava em `config.json.tmp`, faz `sync_all()`,
/// fecha o handle e substitui o destino via `std::fs::rename`.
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

    let write_res: Result<()> = (|| {
        let mut file = File::create(&tmp_path).with_context(|| {
            format!(
                "falha ao criar arquivo temporário '{}'",
                tmp_path.display()
            )
        })?;
        file.write_all(payload.as_bytes()).with_context(|| {
            format!(
                "falha ao escrever dados em '{}'",
                tmp_path.display()
            )
        })?;
        file.sync_all().with_context(|| {
            format!(
                "falha ao sincronizar (sync_all) '{}'",
                tmp_path.display()
            )
        })?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "falha ao substituir '{}' a partir de '{}'",
                path.display(),
                tmp_path.display()
            )
        });
    }

    Ok(())
}

fn temp_config_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".tmp");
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
    Flush(Sender<Result<()>>),
    Shutdown,
}

/// Gravador assíncrono com debounce (~400 ms) em thread dedicada para nunca bloquear a UI thread.
pub struct ConfigSaver {
    tx: Option<Sender<SaverCommand>>,
    worker: Option<JoinHandle<()>>,
}

impl ConfigSaver {
    pub fn new(path: PathBuf) -> Result<Self> {
        let (tx, rx) = mpsc::channel::<SaverCommand>();

        let worker = thread::Builder::new()
            .name("config-saver".to_string())
            .spawn(move || {
                saver_worker_loop(path, rx);
            })
            .context("falha ao iniciar thread de salvamento de configuração")?;

        Ok(Self {
            tx: Some(tx),
            worker: Some(worker),
        })
    }

    /// Agenda uma gravação atômica com debounce sem bloquear a UI thread.
    pub fn schedule_save(&self, cfg: AppConfig) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(SaverCommand::Schedule(cfg));
        }
    }

    /// Força gravação síncrona de qualquer alteração pendente (ideal para `on_exit`).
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

fn saver_worker_loop(path: PathBuf, rx: Receiver<SaverCommand>) {
    let mut pending: Option<AppConfig> = None;
    let mut deadline: Option<Instant> = None;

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
                            if let Err(err) = save_config_atomic(&path, &cfg) {
                                tracing::warn!(
                                    path = %path.display(),
                                    error = %format!("{err:#}"),
                                    "Falha ao salvar config.json em background."
                                );
                            } else {
                                tracing::debug!(path = %path.display(), "config.json salvo.");
                            }
                        }
                        deadline = None;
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
                deadline = Some(Instant::now() + SAVE_DEBOUNCE);
            }
            SaverCommand::Flush(ack_tx) => {
                let res = if let Some(cfg) = pending.take() {
                    save_config_atomic(&path, &cfg)
                } else {
                    Ok(())
                };
                deadline = None;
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
        cfg.color.brightness = 12;
        cfg.color.color_range = ColorRange::Full;
        cfg.audio.input_device = Some("Digital Audio Interface".to_string());
        cfg.audio.volume = 1.25;
        cfg.audio.muted = true;
        cfg.audio.buffer_ms = 30;
        cfg.audio.delay_offset_ms = 10;
        cfg.window.always_on_top = true;

        let save_res = save_config_atomic(&cfg_path, &cfg);
        assert!(save_res.is_ok(), "save_config_atomic falhou: {save_res:?}");
        assert!(cfg_path.is_file());
        assert!(!temp_config_path(&cfg_path).exists());

        let loaded = load_config(&cfg_path);
        assert_eq!(loaded, cfg);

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
    fn config_saver_flushes_pending_writes_cleanly() {
        let dir = unique_temp_dir("saver");
        let cfg_path = dir.join("config.json");

        let saver_res = ConfigSaver::new(cfg_path.clone());
        assert!(saver_res.is_ok());

        if let Ok(mut saver) = saver_res {
            let mut cfg = AppConfig::default();
            cfg.audio.volume = 0.75;
            cfg.window.always_on_top = true;

            saver.schedule_save(cfg.clone());
            saver.flush();
            saver.shutdown();

            let loaded = load_config(&cfg_path);
            assert_eq!(loaded, cfg);
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
