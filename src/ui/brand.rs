//! Identidade da marca CrabCapture e carregamento seguro (sem panic) do ícone embutido.

use eframe::egui;

/// Nome oficial da aplicação exibido na janela, cabeçalho e telas de estado.
pub const APP_NAME: &str = "CrabCapture";

/// Retorna os bytes PNG de `assets/icon.png` quando embutidos na compilação (via `build.rs`).
#[cfg(has_app_icon_png)]
pub fn app_icon_png_bytes() -> Option<&'static [u8]> {
    Some(include_bytes!("../../assets/icon.png"))
}

#[cfg(not(has_app_icon_png))]
pub fn app_icon_png_bytes() -> Option<&'static [u8]> {
    None
}

fn decode_icon_rgba() -> Option<(Vec<u8>, u32, u32)> {
    let bytes = app_icon_png_bytes()?;
    let decoded = image::load_from_memory_with_format(bytes, image::ImageFormat::Png).ok()?;
    let rgba = decoded.into_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    Some((rgba.into_raw(), width, height))
}

/// Decodifica `assets/icon.png` para `egui::IconData` (barra de tarefas e `Alt+Tab`), sem `unwrap()`.
pub fn load_window_icon() -> Option<egui::IconData> {
    let (rgba, width, height) = decode_icon_rgba()?;
    Some(egui::IconData {
        rgba,
        width,
        height,
    })
}

/// Carrega o ícone embutido como textura GPU no `egui::Context` para cabeçalho e tela de espera.
pub fn load_brand_texture(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let (rgba, width, height) = decode_icon_rgba()?;
    let image = egui::ColorImage::from_rgba_unmultiplied([width as usize, height as usize], &rgba);
    Some(ctx.load_texture(
        "crabcapture_brand_icon",
        image,
        egui::TextureOptions::LINEAR,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_icon_loads_valid_rgba_when_embedded() {
        if app_icon_png_bytes().is_some() {
            let icon = load_window_icon();
            assert!(icon.is_some(), "assets/icon.png embutido deve decodificar em RGBA válido");
            if let Some(data) = icon {
                assert!(data.width > 0 && data.height > 0);
                assert_eq!(data.rgba.len(), (data.width as usize) * (data.height as usize) * 4);
            }
        }
    }
}
