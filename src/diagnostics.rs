#[derive(Debug, Clone, Copy, Default)]
pub struct Diagnostics {
    enabled: bool,
}

impl Diagnostics {
    pub fn disabled() -> Self {
        Self { enabled: false }
    }

    pub fn enabled() -> Self {
        Self { enabled: true }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn emit(&self, stage: &str, message: impl AsRef<str>) {
        if !self.enabled {
            return;
        }
        eprintln!("[diag:{stage}] {}", message.as_ref());
    }
}
