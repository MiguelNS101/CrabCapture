use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=MPV_LIB_DIR");
    println!("cargo:rerun-if-changed=vendor/mpv");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=assets/icon.png");
    println!("cargo:rustc-check-cfg=cfg(has_app_icon_png)");

    let manifest_dir = env::var("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."));

    if manifest_dir.join("assets").join("icon.png").is_file() {
        println!("cargo:rustc-cfg=has_app_icon_png");
    }

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    if target_os != "windows" {
        return;
    }

    embed_windows_icon_and_metadata(&manifest_dir);

    let mpv_dir = env::var("MPV_LIB_DIR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let candidate = manifest_dir.join("vendor").join("mpv");
            if candidate.exists() {
                Some(candidate)
            } else {
                None
            }
        });

    if let Some(dir) = mpv_dir {
        println!("cargo:rustc-link-search=native={}", dir.display());

        let import_lib = dir.join("mpv.lib");
        if !import_lib.exists() {
            println!(
                "cargo:warning=mpv.lib não encontrado em {}. Se possuir mpv.def ou libmpv-2.def, gere-o com: lib.exe /def:mpv.def /out:mpv.lib /machine:x64",
                dir.display()
            );
        }
    } else {
        println!(
            "cargo:warning=MPV_LIB_DIR não definido e ./vendor/mpv não encontrado. Defina MPV_LIB_DIR ou extraia o pacote mpv-dev-x86_64 em ./vendor/mpv com mpv.lib."
        );
    }

    if target_env == "msvc" {
        // Delay-load permite que o binário inicie (--list-devices e UI de erro recuperável)
        // mesmo se libmpv-2.dll estiver ausente no runtime (Regra de Ouro 4).
        println!("cargo:rustc-link-arg=/DELAYLOAD:libmpv-2.dll");
        println!("cargo:rustc-link-lib=delayimp");
    }
}

#[cfg(windows)]
fn embed_windows_icon_and_metadata(manifest_dir: &std::path::Path) {
    let icon_path = manifest_dir.join("assets").join("icon.ico");
    if !icon_path.is_file() {
        println!("cargo:warning=assets/icon.ico não encontrado; compilando sem ícone embutido");
        return;
    }

    let mut res = winresource::WindowsResource::new();
    res.set_icon(icon_path.to_string_lossy().as_ref());
    res.set("ProductName", "CrabCapture");
    res.set(
        "FileDescription",
        "CrabCapture — Low-Latency USB Capture Viewer",
    );
    res.set("OriginalFilename", "capture-viewer.exe");

    if let Err(err) = res.compile() {
        println!("cargo:warning=falha ao embutir assets/icon.ico via winresource: {err}");
    }
}

#[cfg(not(windows))]
fn embed_windows_icon_and_metadata(_manifest_dir: &std::path::Path) {}
