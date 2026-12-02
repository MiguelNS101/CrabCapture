use anyhow::Result;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const BACKOFF_SCHEDULE_SECS: &[u64] = &[1, 2, 3, 5];

/// Evento agrupado (debounced) emitido pelo monitor USB em background.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbChangeEvent {
    DevicesChanged { arrived: bool, removed: bool },
}

/// Máquina de estados pura para reconexão automática com backoff progressivo (`1s -> 2s -> 3s -> 5s`).
#[derive(Debug, Clone)]
pub struct ReconnectController {
    enabled: bool,
    attempt: usize,
    next_retry_at: Option<Instant>,
}

impl ReconnectController {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            attempt: 0,
            next_retry_at: None,
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.next_retry_at = None;
        }
    }

    #[allow(dead_code)]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Agenda a próxima tentativa de reconexão a partir de `now`, respeitando `enabled`.
    pub fn schedule_retry_at(&mut self, now: Instant) -> Option<Duration> {
        if !self.enabled {
            return None;
        }
        let idx = self.attempt.min(BACKOFF_SCHEDULE_SECS.len() - 1);
        let delay = Duration::from_secs(BACKOFF_SCHEDULE_SECS[idx]);
        self.attempt = self.attempt.saturating_add(1);
        self.next_retry_at = Some(now + delay);
        Some(delay)
    }

    /// Agenda a próxima tentativa de reconexão a partir de `Instant::now()`.
    pub fn schedule_retry(&mut self) -> Option<Duration> {
        self.schedule_retry_at(Instant::now())
    }

    /// Retorna `true` exatamente quando uma tentativa agendada venceu em `now`.
    pub fn poll_ready_at(&mut self, now: Instant) -> bool {
        if !self.enabled {
            self.next_retry_at = None;
            return false;
        }
        if let Some(due) = self.next_retry_at {
            if now >= due {
                self.next_retry_at = None;
                return true;
            }
        }
        false
    }

    /// Versão conveniente usando `Instant::now()`.
    pub fn poll_ready(&mut self) -> bool {
        self.poll_ready_at(Instant::now())
    }

    /// Tempo restante até a próxima tentativa agendada, se houver.
    pub fn remaining_at(&self, now: Instant) -> Option<Duration> {
        if !self.enabled {
            return None;
        }
        self.next_retry_at.map(|due| due.saturating_duration_since(now))
    }

    /// Tempo restante até a próxima tentativa a partir de `Instant::now()`.
    pub fn remaining(&self) -> Option<Duration> {
        self.remaining_at(Instant::now())
    }

    pub fn attempt_count(&self) -> usize {
        self.attempt
    }

    /// Reseta backoff e cancela qualquer tentativa pendente (stream ativo ou `R` manual).
    pub fn reset(&mut self) {
        self.attempt = 0;
        self.next_retry_at = None;
    }
}

/// Monitor de chegada/remoção de dispositivos USB em thread background dedicada (Win32 `HWND_MESSAGE`).
pub struct UsbMonitor {
    rx: Receiver<UsbChangeEvent>,
    hwnd_raw: isize,
    worker: Option<JoinHandle<()>>,
}

impl UsbMonitor {
    /// Inicia a thread de monitoramento USB Win32 com debounce de ~700 ms.
    ///
    /// Em caso de falha na criação da janela oculta ou notificação Win32, retorna `Err`
    /// para degradação graciosa sem panic.
    pub fn start(on_event: Arc<dyn Fn() + Send + Sync>) -> Result<Self> {
        #[cfg(target_os = "windows")]
        {
            win_impl::start_usb_monitor(on_event)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = on_event;
            let (_tx, rx) = std::sync::mpsc::channel();
            Ok(Self {
                rx,
                hwnd_raw: 0,
                worker: None,
            })
        }
    }

    /// Drena eventos pendentes de alteração USB de forma não-bloqueante.
    pub fn poll_events(&self) -> Vec<UsbChangeEvent> {
        let mut events = Vec::new();
        loop {
            match self.rx.try_recv() {
                Ok(ev) => events.push(ev),
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        events
    }

    /// Encerra o message loop Win32 (`WM_CLOSE` / `WM_QUIT`) e realiza `join()` limpo na thread.
    pub fn shutdown(&mut self) {
        #[cfg(target_os = "windows")]
        {
            win_impl::post_shutdown(self.hwnd_raw);
            self.hwnd_raw = 0;
        }
        if let Some(handle) = self.worker.take() {
            if let Err(err) = handle.join() {
                tracing::error!(?err, "Thread usb-monitor finalizou com erro inesperado.");
            }
        }
    }
}

impl Drop for UsbMonitor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(target_os = "windows")]
mod win_impl {
    use super::{UsbChangeEvent, UsbMonitor};
    use anyhow::{anyhow, Result};
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::{self, Sender};
    use std::sync::Arc;
    use std::thread;
    use windows::core::{GUID, PCWSTR};
    use windows::Win32::Foundation::{HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        GetWindowLongPtrW, KillTimer, PostMessageW, PostQuitMessage, RegisterClassExW,
        RegisterDeviceNotificationW, SetTimer, SetWindowLongPtrW, TranslateMessage,
        UnregisterClassW, UnregisterDeviceNotification, CREATESTRUCTW, DBT_DEVICEARRIVAL,
        DBT_DEVICEREMOVECOMPLETE, DBT_DEVTYP_DEVICEINTERFACE, DEVICE_NOTIFY_WINDOW_HANDLE,
        DEV_BROADCAST_DEVICEINTERFACE_W, DEV_BROADCAST_HDR, GWLP_USERDATA, HDEVNOTIFY,
        HWND_MESSAGE, MSG, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_DESTROY, WM_DEVICECHANGE,
        WM_NCCREATE, WM_QUIT, WM_TIMER, WNDCLASSEXW,
    };

    const DEBOUNCE_TIMER_ID: usize = 1;
    const DEBOUNCE_MS: u32 = 700;
    static CLASS_COUNTER: AtomicU64 = AtomicU64::new(1);

    /// `KSCATEGORY_CAPTURE` (`{65E8773D-8F56-11D0-A3B9-00A0C9223196}`) — filtros DirectShow/KS de captura.
    const KSCATEGORY_CAPTURE: GUID = GUID::from_u128(0x65e8773d_8f56_11d0_a3b9_00a0c9223196);
    /// `KSCATEGORY_VIDEO` (`{6994AD05-93EF-11D0-A3CC-00A0C9223196}`) — dispositivos de vídeo KS.
    const KSCATEGORY_VIDEO: GUID = GUID::from_u128(0x6994ad05_93ef_11d0_a3cc_00a0c9223196);
    /// `KSCATEGORY_VIDEO_CAMERA` (`{E5323777-F976-4F5B-9B55-B94699C46E44}`) — câmeras/placas UVC modernas.
    const KSCATEGORY_VIDEO_CAMERA: GUID = GUID::from_u128(0xe5323777_f976_4f5b_9b55_b94699c46e44);
    /// `KSCATEGORY_AUDIO` (`{6994AD04-93EF-11D0-A3CC-00A0C9223196}`) — endpoints de áudio KS/WASAPI.
    const KSCATEGORY_AUDIO: GUID = GUID::from_u128(0x6994ad04_93ef_11d0_a3cc_00a0c9223196);

    /// Apenas classes de interface de captura de vídeo e áudio são monitoradas, evitando que
    /// eventos PnP não relacionados (Bluetooth, Joy-Con/controles HID, monitores, hubs, energia)
    /// disparem rescans desnecessários enquanto uma placa de captura está transmitindo.
    const MONITORED_INTERFACE_CLASSES: &[GUID] = &[
        KSCATEGORY_CAPTURE,
        KSCATEGORY_VIDEO,
        KSCATEGORY_VIDEO_CAMERA,
        KSCATEGORY_AUDIO,
    ];

    pub(super) fn is_monitored_interface_guid(guid: &GUID) -> bool {
        MONITORED_INTERFACE_CLASSES.contains(guid)
    }

    struct MonitorWindowState {
        tx: Sender<UsbChangeEvent>,
        on_event: Arc<dyn Fn() + Send + Sync>,
        pending_arrived: bool,
        pending_removed: bool,
    }

    pub fn start_usb_monitor(on_event: Arc<dyn Fn() + Send + Sync>) -> Result<UsbMonitor> {
        let (event_tx, event_rx) = mpsc::channel::<UsbChangeEvent>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<isize, String>>();

        let worker = thread::Builder::new()
            .name("usb-monitor".to_string())
            .spawn(move || {
                usb_monitor_thread(event_tx, on_event, ready_tx);
            })
            .map_err(|err| anyhow!("falha ao criar thread usb-monitor: {err}"))?;

        let hwnd_raw = match ready_rx.recv() {
            Ok(Ok(hwnd)) => hwnd,
            Ok(Err(msg)) => {
                let _ = worker.join();
                return Err(anyhow!(msg));
            }
            Err(_) => {
                let _ = worker.join();
                return Err(anyhow!(
                    "thread usb-monitor encerrou antes de concluir inicialização"
                ));
            }
        };

        tracing::info!("Monitor de eventos USB Win32 iniciado (debounce {DEBOUNCE_MS} ms).");

        Ok(UsbMonitor {
            rx: event_rx,
            hwnd_raw,
            worker: Some(worker),
        })
    }

    pub fn post_shutdown(hwnd_raw: isize) {
        if hwnd_raw == 0 {
            return;
        }
        let hwnd = HWND(hwnd_raw as *mut c_void);
        unsafe {
            if PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)).is_err() {
                let _ = PostMessageW(hwnd, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }

    fn usb_monitor_thread(
        tx: Sender<UsbChangeEvent>,
        on_event: Arc<dyn Fn() + Send + Sync>,
        ready_tx: Sender<Result<isize, String>>,
    ) {
        let class_id = CLASS_COUNTER.fetch_add(1, Ordering::Relaxed);
        let class_name_str = format!("CaptureViewerUsbMonitor_{class_id}\0");
        let class_name_wide: Vec<u16> = class_name_str.encode_utf16().collect();
        let class_pcwstr = PCWSTR::from_raw(class_name_wide.as_ptr());

        let hinstance: HINSTANCE = match unsafe { GetModuleHandleW(None) } {
            Ok(module) => module.into(),
            Err(err) => {
                let _ = ready_tx.send(Err(format!("GetModuleHandleW falhou: {err}")));
                return;
            }
        };

        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(usb_wnd_proc),
            hInstance: hinstance,
            lpszClassName: class_pcwstr,
            ..Default::default()
        };

        let atom = unsafe { RegisterClassExW(&wc) };
        if atom == 0 {
            let _ = ready_tx.send(Err("RegisterClassExW falhou para usb-monitor".to_string()));
            return;
        }

        let state = Box::new(MonitorWindowState {
            tx,
            on_event,
            pending_arrived: false,
            pending_removed: false,
        });
        let state_ptr = Box::into_raw(state);

        let hwnd_res = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class_pcwstr,
                PCWSTR::null(),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                None,
                hinstance,
                Some(state_ptr as *const c_void),
            )
        };

        let hwnd = match hwnd_res {
            Ok(h) if !h.0.is_null() => h,
            Ok(_) => {
                unsafe {
                    drop(Box::from_raw(state_ptr));
                    let _ = UnregisterClassW(class_pcwstr, hinstance);
                }
                let _ = ready_tx.send(Err("CreateWindowExW retornou HWND nulo".to_string()));
                return;
            }
            Err(err) => {
                unsafe {
                    drop(Box::from_raw(state_ptr));
                    let _ = UnregisterClassW(class_pcwstr, hinstance);
                }
                let _ = ready_tx.send(Err(format!("CreateWindowExW falhou: {err}")));
                return;
            }
        };

        let mut notify_handles: Vec<HDEVNOTIFY> =
            Vec::with_capacity(MONITORED_INTERFACE_CLASSES.len());
        let mut last_reg_err = None;

        for &class_guid in MONITORED_INTERFACE_CLASSES {
            let mut filter = DEV_BROADCAST_DEVICEINTERFACE_W::default();
            filter.dbcc_size = size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32;
            filter.dbcc_devicetype = DBT_DEVTYP_DEVICEINTERFACE.0;
            filter.dbcc_classguid = class_guid;

            match unsafe {
                RegisterDeviceNotificationW(
                    HANDLE(hwnd.0),
                    &filter as *const _ as *const c_void,
                    DEVICE_NOTIFY_WINDOW_HANDLE,
                )
            } {
                Ok(handle) => notify_handles.push(handle),
                Err(err) => {
                    tracing::warn!(
                        guid = ?class_guid,
                        error = %err,
                        "RegisterDeviceNotificationW falhou para uma classe de dispositivo; continuando com as demais."
                    );
                    last_reg_err = Some(err);
                }
            }
        }

        if notify_handles.is_empty() {
            unsafe {
                let _ = DestroyWindow(hwnd);
                drop(Box::from_raw(state_ptr));
                let _ = UnregisterClassW(class_pcwstr, hinstance);
            }
            let err_msg = last_reg_err
                .map(|err| format!("RegisterDeviceNotificationW falhou: {err}"))
                .unwrap_or_else(|| "RegisterDeviceNotificationW não registrou nenhuma classe".to_string());
            let _ = ready_tx.send(Err(err_msg));
            return;
        }

        let _ = ready_tx.send(Ok(hwnd.0 as isize));

        let mut msg = MSG::default();
        loop {
            let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
            if ret.0 <= 0 {
                break;
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        unsafe {
            let _ = KillTimer(hwnd, DEBOUNCE_TIMER_ID);
            for handle in notify_handles {
                let _ = UnregisterDeviceNotification(handle);
            }
            let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(hwnd);
            drop(Box::from_raw(state_ptr));
            let _ = UnregisterClassW(class_pcwstr, hinstance);
        }

        tracing::debug!("Thread usb-monitor encerrada com limpeza completa.");
    }

    unsafe fn event_matches_monitored_interface(lparam: LPARAM) -> bool {
        if lparam.0 == 0 {
            return false;
        }
        let hdr = std::ptr::read_unaligned(lparam.0 as *const DEV_BROADCAST_HDR);
        if hdr.dbch_devicetype != DBT_DEVTYP_DEVICEINTERFACE {
            return false;
        }
        if (hdr.dbch_size as usize) < size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() {
            return false;
        }
        let dev = std::ptr::read_unaligned(lparam.0 as *const DEV_BROADCAST_DEVICEINTERFACE_W);
        is_monitored_interface_guid(&dev.dbcc_classguid)
    }

    unsafe extern "system" fn usb_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_NCCREATE => {
                if lparam.0 != 0 {
                    let cs = &*(lparam.0 as *const CREATESTRUCTW);
                    if !cs.lpCreateParams.is_null() {
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
                    }
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_DEVICECHANGE => {
                let event_type = wparam.0 as u32;
                let arrived = event_type == DBT_DEVICEARRIVAL;
                let removed = event_type == DBT_DEVICEREMOVECOMPLETE;

                if (arrived || removed) && event_matches_monitored_interface(lparam) {
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut MonitorWindowState;
                    if !ptr.is_null() {
                        let state = &mut *ptr;
                        state.pending_arrived |= arrived;
                        state.pending_removed |= removed;
                        // Reinicia o timer de debounce (~700 ms) para agrupar rajadas USB compostas.
                        let _ = SetTimer(hwnd, DEBOUNCE_TIMER_ID, DEBOUNCE_MS, None);
                    }
                }
                LRESULT(1)
            }
            WM_TIMER => {
                if wparam.0 == DEBOUNCE_TIMER_ID {
                    let _ = KillTimer(hwnd, DEBOUNCE_TIMER_ID);
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut MonitorWindowState;
                    if !ptr.is_null() {
                        let state = &mut *ptr;
                        let arrived = std::mem::take(&mut state.pending_arrived);
                        let removed = std::mem::take(&mut state.pending_removed);
                        if arrived || removed {
                            let _ = state
                                .tx
                                .send(UsbChangeEvent::DevicesChanged { arrived, removed });
                            (state.on_event)();
                        }
                    }
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_controller_progressive_backoff_and_reset() {
        let mut ctrl = ReconnectController::new(true);
        let t0 = Instant::now();

        assert_eq!(ctrl.schedule_retry_at(t0), Some(Duration::from_secs(1)));
        assert!(!ctrl.poll_ready_at(t0 + Duration::from_millis(900)));
        assert!(ctrl.poll_ready_at(t0 + Duration::from_secs(1)));
        // Após disparar, não dispara novamente até novo agendamento
        assert!(!ctrl.poll_ready_at(t0 + Duration::from_secs(10)));

        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(ctrl.schedule_retry_at(t1), Some(Duration::from_secs(2)));
        let t2 = t1 + Duration::from_secs(2);
        assert!(ctrl.poll_ready_at(t2));

        assert_eq!(ctrl.schedule_retry_at(t2), Some(Duration::from_secs(3)));
        let t3 = t2 + Duration::from_secs(3);
        assert!(ctrl.poll_ready_at(t3));

        // Teto de 5s
        assert_eq!(ctrl.schedule_retry_at(t3), Some(Duration::from_secs(5)));
        let t4 = t3 + Duration::from_secs(5);
        assert!(ctrl.poll_ready_at(t4));
        assert_eq!(ctrl.schedule_retry_at(t4), Some(Duration::from_secs(5)));

        // Reset imediato volta o próximo backoff para 1s e limpa pendência
        ctrl.reset();
        assert_eq!(ctrl.attempt_count(), 0);
        assert_eq!(ctrl.remaining_at(t4), None);
        assert_eq!(ctrl.schedule_retry_at(t4), Some(Duration::from_secs(1)));
    }

    #[test]
    fn reconnect_controller_respects_disabled_flag() {
        let mut ctrl = ReconnectController::new(false);
        let now = Instant::now();

        assert!(!ctrl.is_enabled());
        assert_eq!(ctrl.schedule_retry_at(now), None);
        assert!(!ctrl.poll_ready_at(now + Duration::from_secs(10)));

        // Habilita, agenda e depois desabilita -> cancela retry pendente
        ctrl.set_enabled(true);
        assert_eq!(ctrl.schedule_retry_at(now), Some(Duration::from_secs(1)));
        ctrl.set_enabled(false);
        assert_eq!(ctrl.remaining_at(now), None);
        assert!(!ctrl.poll_ready_at(now + Duration::from_secs(5)));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn monitored_interface_guids_match_capture_and_audio_only() {
        use windows::core::GUID;

        // KSCATEGORY_CAPTURE, KSCATEGORY_VIDEO, KSCATEGORY_VIDEO_CAMERA, KSCATEGORY_AUDIO
        assert!(win_impl::is_monitored_interface_guid(&GUID::from_u128(
            0x65e8773d_8f56_11d0_a3b9_00a0c9223196
        )));
        assert!(win_impl::is_monitored_interface_guid(&GUID::from_u128(
            0x6994ad05_93ef_11d0_a3cc_00a0c9223196
        )));
        assert!(win_impl::is_monitored_interface_guid(&GUID::from_u128(
            0xe5323777_f976_4f5b_9b55_b94699c46e44
        )));
        assert!(win_impl::is_monitored_interface_guid(&GUID::from_u128(
            0x6994ad04_93ef_11d0_a3cc_00a0c9223196
        )));

        // GUID_DEVINTERFACE_HID ({4D1E55B2-F16F-11CF-88CB-001111000030}) — controles/Joy-Con não devem disparar rescan
        assert!(!win_impl::is_monitored_interface_guid(&GUID::from_u128(
            0x4d1e55b2_f16f_11cf_88cb_001111000030
        )));
        // GUID_DEVINTERFACE_MONITOR ({E6F07B5F-EE97-4A90-B076-33F57BF4EAA7}) — eventos de display não devem disparar rescan
        assert!(!win_impl::is_monitored_interface_guid(&GUID::from_u128(
            0xe6f07b5f_ee97_4a90_b076_33f57bf4eaa7
        )));
    }
}
