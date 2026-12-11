//! Whether a fetch job is running (`backend/app/services/fetch.py`). Fetching itself comes in phase 4; what needs the
//! answer already (a backup is refused while a fetch writes) asks here.

use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Default)]
pub struct FetchGate {
    running: AtomicBool,
}

impl FetchGate {
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    pub fn set_running(&self, running: bool) {
        self.running.store(running, Ordering::SeqCst);
    }
}
