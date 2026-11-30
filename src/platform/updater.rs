use crate::platform::runtime_bootstrap::{
    build_api_agent, build_download_agent, download_file_streaming_sha256, fetch_expected_sha256,
    fetch_latest_github_release, has_pe_mz_header, managed_dll_path, mark_dll_update_needed,
    sha256_file, LIBMPV_SHA256_ASSET_NAME,
};
use anyhow::{anyhow, bail, Context, Result};
use semver::Version;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;

const EXE_ASSET_NAME: &str = "capture-viewer.exe";
const EXE_SHA256_ASSET_NAME: &str = "capture-viewer.exe.sha256";

/// Informações de um novo release disponível no GitHub Releases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub notes_summary: String,
    pub exe_download_url: Option<String>,
    pub exe_sha256_url: Option<String>,
    pub dll_sha256_url: Option<String>,
    pub html_url: String,
}

/// Resultado da verificação assíncrona de atualização.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckResult {
    UpToDate,
    UpdateAvailable(ReleaseInfo),
    Failed(String),
}

/// Eventos de progresso emitidos durante download e troca do executável.
#[derive(Debug, Clone)]
pub enum UpdateApplyEvent {
    Progress {
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
    },
    Verifying,
    Applying,
    RestartRequired,
    Failed(String),
}

/// Remove silenciosamente `<exe_atual>.old` deixado por uma atualização anterior (melhor esforço).
pub fn cleanup_old_executable() {
    let Ok(current_exe) = std::env::current_exe() else {
        return;
    };
    let old_exe = append_suffix(&current_exe, ".old");
    if old_exe.exists() {
        match fs::remove_file(&old_exe) {
            Ok(()) => {
                tracing::debug!(path = %old_exe.display(), "Executável anterior (.old) removido.");
            }
            Err(err) => {
                tracing::debug!(
                    path = %old_exe.display(),
                    error = %err,
                    "Não foi possível remover .old neste boot (ignorado)."
                );
            }
        }
    }
}

/// Compara `latest_tag` (com ou sem prefixo `v`) com `current_str` usando `semver::Version`.
pub fn is_newer_version(current_str: &str, latest_tag: &str) -> Result<bool> {
    let clean_current = current_str
        .trim()
        .trim_start_matches('v')
        .trim_start_matches('V');
    let clean_latest = latest_tag
        .trim()
        .trim_start_matches('v')
        .trim_start_matches('V');

    let current = Version::parse(clean_current)
        .with_context(|| format!("versão local semver inválida: '{current_str}'"))?;
    let latest = Version::parse(clean_latest)
        .with_context(|| format!("tag semver remota inválida: '{latest_tag}'"))?;

    Ok(latest > current)
}

/// Extrai um resumo compacto das notas do release para exibição no painel lateral.
pub fn summarize_release_notes(body: Option<&str>) -> String {
    let Some(raw) = body else {
        return String::new();
    };
    let lines: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(3)
        .collect();
    let joined = lines.join("\n");
    if joined.chars().count() > 220 {
        let truncated: String = joined.chars().take(217).collect();
        format!("{truncated}...")
    } else {
        joined
    }
}

/// Verifica de forma assíncrona se há versão mais nova no GitHub Releases (Regra 2).
///
/// Quando `silent == true` (startup automático), erros de rede/offline são registrados apenas em
/// `tracing::debug!` para nunca atrapalhar o uso offline.
pub fn check_for_update_async(
    silent: bool,
    on_event: Arc<dyn Fn() + Send + Sync>,
) -> Result<Receiver<UpdateCheckResult>> {
    let (tx, rx) = mpsc::channel::<UpdateCheckResult>();

    thread::Builder::new()
        .name("update-check".to_string())
        .spawn(move || {
            let result = match check_for_update_blocking() {
                Ok(res) => res,
                Err(err) => {
                    let msg = format!("{err:#}");
                    if silent {
                        tracing::debug!(error = %msg, "Verificação silenciosa de atualização ignorada (offline ou indisponível).");
                    } else {
                        tracing::warn!(error = %msg, "Falha ao verificar atualizações no GitHub Releases.");
                    }
                    UpdateCheckResult::Failed(msg)
                }
            };
            let _ = tx.send(result);
            on_event();
        })
        .context("falha ao iniciar thread update-check")?;

    Ok(rx)
}

fn check_for_update_blocking() -> Result<UpdateCheckResult> {
    let release = fetch_latest_github_release()?;
    let current_version = env!("CARGO_PKG_VERSION");

    if !is_newer_version(current_version, &release.tag_name)? {
        return Ok(UpdateCheckResult::UpToDate);
    }

    let clean_ver = release
        .tag_name
        .trim()
        .trim_start_matches('v')
        .trim_start_matches('V')
        .to_string();

    let exe_download_url = release
        .find_asset(EXE_ASSET_NAME)
        .map(|a| a.browser_download_url.clone());
    let exe_sha256_url = release
        .find_asset(EXE_SHA256_ASSET_NAME)
        .map(|a| a.browser_download_url.clone());
    let dll_sha256_url = release
        .find_asset(LIBMPV_SHA256_ASSET_NAME)
        .map(|a| a.browser_download_url.clone());

    Ok(UpdateCheckResult::UpdateAvailable(ReleaseInfo {
        version: clean_ver,
        notes_summary: summarize_release_notes(release.body.as_deref()),
        exe_download_url,
        exe_sha256_url,
        dll_sha256_url,
        html_url: release.html_url,
    }))
}

/// Realiza a troca atômica no Windows (`current -> old`, `new -> current`) com rollback seguro
/// caso o segundo `rename` falhe.
pub fn swap_executable_files(current_exe: &Path, new_exe: &Path, old_exe: &Path) -> Result<()> {
    if old_exe.exists() {
        let _ = fs::remove_file(old_exe);
    }

    fs::rename(current_exe, old_exe).with_context(|| {
        format!(
            "falha ao renomear executável atual '{}' para '{}'",
            current_exe.display(),
            old_exe.display()
        )
    })?;

    if let Err(err) = fs::rename(new_exe, current_exe) {
        // Rollback obrigatório para nunca deixar o usuário sem executável
        if let Err(rb_err) = fs::rename(old_exe, current_exe) {
            tracing::error!(
                error = %rb_err,
                "Falha crítica no rollback do executável após erro de atualização."
            );
        }
        return Err(err).with_context(|| {
            format!(
                "falha ao promover '{}' para '{}' (rollback aplicado)",
                new_exe.display(),
                current_exe.display()
            )
        });
    }

    Ok(())
}

/// Baixa a nova versão do executável, valida PE/SHA-256, sinaliza atualização da DLL se necessário,
/// executa o swap atômico com rollback e inicia o novo processo.
pub fn apply_update_async(
    release: ReleaseInfo,
    on_event: Arc<dyn Fn() + Send + Sync>,
) -> Result<Receiver<UpdateApplyEvent>> {
    let (tx, rx) = mpsc::channel::<UpdateApplyEvent>();

    thread::Builder::new()
        .name("update-apply".to_string())
        .spawn(move || {
            let res = apply_update_blocking(&release, |ev| {
                let _ = tx.send(ev);
                on_event();
            });

            match res {
                Ok(()) => {
                    let _ = tx.send(UpdateApplyEvent::RestartRequired);
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    tracing::warn!(error = %msg, "Falha ao aplicar atualização.");
                    let _ = tx.send(UpdateApplyEvent::Failed(msg));
                }
            }
            on_event();
        })
        .context("falha ao iniciar thread update-apply")?;

    Ok(rx)
}

fn apply_update_blocking<F>(release: &ReleaseInfo, mut emit: F) -> Result<()>
where
    F: FnMut(UpdateApplyEvent),
{
    let exe_url = release.exe_download_url.as_deref().ok_or_else(|| {
        anyhow!(
            "O release v{} não possui o asset '{EXE_ASSET_NAME}' anexado.",
            release.version
        )
    })?;

    let current_exe =
        std::env::current_exe().context("não foi possível obter caminho do executável atual")?;
    let new_exe = append_suffix(&current_exe, ".new");
    let old_exe = append_suffix(&current_exe, ".old");
    let _ = fs::remove_file(&new_exe);

    let dl_agent = build_download_agent();
    let computed_sha = download_file_streaming_sha256(
        &dl_agent,
        exe_url,
        &new_exe,
        None,
        |downloaded_bytes, total_bytes| {
            emit(UpdateApplyEvent::Progress {
                downloaded_bytes,
                total_bytes,
            });
        },
    )?;

    emit(UpdateApplyEvent::Verifying);

    // 1. Valida assinatura PE ('MZ')
    if !has_pe_mz_header(&new_exe)? {
        let _ = fs::remove_file(&new_exe);
        bail!("O executável baixado não possui assinatura PE válida (header MZ ausente).");
    }

    // 2. Valida SHA-256 do executável (se publicado no release)
    let api_agent = build_api_agent();
    if let Some(sha_url) = release.exe_sha256_url.as_deref() {
        let expected_sha = match fetch_expected_sha256(&api_agent, sha_url) {
            Ok(h) => h,
            Err(err) => {
                let _ = fs::remove_file(&new_exe);
                return Err(err.context("falha ao baixar SHA-256 do executável"));
            }
        };
        if computed_sha != expected_sha {
            let _ = fs::remove_file(&new_exe);
            bail!(
                "Falha na verificação SHA-256 do executável (esperado {expected_sha}, obtido {computed_sha})."
            );
        }
        tracing::info!(sha256 = %computed_sha, "SHA-256 do novo executável verificado.");
    }

    // 3. Se o release inclui novo hash de `libmpv-2.dll`, compara com a DLL gerenciada local
    //    e marca sentinela para rebaixar a DLL automaticamente ao reabrir o app.
    if let Some(dll_sha_url) = release.dll_sha256_url.as_deref() {
        let managed_dll = managed_dll_path();
        if managed_dll.is_file() {
            if let (Ok(remote_dll_sha), Ok(local_dll_sha)) = (
                fetch_expected_sha256(&api_agent, dll_sha_url),
                sha256_file(&managed_dll),
            ) {
                if remote_dll_sha != local_dll_sha {
                    tracing::info!(
                        "Hash da libmpv-2.dll mudou no novo release; agendando atualização do runtime no próximo boot."
                    );
                    if let Err(err) = mark_dll_update_needed() {
                        tracing::warn!(error = %format!("{err:#}"), "Falha ao gravar sentinela de atualização da DLL.");
                    }
                }
            }
        }
    }

    emit(UpdateApplyEvent::Applying);

    // 4. Troca atômica com rollback automático em caso de erro
    swap_executable_files(&current_exe, &new_exe, &old_exe)?;

    // 5. Inicia a nova versão do aplicativo
    if let Err(err) = Command::new(&current_exe).spawn() {
        tracing::error!(
            error = %err,
            path = %current_exe.display(),
            "Nova versão aplicada em disco, mas falhou ao iniciar automaticamente."
        );
        return Err(anyhow!(
            "Atualização aplicada, mas não foi possível reabrir automaticamente: {err}"
        ));
    }

    tracing::info!(
        version = %release.version,
        "Nova versão iniciada; solicitando encerramento limpo da instância atual."
    );
    Ok(())
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::runtime_bootstrap::{
        parse_github_owner_repo, parse_sha256_text, sha256_hex,
    };
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "capture_viewer_updater_{}_{}_{}",
            std::process::id(),
            id,
            label
        ));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn parse_github_owner_repo_supports_urls_and_shorthand() {
        assert_eq!(
            parse_github_owner_repo("https://github.com/user/repo"),
            Some(("user".to_string(), "repo".to_string()))
        );
        assert_eq!(
            parse_github_owner_repo("https://github.com/user/repo.git"),
            Some(("user".to_string(), "repo".to_string()))
        );
        assert_eq!(
            parse_github_owner_repo("https://github.com/user/repo/"),
            Some(("user".to_string(), "repo".to_string()))
        );
        assert_eq!(
            parse_github_owner_repo("user/repo"),
            Some(("user".to_string(), "repo".to_string()))
        );
        assert_eq!(parse_github_owner_repo("invalid"), None);
        assert_eq!(parse_github_owner_repo(""), None);
    }

    #[test]
    fn semver_comparison_handles_v_prefix_and_prereleases() {
        assert_eq!(is_newer_version("0.1.0", "v0.2.0").ok(), Some(true));
        assert_eq!(is_newer_version("0.1.0", "0.1.0").ok(), Some(false));
        assert_eq!(is_newer_version("0.1.0", "v0.1.0").ok(), Some(false));
        assert_eq!(
            is_newer_version("0.1.0", "v0.1.0-beta.1").ok(),
            Some(false)
        );
        assert_eq!(
            is_newer_version("0.1.0-beta.1", "v0.1.0").ok(),
            Some(true)
        );
    }

    #[test]
    fn sha256_parser_and_digest_verification_work_for_gnu_and_raw_formats() {
        let payload = b"capture-viewer-integrity-check";
        let expected = sha256_hex(payload);
        assert_eq!(expected.len(), 64);

        // Formato GNU sha256sum ("<hash>  filename")
        let gnu_line = format!("{}  capture-viewer.exe\n", expected.to_uppercase());
        assert_eq!(parse_sha256_text(&gnu_line), Some(expected.clone()));

        // Formato puro ("<hash>") com BOM/espaços
        let raw_line = format!("\u{feff}  {expected}  \r\n");
        assert_eq!(parse_sha256_text(&raw_line), Some(expected.clone()));

        // Inválidos rejeitados
        assert_eq!(parse_sha256_text("not-a-hash"), None);
        assert_eq!(parse_sha256_text(""), None);

        // Validação de arquivo em disco com sha256_file
        let dir = temp_dir("sha256");
        let file_path = dir.join("sample.bin");
        assert!(fs::write(&file_path, payload).is_ok());
        assert_eq!(sha256_file(&file_path).ok(), Some(expected));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn swap_executable_files_swaps_atomically_and_rolls_back_on_error() {
        let dir = temp_dir("swap");
        let current = dir.join("capture-viewer.exe");
        let new_bin = dir.join("capture-viewer.exe.new");
        let old_bin = dir.join("capture-viewer.exe.old");

        // 1. Caminho feliz: current -> old, new -> current
        assert!(fs::write(&current, b"MZ-v1").is_ok());
        assert!(fs::write(&new_bin, b"MZ-v2").is_ok());

        let swap_res = swap_executable_files(&current, &new_bin, &old_bin);
        assert!(swap_res.is_ok(), "swap falhou: {swap_res:?}");
        assert_eq!(fs::read(&current).ok().as_deref(), Some(b"MZ-v2".as_slice()));
        assert_eq!(fs::read(&old_bin).ok().as_deref(), Some(b"MZ-v1".as_slice()));
        assert!(!new_bin.exists());

        // 2. Caminho de erro (new_bin ausente): deve fazer rollback preservando `current` intacto
        let missing_new = dir.join("inexistente.new");
        let err_res = swap_executable_files(&current, &missing_new, &old_bin);
        assert!(err_res.is_err());
        assert_eq!(
            fs::read(&current).ok().as_deref(),
            Some(b"MZ-v2".as_slice()),
            "rollback deve restaurar o executável original"
        );
        assert!(!old_bin.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
