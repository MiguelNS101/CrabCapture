use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const LIBMPV_DLL_NAME: &str = "libmpv-2.dll";
pub const LIBMPV_SHA256_ASSET_NAME: &str = "libmpv-2.dll.sha256";
const DLL_UPDATE_SENTINEL: &str = ".dll_update_needed";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const API_READ_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_READ_TIMEOUT: Duration = Duration::from_secs(120);
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(60);

/// Origem de onde a `libmpv-2.dll` foi resolvida/carregada.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibmpvOrigin {
    /// Override local ao lado do executável (`<exe_dir>\libmpv-2.dll`).
    AppDirectory,
    /// Runtime gerenciado pelo app em `%LOCALAPPDATA%\capture-viewer\runtime\libmpv-2.dll`.
    ManagedRuntime,
}

impl LibmpvOrigin {
    pub fn label(self) -> &'static str {
        match self {
            Self::AppDirectory => "Pasta do App",
            Self::ManagedRuntime => "Runtime Local",
        }
    }
}

/// Metadados mínimos de um asset publicado no GitHub Releases.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct GitHubAsset {
    pub name: String,
    pub browser_download_url: String,
    pub size: u64,
}

/// Metadados mínimos da resposta de `/repos/<owner>/<repo>/releases/latest`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct GitHubRelease {
    pub tag_name: String,
    pub html_url: String,
    pub body: Option<String>,
    pub assets: Vec<GitHubAsset>,
}

impl GitHubRelease {
    pub fn find_asset(&self, expected_name: &str) -> Option<&GitHubAsset> {
        self.assets
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(expected_name))
    }
}

/// Eventos de progresso emitidos em background pelo `RuntimeDownloader`.
#[derive(Debug, Clone)]
pub enum RuntimeDownloadEvent {
    Progress {
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
    },
    Verifying,
    Ready(PathBuf),
    Failed(String),
}

/// Retorna a pasta base gerenciada em `%LOCALAPPDATA%\capture-viewer` (com fallbacks seguros).
pub fn local_capture_viewer_dir() -> PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    {
        return local.join("capture-viewer");
    }
    if let Some(appdata) = std::env::var_os("APPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    {
        return appdata.join("capture-viewer");
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            return parent.to_path_buf();
        }
    }
    PathBuf::from(".")
}

/// Pasta gerenciada para a `libmpv-2.dll`: `%LOCALAPPDATA%\capture-viewer\runtime`.
pub fn managed_runtime_dir() -> PathBuf {
    local_capture_viewer_dir().join("runtime")
}

/// Pasta gerenciada para shaders embutidos/customizados: `%LOCALAPPDATA%\capture-viewer\shaders`.
pub fn managed_shaders_dir() -> PathBuf {
    local_capture_viewer_dir().join("shaders")
}

/// Caminho final da `libmpv-2.dll` gerenciada pelo app.
pub fn managed_dll_path() -> PathBuf {
    managed_runtime_dir().join(LIBMPV_DLL_NAME)
}

/// Caminho do arquivo sentinela que sinaliza necessidade de atualizar a `libmpv-2.dll` no próximo boot.
pub fn dll_update_sentinel_path() -> PathBuf {
    managed_runtime_dir().join(DLL_UPDATE_SENTINEL)
}

pub fn is_dll_update_needed() -> bool {
    dll_update_sentinel_path().is_file()
}

pub fn mark_dll_update_needed() -> Result<()> {
    let dir = managed_runtime_dir();
    fs::create_dir_all(&dir)
        .with_context(|| format!("falha ao criar diretório '{}'", dir.display()))?;
    fs::write(dll_update_sentinel_path(), b"1")
        .context("falha ao gravar sentinela de atualização da libmpv-2.dll")?;
    Ok(())
}

pub fn clear_dll_update_needed() {
    let sentinel = dll_update_sentinel_path();
    if sentinel.exists() {
        let _ = fs::remove_file(sentinel);
    }
}

/// Função pura e testável de resolução da `libmpv-2.dll`:
/// 1. `<exe_dir>\libmpv-2.dll` (override local / desenvolvimento)
/// 2. `<local_app_data>\capture-viewer\runtime\libmpv-2.dll` (runtime gerenciado pelo app)
pub fn resolve_libmpv_path_with(
    exe_dir: Option<&Path>,
    local_app_data: Option<&Path>,
) -> Option<(PathBuf, LibmpvOrigin)> {
    if let Some(dir) = exe_dir {
        let local_override = dir.join(LIBMPV_DLL_NAME);
        if local_override.is_file() {
            return Some((local_override, LibmpvOrigin::AppDirectory));
        }
    }

    if let Some(local_data) = local_app_data {
        let managed = local_data
            .join("capture-viewer")
            .join("runtime")
            .join(LIBMPV_DLL_NAME);
        if managed.is_file() {
            return Some((managed, LibmpvOrigin::ManagedRuntime));
        }
    }

    None
}

/// Resolve a `libmpv-2.dll` e sua origem usando o ambiente atual.
pub fn resolve_libmpv_with_origin() -> Option<(PathBuf, LibmpvOrigin)> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let local_app_data = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    resolve_libmpv_path_with(exe_dir.as_deref(), local_app_data.as_deref())
}

/// Extrai `(owner, repo)` de URLs GitHub (`https://github.com/owner/repo[.git]`) ou formato `owner/repo`.
pub fn parse_github_owner_repo(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }

    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);

    let path_part = if let Some(rest) = without_scheme
        .strip_prefix("github.com/")
        .or_else(|| without_scheme.strip_prefix("www.github.com/"))
    {
        rest
    } else if !without_scheme.contains("://") && !without_scheme.contains('.') {
        without_scheme
    } else {
        return None;
    };

    let mut segments = path_part.split('/').filter(|s| !s.is_empty());
    let owner = segments.next()?.trim();
    let repo_raw = segments.next()?.trim();
    let repo = repo_raw
        .strip_suffix(".git")
        .or_else(|| repo_raw.strip_suffix(".GIT"))
        .unwrap_or(repo_raw)
        .trim();

    if owner.is_empty() || repo.is_empty() {
        return None;
    }

    Some((owner.to_string(), repo.to_string()))
}

/// Resolve o repositório GitHub configurado (`CAPTURE_VIEWER_REPO` em compile-time ou `[package].repository`).
pub fn configured_github_repo() -> Result<(String, String)> {
    let raw = option_env!("CAPTURE_VIEWER_REPO")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(env!("CARGO_PKG_REPOSITORY"));

    let (owner, repo) = parse_github_owner_repo(raw).ok_or_else(|| {
        anyhow!(
            "Repositório GitHub inválido ('{raw}'). Configure [package].repository no Cargo.toml ou CAPTURE_VIEWER_REPO."
        )
    })?;

    if owner.eq_ignore_ascii_case("OWNER") {
        bail!(
            "Repositório GitHub ainda está com placeholder 'OWNER/{repo}'. Configure seu usuário/repositório real em Cargo.toml ou CAPTURE_VIEWER_REPO."
        );
    }

    Ok((owner, repo))
}

pub fn user_agent() -> String {
    format!("capture-viewer/{}", env!("CARGO_PKG_VERSION"))
}

pub fn build_api_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout_read(API_READ_TIMEOUT)
        .build()
}

pub fn build_download_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout_read(DOWNLOAD_READ_TIMEOUT)
        .build()
}

/// Consulta `https://api.github.com/repos/<owner>/<repo>/releases/latest`.
pub fn fetch_latest_github_release() -> Result<GitHubRelease> {
    let (owner, repo) = configured_github_repo()?;
    let url = format!("https://api.github.com/repos/{owner}/{repo}/releases/latest");
    let agent = build_api_agent();

    let response = agent
        .get(&url)
        .set("User-Agent", &user_agent())
        .set("Accept", "application/vnd.github+json")
        .call()
        .map_err(|err| anyhow!("falha ao consultar GitHub Releases ({url}): {err}"))?;

    let release: GitHubRelease = response
        .into_json()
        .context("falha ao interpretar JSON de GitHub Releases")?;

    if release.tag_name.trim().is_empty() {
        bail!("GitHub Releases retornou resposta sem tag_name válido");
    }

    Ok(release)
}

/// Interpreta arquivos `.sha256` tanto no formato `"<hash>  arquivo"` quanto `"<hash>"` puro.
pub fn parse_sha256_text(contents: &str) -> Option<String> {
    let cleaned = contents.trim_start_matches('\u{feff}').trim();
    let token = cleaned.split_whitespace().next()?;
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(token.to_ascii_lowercase())
}

/// Formata digest SHA-256 em hexadecimal minúsculo (64 caracteres).
#[cfg(test)]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    encode_lower_hex(&digest)
}

/// Calcula o SHA-256 de um arquivo em streaming (blocos de 64 KiB).
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path)
        .with_context(|| format!("falha ao abrir '{}' para leitura SHA-256", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("erro ao ler '{}' durante cálculo SHA-256", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(encode_lower_hex(&hasher.finalize()))
}

fn encode_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Baixa e interpreta um asset `.sha256` a partir de sua URL.
pub fn fetch_expected_sha256(agent: &ureq::Agent, url: &str) -> Result<String> {
    let resp = agent
        .get(url)
        .set("User-Agent", &user_agent())
        .call()
        .map_err(|err| anyhow!("falha ao baixar checksum SHA-256: {err}"))?;

    let body = resp
        .into_string()
        .context("falha ao ler conteúdo do arquivo .sha256")?;

    parse_sha256_text(&body).ok_or_else(|| anyhow!("conteúdo de arquivo .sha256 inválido"))
}

/// Verifica a assinatura PE Windows (`MZ`) nos 2 primeiros bytes do binário baixado.
pub fn has_pe_mz_header(path: &Path) -> Result<bool> {
    let mut file = File::open(path)
        .with_context(|| format!("falha ao abrir '{}' para validar header PE", path.display()))?;
    let mut magic = [0_u8; 2];
    let n = file.read(&mut magic).unwrap_or(0);
    Ok(n == 2 && magic == *b"MZ")
}

/// Faz download em streaming para `dest_tmp`, calcula SHA-256 simultaneamente e reporta progresso.
pub fn download_file_streaming_sha256<F>(
    agent: &ureq::Agent,
    url: &str,
    dest_tmp: &Path,
    expected_size_hint: Option<u64>,
    mut on_progress: F,
) -> Result<String>
where
    F: FnMut(u64, Option<u64>),
{
    if let Some(parent) = dest_tmp.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .with_context(|| format!("falha ao criar diretório '{}'", parent.display()))?;
    }

    let response = agent
        .get(url)
        .set("User-Agent", &user_agent())
        .call()
        .map_err(|err| anyhow!("falha de rede ao baixar arquivo: {err}"))?;

    let total_bytes = response
        .header("Content-Length")
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&sz| sz > 0)
        .or_else(|| expected_size_hint.filter(|&sz| sz > 0));

    let mut reader = response.into_reader();
    let mut file = File::create(dest_tmp).with_context(|| {
        format!(
            "falha ao criar arquivo temporário '{}'",
            dest_tmp.display()
        )
    })?;

    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    let mut downloaded: u64 = 0;
    let mut last_emit = Instant::now();

    on_progress(0, total_bytes);

    let copy_res: Result<()> = (|| {
        loop {
            let n = reader
                .read(&mut buf)
                .context("conexão interrompida durante download")?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n])
                .context("falha ao gravar bytes no arquivo temporário")?;
            hasher.update(&buf[..n]);
            downloaded = downloaded.saturating_add(n as u64);

            if last_emit.elapsed() >= PROGRESS_EMIT_INTERVAL {
                on_progress(downloaded, total_bytes);
                last_emit = Instant::now();
            }
        }
        file.sync_all()
            .context("falha ao sincronizar arquivo baixado em disco")?;
        Ok(())
    })();

    if let Err(err) = copy_res {
        drop(file);
        let _ = fs::remove_file(dest_tmp);
        return Err(err);
    }

    on_progress(downloaded, total_bytes);
    Ok(encode_lower_hex(&hasher.finalize()))
}

/// Gerenciador assíncrono do download inicial / atualização da `libmpv-2.dll` em thread dedicada.
pub struct RuntimeDownloader {
    rx: Receiver<RuntimeDownloadEvent>,
    _worker: Option<JoinHandle<()>>,
}

impl RuntimeDownloader {
    /// Inicia o download da `libmpv-2.dll` do GitHub Releases em thread background (Regra 2).
    pub fn start(on_event: Arc<dyn Fn() + Send + Sync>) -> Result<Self> {
        let (tx, rx) = mpsc::channel::<RuntimeDownloadEvent>();

        let worker = thread::Builder::new()
            .name("runtime-bootstrap".to_string())
            .spawn(move || {
                let notify = || {
                    on_event();
                };

                let res = download_libmpv_runtime(|ev| {
                    let _ = tx.send(ev);
                    notify();
                });

                match res {
                    Ok(path) => {
                        let _ = tx.send(RuntimeDownloadEvent::Ready(path));
                    }
                    Err(err) => {
                        let msg = format!("{err:#}");
                        tracing::warn!(error = %msg, "Falha ao baixar runtime libmpv-2.dll.");
                        let _ = tx.send(RuntimeDownloadEvent::Failed(msg));
                    }
                }
                notify();
            })
            .context("falha ao criar thread runtime-bootstrap")?;

        Ok(Self {
            rx,
            _worker: Some(worker),
        })
    }

    /// Drena eventos pendentes do download sem bloquear a UI thread.
    pub fn poll_events(&self) -> Vec<RuntimeDownloadEvent> {
        let mut events = Vec::new();
        loop {
            match self.rx.try_recv() {
                Ok(ev) => events.push(ev),
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        events
    }
}

fn download_libmpv_runtime<F>(mut emit: F) -> Result<PathBuf>
where
    F: FnMut(RuntimeDownloadEvent),
{
    let release = fetch_latest_github_release().context(
        "Não foi possível consultar o GitHub Releases. Verifique sua conexão com a internet e tente novamente",
    )?;

    let dll_asset = release.find_asset(LIBMPV_DLL_NAME).ok_or_else(|| {
        anyhow!(
            "O release '{}' não contém o asset '{LIBMPV_DLL_NAME}'.",
            release.tag_name
        )
    })?;

    let sha_asset_url = release
        .find_asset(LIBMPV_SHA256_ASSET_NAME)
        .map(|a| a.browser_download_url.clone());

    let runtime_dir = managed_runtime_dir();
    fs::create_dir_all(&runtime_dir).with_context(|| {
        format!(
            "falha ao criar diretório de runtime '{}'",
            runtime_dir.display()
        )
    })?;

    let final_path = runtime_dir.join(LIBMPV_DLL_NAME);
    let tmp_path = runtime_dir.join(format!("{LIBMPV_DLL_NAME}.tmp"));
    let _ = fs::remove_file(&tmp_path);

    let agent = build_download_agent();
    let computed_sha = download_file_streaming_sha256(
        &agent,
        &dll_asset.browser_download_url,
        &tmp_path,
        (dll_asset.size > 0).then_some(dll_asset.size),
        |downloaded_bytes, total_bytes| {
            emit(RuntimeDownloadEvent::Progress {
                downloaded_bytes,
                total_bytes,
            });
        },
    )?;

    emit(RuntimeDownloadEvent::Verifying);

    // 1. Valida assinatura PE ('MZ')
    if !has_pe_mz_header(&tmp_path)? {
        let _ = fs::remove_file(&tmp_path);
        bail!("O arquivo baixado para libmpv-2.dll não é uma DLL Windows válida (assinatura PE ausente).");
    }

    // 2. Valida SHA-256 se o release publicou `libmpv-2.dll.sha256`
    if let Some(sha_url) = sha_asset_url {
        let api_agent = build_api_agent();
        let expected_sha = match fetch_expected_sha256(&api_agent, &sha_url) {
            Ok(hash) => hash,
            Err(err) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(err.context("falha ao verificar checksum SHA-256 da libmpv-2.dll"));
            }
        };
        if computed_sha != expected_sha {
            let _ = fs::remove_file(&tmp_path);
            bail!(
                "Falha na verificação de integridade SHA-256 da libmpv-2.dll (esperado {expected_sha}, obtido {computed_sha})."
            );
        }
        tracing::info!(sha256 = %computed_sha, "Integridade SHA-256 da libmpv-2.dll verificada.");
    }

    // 3. Substituição atômica para o destino final
    if final_path.exists() {
        let _ = fs::remove_file(&final_path);
    }
    if let Err(err) = fs::rename(&tmp_path, &final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "falha ao mover '{}' para '{}'",
                tmp_path.display(),
                final_path.display()
            )
        });
    }

    clear_dll_update_needed();
    tracing::info!(
        path = %final_path.display(),
        release = %release.tag_name,
        "libmpv-2.dll instalada no runtime gerenciado."
    );
    Ok(final_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "capture_viewer_bootstrap_{}_{}_{}",
            std::process::id(),
            id,
            label
        ));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn resolve_libmpv_path_prioritizes_exe_dir_over_localappdata_runtime() {
        let root = temp_dir("dll_priority");
        let exe_dir = root.join("desktop_app");
        let local_app_data = root.join("local_appdata");
        let runtime_dir = local_app_data.join("capture-viewer").join("runtime");

        assert!(fs::create_dir_all(&exe_dir).is_ok());
        assert!(fs::create_dir_all(&runtime_dir).is_ok());

        // 1. Nenhuma DLL presente -> None
        assert_eq!(
            resolve_libmpv_path_with(Some(&exe_dir), Some(&local_app_data)),
            None
        );

        // 2. Apenas no runtime gerenciado -> ManagedRuntime
        let managed_dll = runtime_dir.join(LIBMPV_DLL_NAME);
        assert!(fs::write(&managed_dll, b"MZ-managed").is_ok());
        assert_eq!(
            resolve_libmpv_path_with(Some(&exe_dir), Some(&local_app_data)),
            Some((managed_dll.clone(), LibmpvOrigin::ManagedRuntime))
        );

        // 3. Override local ao lado do .exe tem prioridade sobre %LOCALAPPDATA%
        let local_dll = exe_dir.join(LIBMPV_DLL_NAME);
        assert!(fs::write(&local_dll, b"MZ-local").is_ok());
        assert_eq!(
            resolve_libmpv_path_with(Some(&exe_dir), Some(&local_app_data)),
            Some((local_dll, LibmpvOrigin::AppDirectory))
        );

        let _ = fs::remove_dir_all(&root);
    }
}
