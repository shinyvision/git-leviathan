use std::sync::{LazyLock, Mutex};

use super::hooks::HookReport;

#[derive(Debug, Clone)]
pub enum GitNotice {
    Hook(HookReport),
    StashRetained(String),
}

struct ReportBus {
    tx: tokio::sync::mpsc::UnboundedSender<GitNotice>,
    rx: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<GitNotice>>>,
}

static REPORT_BUS: LazyLock<ReportBus> = LazyLock::new(|| {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    ReportBus {
        tx,
        rx: Mutex::new(Some(rx)),
    }
});

impl GitNotice {
    pub(super) fn publish(self) {
        let _ = REPORT_BUS.tx.send(self);
    }
}

/// Hand out the receiver of repository notices. Only the first call gets it.
pub fn take_git_notice_receiver() -> Option<tokio::sync::mpsc::UnboundedReceiver<GitNotice>> {
    REPORT_BUS.rx.lock().ok().and_then(|mut guard| guard.take())
}
