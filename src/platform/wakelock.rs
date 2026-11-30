/// Controle Win32 de Wake Lock (`SetThreadExecutionState`) para impedir que o monitor apague
/// ou o sistema suspenda enquanto o vídeo da placa de captura estiver ativo.
#[derive(Debug, Default)]
pub struct WakeLock {
    active: bool,
}

impl WakeLock {
    pub fn new() -> Self {
        Self { active: false }
    }

    /// Indica se o Wake Lock está atualmente ativo.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Ativa ou desativa o Wake Lock de forma idempotente (ignora chamadas redundantes).
    pub fn set_active(&mut self, active: bool) {
        if self.active == active {
            return;
        }

        apply_platform_wakelock(active);
        self.active = active;
    }
}

impl Drop for WakeLock {
    fn drop(&mut self) {
        // Garante que o controle normal de energia seja devolvido ao Windows ao encerrar.
        self.set_active(false);
    }
}

#[cfg(target_os = "windows")]
fn apply_platform_wakelock(active: bool) {
    use windows::Win32::System::Power::{
        SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
    };

    let flags = if active {
        ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED
    } else {
        ES_CONTINUOUS
    };

    let prev = unsafe { SetThreadExecutionState(flags) };
    if prev.0 == 0 {
        tracing::warn!(
            active,
            "SetThreadExecutionState retornou 0 ao atualizar o estado do WakeLock."
        );
    } else {
        tracing::debug!(active, "WakeLock Win32 atualizado via SetThreadExecutionState.");
    }
}

#[cfg(not(target_os = "windows"))]
fn apply_platform_wakelock(active: bool) {
    tracing::debug!(active, "WakeLock no-op fora do Windows.");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_lock_transitions_idempotently() {
        let mut lock = WakeLock::new();
        assert!(!lock.is_active());

        lock.set_active(true);
        assert!(lock.is_active());

        // Chamada redundante mantém estado ativo sem erro
        lock.set_active(true);
        assert!(lock.is_active());

        lock.set_active(false);
        assert!(!lock.is_active());

        // Chamada redundante mantém estado inativo sem erro
        lock.set_active(false);
        assert!(!lock.is_active());
    }
}
