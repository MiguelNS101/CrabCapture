use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt;

/// Formatos de pixel suportados pela descoberta de capacidades DirectShow.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PixelFormat {
    Nv12,
    Yuy2,
    Mjpeg,
    Rgb24,
    Rgb32,
    I420,
    Other(String),
}

impl PixelFormat {
    /// Retorna a prioridade de seleção automática (menor valor = maior prioridade).
    ///
    /// Segue o ADR-05: `NV12 > YUY2 > MJPEG > outros`.
    pub fn priority(&self) -> u8 {
        match self {
            Self::Nv12 => 0,
            Self::Yuy2 => 1,
            Self::Mjpeg => 2,
            Self::I420 => 3,
            Self::Rgb24 => 4,
            Self::Rgb32 => 5,
            Self::Other(_) => 6,
        }
    }

    /// Retorna o par `(chave, valor)` esperado pelo demuxer `dshow` do FFmpeg/libmpv.
    ///
    /// Observação: no demuxer `dshow` do FFmpeg, o formato DirectShow `YUY2`
    /// corresponde ao pixel format interno `yuyv422`, e `MJPEG` deve ser passado
    /// via `vcodec=mjpeg`.
    pub fn dshow_ffmpeg_arg(&self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Nv12 => Some(("pixel_format", "nv12")),
            Self::Yuy2 => Some(("pixel_format", "yuyv422")),
            Self::Mjpeg => Some(("vcodec", "mjpeg")),
            Self::I420 => Some(("pixel_format", "yuv420p")),
            Self::Rgb24 => Some(("pixel_format", "bgr24")),
            Self::Rgb32 => Some(("pixel_format", "bgr0")),
            Self::Other(_) => None,
        }
    }
}

impl fmt::Display for PixelFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Nv12 => f.write_str("NV12"),
            Self::Yuy2 => f.write_str("YUY2"),
            Self::Mjpeg => f.write_str("MJPEG"),
            Self::Rgb24 => f.write_str("RGB24"),
            Self::Rgb32 => f.write_str("RGB32"),
            Self::I420 => f.write_str("I420"),
            Self::Other(name) => f.write_str(name),
        }
    }
}

/// Combinação de resolução, taxa de quadros e formato de pixel suportada por um dispositivo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VideoCapability {
    pub width: u32,
    pub height: u32,
    pub min_fps: f32,
    pub max_fps: f32,
    pub default_fps: f32,
    pub pixel_format: PixelFormat,
}

impl VideoCapability {
    /// Área total em pixels (`width * height`).
    pub fn area(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

/// Metadados e capacidades reais de um dispositivo de captura DirectShow.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VideoDeviceInfo {
    pub friendly_name: String,
    pub device_path: Option<String>,
    pub dshow_alt_name: Option<String>,
    pub capabilities: Vec<VideoCapability>,
}

impl VideoDeviceInfo {
    /// Escolhe a melhor capacidade recomendada para captura de baixa latência.
    ///
    /// Prioriza 1080p60 (`1920x1080` com `max_fps >= 59.0`) com a ordem
    /// `NV12 > YUY2 > MJPEG` (caindo automaticamente para `MJPEG` em placas USB 2.0
    /// quando necessário para atingir 1080p60). Caso o hardware não ofereça 1080p60,
    /// seleciona a maior resolução/FPS disponível respeitando a prioridade de formato.
    pub fn recommended_capability(&self) -> Option<&VideoCapability> {
        let best_1080p60 = self
            .capabilities
            .iter()
            .filter(|cap| cap.width == 1920 && cap.height == 1080 && cap.max_fps >= 59.0)
            .min_by(|a, b| {
                a.pixel_format
                    .priority()
                    .cmp(&b.pixel_format.priority())
                    .then_with(|| fps_bucket(b.max_fps).cmp(&fps_bucket(a.max_fps)))
                    .then_with(|| b.max_fps.total_cmp(&a.max_fps))
                    .then_with(|| b.default_fps.total_cmp(&a.default_fps))
            });

        if best_1080p60.is_some() {
            return best_1080p60;
        }

        self.capabilities.iter().min_by(|a, b| {
            b.area()
                .cmp(&a.area())
                .then_with(|| fps_bucket(b.max_fps).cmp(&fps_bucket(a.max_fps)))
                .then_with(|| a.pixel_format.priority().cmp(&b.pixel_format.priority()))
                .then_with(|| b.max_fps.total_cmp(&a.max_fps))
                .then_with(|| b.default_fps.total_cmp(&a.default_fps))
        })
    }
}

/// Converte um intervalo de quadro DirectShow (unidades de 100 ns) em FPS.
///
/// Retorna `0.0` para intervalos inválidos (`<= 0`), evitando divisão por zero.
pub fn interval_100ns_to_fps(interval_100ns: i64) -> f32 {
    if interval_100ns <= 0 {
        return 0.0;
    }
    (10_000_000.0_f64 / (interval_100ns as f64)) as f32
}

/// Normaliza o display name de um `IMoniker` para o nome alternativo aceito pelo demuxer `dshow`
/// do FFmpeg/libmpv (ex.: `@device:pnp:\\?\usb#...` -> `@device_pnp_\\?\usb#...`).
pub fn normalize_dshow_alt_name(display_name: &str) -> Option<String> {
    let trimmed = display_name.trim();
    if trimmed.is_empty() {
        return None;
    }

    // O demuxer dshow do FFmpeg usa ':' como separador entre vídeo e áudio;
    // por isso substitui ':' por '_' no moniker (ex.: "@device:pnp:" -> "@device_pnp_").
    Some(trimmed.replace(':', "_"))
}

fn fps_bucket(fps: f32) -> u32 {
    if !fps.is_finite() || fps <= 0.0 {
        0
    } else {
        fps.round() as u32
    }
}

fn fps_centi(fps: f32) -> u32 {
    if !fps.is_finite() || fps <= 0.0 {
        0
    } else {
        (fps * 100.0).round() as u32
    }
}

fn dedup_and_sort_capabilities(capabilities: &mut Vec<VideoCapability>) {
    let mut seen = HashSet::new();
    capabilities.retain(|cap| {
        seen.insert((
            cap.width,
            cap.height,
            cap.pixel_format.clone(),
            fps_centi(cap.min_fps),
            fps_centi(cap.max_fps),
            fps_centi(cap.default_fps),
        ))
    });

    capabilities.sort_by(|a, b| {
        b.area()
            .cmp(&a.area())
            .then_with(|| b.max_fps.total_cmp(&a.max_fps))
            .then_with(|| a.pixel_format.priority().cmp(&b.pixel_format.priority()))
            .then_with(|| b.width.cmp(&a.width))
            .then_with(|| b.default_fps.total_cmp(&a.default_fps))
            .then_with(|| b.min_fps.total_cmp(&a.min_fps))
    });
}

fn resolve_fps_bounds(
    min_frame_interval: i64,
    max_frame_interval: i64,
    avg_time_per_frame: i64,
) -> (f32, f32, f32) {
    let mut default_fps = interval_100ns_to_fps(avg_time_per_frame);
    let fps_a = interval_100ns_to_fps(min_frame_interval);
    let fps_b = interval_100ns_to_fps(max_frame_interval);

    let (mut min_fps, mut max_fps) = match (fps_a > 0.0, fps_b > 0.0) {
        (true, true) => (fps_a.min(fps_b), fps_a.max(fps_b)),
        (true, false) => (fps_a, fps_a),
        (false, true) => (fps_b, fps_b),
        (false, false) => (default_fps, default_fps),
    };

    if default_fps <= 0.0 {
        default_fps = max_fps;
    } else {
        if min_fps <= 0.0 {
            min_fps = default_fps;
        } else {
            min_fps = min_fps.min(default_fps);
        }
        max_fps = max_fps.max(default_fps);
    }

    (min_fps, max_fps, default_fps)
}

/// Localiza capacidades previamente descobertas para uma placa atualmente em streaming,
/// permitindo pular `moniker.BindToObject` / `IAMStreamConfig` durante rescans em background.
fn find_cached_video_capabilities<'a>(
    cached_active: &'a [VideoDeviceInfo],
    dshow_alt_name: Option<&str>,
    device_path: Option<&str>,
    friendly_name: &str,
) -> Option<&'a [VideoCapability]> {
    if cached_active.is_empty() {
        return None;
    }

    if let Some(alt) = dshow_alt_name.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(dev) = cached_active.iter().find(|dev| {
            !dev.capabilities.is_empty()
                && dev
                    .dshow_alt_name
                    .as_deref()
                    .is_some_and(|cached_alt| cached_alt.eq_ignore_ascii_case(alt))
        }) {
            return Some(dev.capabilities.as_slice());
        }
    }

    if let Some(path) = device_path.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(dev) = cached_active.iter().find(|dev| {
            !dev.capabilities.is_empty()
                && dev
                    .device_path
                    .as_deref()
                    .is_some_and(|cached_path| cached_path.eq_ignore_ascii_case(path))
        }) {
            return Some(dev.capabilities.as_slice());
        }
    }

    let friendly_trimmed = friendly_name.trim();
    if !friendly_trimmed.is_empty() {
        if let Some(dev) = cached_active.iter().find(|dev| {
            !dev.capabilities.is_empty()
                && (dev.friendly_name == friendly_trimmed
                    || dev.friendly_name.eq_ignore_ascii_case(friendly_trimmed))
        }) {
            return Some(dev.capabilities.as_slice());
        }
    }

    None
}

/// Enumera todos os dispositivos de entrada de vídeo DirectShow e suas capacidades suportadas.
pub fn enumerate_video_devices() -> Result<Vec<VideoDeviceInfo>> {
    enumerate_video_devices_preserving(&[])
}

/// Enumera dispositivos de entrada de vídeo DirectShow preservando capacidades em cache para
/// dispositivos que já estão em streaming ativo (evitando `BindToObject` / `IAMStreamConfig`
/// sobre a placa ao vivo, o que pode causar glitches UVC ou piscadas no HDMI passthrough).
#[cfg(target_os = "windows")]
pub fn enumerate_video_devices_preserving(
    cached_active: &[VideoDeviceInfo],
) -> Result<Vec<VideoDeviceInfo>> {
    win_impl::enumerate_video_devices_win32(cached_active)
}

/// Stub para plataformas não-Windows.
#[cfg(not(target_os = "windows"))]
pub fn enumerate_video_devices_preserving(
    _cached_active: &[VideoDeviceInfo],
) -> Result<Vec<VideoDeviceInfo>> {
    Ok(Vec::new())
}

#[cfg(target_os = "windows")]
mod win_impl {
    use super::{
        dedup_and_sort_capabilities, find_cached_video_capabilities, normalize_dshow_alt_name,
        resolve_fps_bounds, PixelFormat, VideoCapability, VideoDeviceInfo,
    };
    use anyhow::{Context, Result};
    use std::ffi::c_void;
    use std::mem::{size_of, ManuallyDrop};
    use std::ptr;
    use windows::core::{w, BSTR, GUID, Interface, PCWSTR, PWSTR, VARIANT};
    use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
    use windows::Win32::Media::DirectShow::{
        IAMStreamConfig, IBaseFilter, ICreateDevEnum, PINDIR_OUTPUT, VIDEO_STREAM_CONFIG_CAPS,
    };
    use windows::Win32::Media::MediaFoundation::{
        AM_MEDIA_TYPE, FORMAT_VideoInfo, FORMAT_VideoInfo2, MEDIASUBTYPE_IYUV, MEDIASUBTYPE_MJPG,
        MEDIASUBTYPE_NV12, MEDIASUBTYPE_RGB24, MEDIASUBTYPE_RGB32, MEDIASUBTYPE_YUY2,
        MEDIATYPE_Video, VIDEOINFOHEADER, VIDEOINFOHEADER2,
    };
    use windows::Win32::System::Com::StructuredStorage::IPropertyBag;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CreateBindCtx,
        IEnumMoniker, IMoniker, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    };

    /// `CLSID_SystemDeviceEnum` (`{62BE5D10-60EB-11D0-BD3B-00A0C911CE86}`) de `uuids.h`.
    const CLSID_SYSTEM_DEVICE_ENUM: GUID =
        GUID::from_u128(0x62be5d10_60eb_11d0_bd3b_00a0c911ce86);

    /// `CLSID_VideoInputDeviceCategory` (`{860BB310-5D01-11D0-BD3B-00A0C911CE86}`) de `uuids.h`.
    const CLSID_VIDEO_INPUT_DEVICE_CATEGORY: GUID =
        GUID::from_u128(0x860bb310_5d01_11d0_bd3b_00a0c911ce86);

    /// GUID FourCC padrão para I420 (`'I','4','2','0'` = `0x30323449`).
    const MEDIASUBTYPE_I420: GUID = GUID::from_u128(0x30323449_0000_0010_8000_00aa00389b71);

    /// Guard RAII para inicialização segura do COM na thread atual.
    struct ComGuard {
        should_uninitialize: bool,
    }

    impl ComGuard {
        fn init_multithreaded() -> Result<Self> {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if hr == S_OK || hr == S_FALSE {
                Ok(Self {
                    should_uninitialize: true,
                })
            } else if hr == RPC_E_CHANGED_MODE {
                tracing::debug!(
                    "COM já inicializado nesta thread com outro modo de apartment; prosseguindo sem chamar CoUninitialize."
                );
                Ok(Self {
                    should_uninitialize: false,
                })
            } else {
                hr.ok()
                    .context("falha ao inicializar COM via CoInitializeEx")?;
                Ok(Self {
                    should_uninitialize: true,
                })
            }
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.should_uninitialize {
                unsafe { CoUninitialize() };
            }
        }
    }

    /// Wrapper RAII que libera corretamente um `AM_MEDIA_TYPE` alocado pelo DirectShow.
    struct OwnedMediaType(*mut AM_MEDIA_TYPE);

    impl OwnedMediaType {
        fn as_ref(&self) -> Option<&AM_MEDIA_TYPE> {
            if self.0.is_null() {
                None
            } else {
                Some(unsafe { &*self.0 })
            }
        }
    }

    impl Drop for OwnedMediaType {
        fn drop(&mut self) {
            if self.0.is_null() {
                return;
            }
            unsafe {
                let mt = &mut *self.0;
                if mt.cbFormat != 0 && !mt.pbFormat.is_null() {
                    CoTaskMemFree(Some(mt.pbFormat as *const c_void));
                    mt.cbFormat = 0;
                    mt.pbFormat = ptr::null_mut();
                }
                ManuallyDrop::drop(&mut mt.pUnk);
                CoTaskMemFree(Some(self.0 as *const c_void));
            }
            self.0 = ptr::null_mut();
        }
    }

    /// Wrapper RAII para liberar strings `PWSTR` alocadas via `CoTaskMemAlloc`.
    struct OwnedCoTaskPwstr(PWSTR);

    impl OwnedCoTaskPwstr {
        fn to_string_lossy(&self) -> Option<String> {
            if self.0.is_null() {
                return None;
            }
            unsafe { self.0.to_string().ok() }
        }
    }

    impl Drop for OwnedCoTaskPwstr {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CoTaskMemFree(Some(self.0 .0 as *const c_void));
                }
                self.0 = PWSTR::null();
            }
        }
    }

    pub fn enumerate_video_devices_win32(
        cached_active: &[VideoDeviceInfo],
    ) -> Result<Vec<VideoDeviceInfo>> {
        let _com = ComGuard::init_multithreaded()?;

        let dev_enum: ICreateDevEnum =
            unsafe { CoCreateInstance(&CLSID_SYSTEM_DEVICE_ENUM, None, CLSCTX_INPROC_SERVER) }
                .context("falha ao instanciar CLSID_SystemDeviceEnum")?;

        let mut enum_moniker: Option<IEnumMoniker> = None;
        let create_res = unsafe {
            dev_enum.CreateClassEnumerator(&CLSID_VIDEO_INPUT_DEVICE_CATEGORY, &mut enum_moniker, 0)
        };

        if let Err(err) = create_res {
            if err.code() == S_FALSE {
                return Ok(Vec::new());
            }
            return Err(err)
                .context("falha ao criar enumerador DirectShow de dispositivos de vídeo");
        }

        let Some(enum_moniker) = enum_moniker else {
            return Ok(Vec::new());
        };

        let mut devices = Vec::new();
        let mut device_index: usize = 0;

        loop {
            let mut monikers: [Option<IMoniker>; 1] = [None];
            let mut fetched: u32 = 0;
            let next_hr = unsafe { enum_moniker.Next(&mut monikers, Some(&mut fetched)) };
            if next_hr != S_OK || fetched == 0 {
                break;
            }

            let Some(moniker) = monikers[0].take() else {
                break;
            };

            device_index += 1;
            match inspect_moniker(&moniker, device_index, cached_active) {
                Ok(device) => devices.push(device),
                Err(err) => {
                    tracing::warn!(
                        device_index,
                        error = %format!("{err:#}"),
                        "Falha ao consultar dispositivo DirectShow; continuando enumeração."
                    );
                }
            }
        }

        Ok(devices)
    }

    fn inspect_moniker(
        moniker: &IMoniker,
        device_index: usize,
        cached_active: &[VideoDeviceInfo],
    ) -> Result<VideoDeviceInfo> {
        let prop_bag: IPropertyBag = unsafe { moniker.BindToStorage(None, None) }
            .context("falha ao abrir IPropertyBag do dispositivo")?;

        let friendly_name = read_property_string(&prop_bag, w!("FriendlyName"))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("Dispositivo de Vídeo #{device_index}"));

        let device_path =
            read_property_string(&prop_bag, w!("DevicePath")).filter(|s| !s.trim().is_empty());

        let dshow_alt_name = read_moniker_display_name(moniker)
            .and_then(|display_name| normalize_dshow_alt_name(&display_name));

        let capabilities = if let Some(cached_caps) = find_cached_video_capabilities(
            cached_active,
            dshow_alt_name.as_deref(),
            device_path.as_deref(),
            &friendly_name,
        ) {
            tracing::debug!(
                device = %friendly_name,
                cached_modes = cached_caps.len(),
                "Pulando BindToObject/IAMStreamConfig em placa de vídeo ativa; reutilizando capacidades em cache."
            );
            cached_caps.to_vec()
        } else {
            match query_device_capabilities(moniker, &friendly_name) {
                Ok(caps) => caps,
                Err(err) => {
                    tracing::warn!(
                        device = %friendly_name,
                        error = %format!("{err:#}"),
                        "Não foi possível consultar capacidades do dispositivo (pode estar em uso ou sem permissão de acesso)."
                    );
                    Vec::new()
                }
            }
        };

        Ok(VideoDeviceInfo {
            friendly_name,
            device_path,
            dshow_alt_name,
            capabilities,
        })
    }

    fn read_property_string(prop_bag: &IPropertyBag, name: PCWSTR) -> Option<String> {
        let mut variant = VARIANT::default();
        let res = unsafe { prop_bag.Read(name, &mut variant, None) };
        if res.is_err() {
            return None;
        }
        BSTR::try_from(&variant).ok().map(|bstr| bstr.to_string())
    }

    fn read_moniker_display_name(moniker: &IMoniker) -> Option<String> {
        let bind_ctx = unsafe { CreateBindCtx(0) }.ok()?;
        let pwstr = unsafe { moniker.GetDisplayName(&bind_ctx, None) }.ok()?;
        let owned = OwnedCoTaskPwstr(pwstr);
        owned.to_string_lossy()
    }

    fn query_device_capabilities(
        moniker: &IMoniker,
        friendly_name: &str,
    ) -> Result<Vec<VideoCapability>> {
        let filter: IBaseFilter = unsafe { moniker.BindToObject(None, None) }
            .with_context(|| format!("falha ao abrir IBaseFilter para '{friendly_name}'"))?;

        let enum_pins = unsafe { filter.EnumPins() }
            .with_context(|| format!("falha ao enumerar pinos de '{friendly_name}'"))?;

        let mut capabilities = Vec::new();

        loop {
            let mut pins = [None];
            let mut fetched: u32 = 0;
            let next_hr = unsafe { enum_pins.Next(&mut pins, Some(&mut fetched)) };
            if next_hr != S_OK || fetched == 0 {
                break;
            }

            let Some(pin) = pins[0].take() else {
                break;
            };

            let Ok(direction) = (unsafe { pin.QueryDirection() }) else {
                continue;
            };
            if direction != PINDIR_OUTPUT {
                continue;
            }

            let Ok(stream_config) = pin.cast::<IAMStreamConfig>() else {
                continue;
            };

            collect_stream_config_caps(&stream_config, friendly_name, &mut capabilities);
        }

        dedup_and_sort_capabilities(&mut capabilities);
        Ok(capabilities)
    }

    fn collect_stream_config_caps(
        stream_config: &IAMStreamConfig,
        friendly_name: &str,
        out: &mut Vec<VideoCapability>,
    ) {
        let mut count: i32 = 0;
        let mut caps_size: i32 = 0;

        if let Err(err) = unsafe { stream_config.GetNumberOfCapabilities(&mut count, &mut caps_size) }
        {
            tracing::warn!(
                device = %friendly_name,
                error = %err,
                "Falha em IAMStreamConfig::GetNumberOfCapabilities."
            );
            return;
        }

        if count <= 0 || caps_size < (size_of::<VIDEO_STREAM_CONFIG_CAPS>() as i32) {
            return;
        }

        let buf_len = (caps_size as usize).max(size_of::<VIDEO_STREAM_CONFIG_CAPS>());
        let mut scc_buf = vec![0u8; buf_len];

        for index in 0..count {
            scc_buf.fill(0);
            let mut raw_pmt: *mut AM_MEDIA_TYPE = ptr::null_mut();

            let res =
                unsafe { stream_config.GetStreamCaps(index, &mut raw_pmt, scc_buf.as_mut_ptr()) };
            if let Err(err) = res {
                tracing::debug!(
                    device = %friendly_name,
                    cap_index = index,
                    error = %err,
                    "Falha ao ler stream capability individual; ignorando."
                );
                continue;
            }

            let media_type = OwnedMediaType(raw_pmt);
            let Some(mt) = media_type.as_ref() else {
                continue;
            };

            if mt.majortype != MEDIATYPE_Video {
                continue;
            }

            let scc = unsafe {
                ptr::read_unaligned(scc_buf.as_ptr() as *const VIDEO_STREAM_CONFIG_CAPS)
            };

            if let Some(cap) = parse_video_capability(mt, &scc) {
                out.push(cap);
            }
        }
    }

    fn parse_video_capability(
        mt: &AM_MEDIA_TYPE,
        scc: &VIDEO_STREAM_CONFIG_CAPS,
    ) -> Option<VideoCapability> {
        if mt.pbFormat.is_null() {
            return None;
        }

        let (width, height, avg_time_per_frame) = if mt.formattype == FORMAT_VideoInfo {
            if (mt.cbFormat as usize) < size_of::<VIDEOINFOHEADER>() {
                return None;
            }
            let vih = unsafe { ptr::read_unaligned(mt.pbFormat as *const VIDEOINFOHEADER) };
            (
                vih.bmiHeader.biWidth.unsigned_abs(),
                vih.bmiHeader.biHeight.unsigned_abs(),
                vih.AvgTimePerFrame,
            )
        } else if mt.formattype == FORMAT_VideoInfo2 {
            if (mt.cbFormat as usize) < size_of::<VIDEOINFOHEADER2>() {
                return None;
            }
            let vih2 = unsafe { ptr::read_unaligned(mt.pbFormat as *const VIDEOINFOHEADER2) };
            (
                vih2.bmiHeader.biWidth.unsigned_abs(),
                vih2.bmiHeader.biHeight.unsigned_abs(),
                vih2.AvgTimePerFrame,
            )
        } else {
            return None;
        };

        if width == 0 || height == 0 {
            return None;
        }

        let (min_fps, max_fps, default_fps) =
            resolve_fps_bounds(scc.MinFrameInterval, scc.MaxFrameInterval, avg_time_per_frame);

        let pixel_format = pixel_format_from_subtype(mt.subtype);

        Some(VideoCapability {
            width,
            height,
            min_fps,
            max_fps,
            default_fps,
            pixel_format,
        })
    }

    fn pixel_format_from_subtype(subtype: GUID) -> PixelFormat {
        if subtype == MEDIASUBTYPE_NV12 {
            PixelFormat::Nv12
        } else if subtype == MEDIASUBTYPE_YUY2 {
            PixelFormat::Yuy2
        } else if subtype == MEDIASUBTYPE_MJPG {
            PixelFormat::Mjpeg
        } else if subtype == MEDIASUBTYPE_RGB24 {
            PixelFormat::Rgb24
        } else if subtype == MEDIASUBTYPE_RGB32 {
            PixelFormat::Rgb32
        } else if subtype == MEDIASUBTYPE_IYUV || subtype == MEDIASUBTYPE_I420 {
            PixelFormat::I420
        } else {
            PixelFormat::Other(format_unknown_subtype(subtype))
        }
    }

    fn format_unknown_subtype(guid: GUID) -> String {
        const FOURCC_TAIL: [u8; 8] = [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71];

        if guid.data2 == 0x0000 && guid.data3 == 0x0010 && guid.data4 == FOURCC_TAIL {
            let bytes = guid.data1.to_le_bytes();
            if bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
                if let Ok(fourcc) = std::str::from_utf8(&bytes) {
                    let trimmed = fourcc.trim();
                    if !trimmed.is_empty() {
                        return trimmed.to_string();
                    }
                }
            }
        }

        format!("{guid:?}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixel_format_priority_follows_adr_05() {
        assert!(PixelFormat::Nv12.priority() < PixelFormat::Yuy2.priority());
        assert!(PixelFormat::Yuy2.priority() < PixelFormat::Mjpeg.priority());
        assert!(PixelFormat::Mjpeg.priority() < PixelFormat::I420.priority());
        assert!(PixelFormat::I420.priority() < PixelFormat::Rgb24.priority());
        assert!(PixelFormat::Rgb24.priority() < PixelFormat::Rgb32.priority());
        assert!(
            PixelFormat::Rgb32.priority() < PixelFormat::Other("H264".to_string()).priority()
        );

        assert_eq!(
            PixelFormat::Nv12.dshow_ffmpeg_arg(),
            Some(("pixel_format", "nv12"))
        );
        assert_eq!(
            PixelFormat::Yuy2.dshow_ffmpeg_arg(),
            Some(("pixel_format", "yuyv422"))
        );
        assert_eq!(
            PixelFormat::Mjpeg.dshow_ffmpeg_arg(),
            Some(("vcodec", "mjpeg"))
        );
        assert_eq!(PixelFormat::Other("H264".to_string()).dshow_ffmpeg_arg(), None);
    }

    #[test]
    fn interval_100ns_conversion_handles_zero_and_common_rates() {
        assert_eq!(interval_100ns_to_fps(0), 0.0);
        assert_eq!(interval_100ns_to_fps(-166_666), 0.0);

        let fps_60 = interval_100ns_to_fps(166_666);
        assert!(
            (fps_60 - 60.0).abs() < 0.01,
            "esperado ~60 fps para 166666, obtido {fps_60}"
        );

        let fps_30 = interval_100ns_to_fps(333_333);
        assert!(
            (fps_30 - 30.0).abs() < 0.01,
            "esperado ~30 fps para 333333, obtido {fps_30}"
        );

        let fps_5994 = interval_100ns_to_fps(166_833);
        assert!(
            (fps_5994 - 59.94).abs() < 0.02,
            "esperado ~59.94 fps para 166833, obtido {fps_5994}"
        );
    }

    #[test]
    fn normalizes_dshow_moniker_display_name() {
        let pnp = r"@device:pnp:\\?\usb#vid_534d&pid_2109&mi_00#7&1234&0&0000#{65e8773d-8f56-11d0-a3b9-00a0c9223196}\global";
        let expected = r"@device_pnp_\\?\usb#vid_534d&pid_2109&mi_00#7&1234&0&0000#{65e8773d-8f56-11d0-a3b9-00a0c9223196}\global";
        assert_eq!(normalize_dshow_alt_name(pnp).as_deref(), Some(expected));

        let sw = r"@device:sw:{860BB310-5D01-11D0-BD3B-00A0C911CE86}\{A3FCE0F5-3493-419F-958A-ABA1250EC20B}";
        let expected_sw = r"@device_sw_{860BB310-5D01-11D0-BD3B-00A0C911CE86}\{A3FCE0F5-3493-419F-958A-ABA1250EC20B}";
        assert_eq!(normalize_dshow_alt_name(sw).as_deref(), Some(expected_sw));

        assert_eq!(normalize_dshow_alt_name("   "), None);
    }

    #[test]
    fn recommended_capability_prefers_1080p60_with_format_priority() {
        let cap_mjpeg_1080p60 = VideoCapability {
            width: 1920,
            height: 1080,
            min_fps: 30.0,
            max_fps: 60.0,
            default_fps: 60.0,
            pixel_format: PixelFormat::Mjpeg,
        };
        let cap_nv12_1080p60 = VideoCapability {
            width: 1920,
            height: 1080,
            min_fps: 30.0,
            max_fps: 59.94,
            default_fps: 59.94,
            pixel_format: PixelFormat::Nv12,
        };
        let cap_4k30_nv12 = VideoCapability {
            width: 3840,
            height: 2160,
            min_fps: 30.0,
            max_fps: 30.0,
            default_fps: 30.0,
            pixel_format: PixelFormat::Nv12,
        };

        let mut caps = vec![
            cap_mjpeg_1080p60.clone(),
            cap_4k30_nv12.clone(),
            cap_nv12_1080p60.clone(),
            cap_nv12_1080p60.clone(),
        ];
        dedup_and_sort_capabilities(&mut caps);
        assert_eq!(caps.len(), 3);

        let device_usb3 = VideoDeviceInfo {
            friendly_name: "USB 3.0 Capture".to_string(),
            device_path: None,
            dshow_alt_name: None,
            capabilities: caps,
        };
        assert_eq!(device_usb3.recommended_capability(), Some(&cap_nv12_1080p60));

        // Em placa USB 2.0, deve escolher 1080p60 MJPEG em vez de 1080p30 YUY2.
        let cap_yuy2_1080p30 = VideoCapability {
            width: 1920,
            height: 1080,
            min_fps: 5.0,
            max_fps: 30.0,
            default_fps: 30.0,
            pixel_format: PixelFormat::Yuy2,
        };
        let device_usb2 = VideoDeviceInfo {
            friendly_name: "USB 2.0 Capture".to_string(),
            device_path: None,
            dshow_alt_name: None,
            capabilities: vec![cap_yuy2_1080p30, cap_mjpeg_1080p60.clone()],
        };
        assert_eq!(device_usb2.recommended_capability(), Some(&cap_mjpeg_1080p60));
    }

    #[test]
    fn find_cached_video_capabilities_matches_active_device_and_ignores_empty_cache() {
        let cap_mjpeg = VideoCapability {
            width: 1920,
            height: 1080,
            min_fps: 30.0,
            max_fps: 60.0,
            default_fps: 60.0,
            pixel_format: PixelFormat::Mjpeg,
        };
        let cached = vec![
            VideoDeviceInfo {
                friendly_name: "Hagibis USB3 Video".to_string(),
                device_path: Some(r"\\?\usb#vid_534d&pid_2130#1234".to_string()),
                dshow_alt_name: Some(r"@device_pnp_\\?\usb#vid_534d&pid_2130#1234".to_string()),
                capabilities: vec![cap_mjpeg.clone()],
            },
            VideoDeviceInfo {
                friendly_name: "Empty Cache Card".to_string(),
                device_path: None,
                dshow_alt_name: Some("@device_pnp_empty".to_string()),
                capabilities: Vec::new(),
            },
        ];

        assert_eq!(
            find_cached_video_capabilities(
                &cached,
                Some(r"@device_pnp_\\?\usb#vid_534d&pid_2130#1234"),
                None,
                "Outro Nome"
            ),
            Some(std::slice::from_ref(&cap_mjpeg))
        );
        assert_eq!(
            find_cached_video_capabilities(
                &cached,
                None,
                Some(r"\\?\USB#VID_534D&PID_2130#1234"),
                "Outro Nome"
            ),
            Some(std::slice::from_ref(&cap_mjpeg))
        );
        assert_eq!(
            find_cached_video_capabilities(&cached, None, None, "hagibis usb3 video"),
            Some(std::slice::from_ref(&cap_mjpeg))
        );
        assert_eq!(
            find_cached_video_capabilities(
                &cached,
                Some("@device_pnp_empty"),
                None,
                "Empty Cache Card"
            ),
            None
        );
    }
}
