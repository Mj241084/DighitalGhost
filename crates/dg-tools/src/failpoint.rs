//! Crash- and race-injection points of the write protocol (§21 #12, §8.3).
//!
//! The tool code calls these at each step of the unified write protocol. Outside unit tests
//! and the `testing` feature every function is a no-op, so release builds only pay one
//! predictable branch; the real value is that the acceptance tests can stop the protocol at
//! an exact step and assert that recovery from that half-finished state is correct.
//!
//! An armed point is **one-shot**: the first call that matches consumes it, so a later
//! repetition of the same protocol step is not interrupted again.

#[cfg(any(test, feature = "testing"))]
mod imp {
    use std::sync::Mutex;

    /// `(name, delay_ms)`; `0` means "fail here", `> 0` means "pause here".
    static ARMED: Mutex<Option<(String, u64)>> = Mutex::new(None);
    /// Serialises tests that use the process-wide slot.
    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Serialises the write-protocol tests that share the process-wide failpoint slot.
    pub async fn serial() -> tokio::sync::MutexGuard<'static, ()> {
        SERIAL.lock().await
    }

    /// Makes the next `hit(name)` / `delay(name)` fire as a failure.
    pub fn arm(name: &str) {
        *ARMED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((name.to_owned(), 0));
    }

    /// Makes the next `delay(name)` pause for `ms` milliseconds instead of failing.
    pub fn arm_delay(name: &str, ms: u64) {
        *ARMED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((name.to_owned(), ms));
    }

    /// Removes any armed point.
    pub fn disarm() {
        *ARMED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// True when `name` is armed as a failure point (one-shot).
    pub fn hit(name: &str) -> bool {
        take(name).is_some_and(|ms| ms == 0)
    }

    /// The delay of `name` when it is armed as a pause (one-shot).
    pub fn delay(name: &str) -> Option<u64> {
        take(name).filter(|ms| *ms > 0)
    }

    fn take(name: &str) -> Option<u64> {
        let mut g = ARMED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if g.as_ref().is_some_and(|(n, _)| n == name) {
            g.take().map(|(_, ms)| ms)
        } else {
            None
        }
    }
}

#[cfg(not(any(test, feature = "testing")))]
mod imp {
    /// Never fires.
    pub fn hit(_: &str) -> bool {
        false
    }

    /// Never fires.
    pub fn delay(_: &str) -> Option<u64> {
        None
    }
}

pub use imp::*;
