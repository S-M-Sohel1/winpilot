//! Lets the app around the engine pause or interrupt actions, such as while the user is talking.

use crate::stop::now_ms;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// A pause ends by itself after this long, in case its owner never hears the key go up.
const MAX_PAUSE_MS: u64 = 120_000;

#[derive(Default)]
pub struct Control {
    pauses: AtomicU32,
    paused_at: AtomicU64,
    interrupted: AtomicBool,
}

/// Actions stay paused until this is dropped.
pub struct PauseGuard(Arc<Control>);

impl Drop for PauseGuard {
    fn drop(&mut self) {
        self.0.pauses.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Control {
    /// Holds back the next key, click or step until the guard is dropped.
    pub fn pause(self: &Arc<Self>) -> PauseGuard {
        self.paused_at.store(now_ms(), Ordering::SeqCst);
        self.pauses.fetch_add(1, Ordering::SeqCst);
        PauseGuard(self.clone())
    }

    pub fn is_paused(&self) -> bool {
        self.pauses.load(Ordering::SeqCst) > 0 && now_ms().saturating_sub(self.paused_at.load(Ordering::SeqCst)) < MAX_PAUSE_MS
    }

    /// Makes typing, waits and `run_steps` end early, until [`Control::resume`].
    pub fn interrupt(&self) {
        self.interrupted.store(true, Ordering::SeqCst);
    }

    pub fn resume(&self) {
        self.interrupted.store(false, Ordering::SeqCst);
    }

    pub fn is_interrupted(&self) -> bool {
        self.interrupted.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pauses_nest_and_expire() {
        let c = Arc::new(Control::default());
        let a = c.pause();
        let b = c.pause();
        drop(a);
        assert!(c.is_paused());
        c.paused_at.store(now_ms() - MAX_PAUSE_MS, Ordering::SeqCst);
        assert!(!c.is_paused());
        drop(b);
        assert!(!c.is_paused());
    }
}
