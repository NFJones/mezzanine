//! Product-owned selection of the clock source for MMP custody.

use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};

use super::NativeBootClock;
use crate::storage::mmp_custody::elapsed_clock::{ClockCapture, NativeClock};
use mez_mmp_custody_store::{CustodyStoreError, Result};

#[derive(Clone, Default)]
pub(crate) struct ClockSource(Option<ClockCapture>);

impl ClockSource {
    /// Supplies a callback; native capture itself stays on the locked worker.
    pub(crate) fn into_capture(self) -> ClockCapture {
        self.0.unwrap_or_else(|| {
            Arc::new(|| {
                NativeBootClock::capture()
                    .map(|clock| Arc::new(CustodyBootClock(clock)) as Arc<dyn NativeClock>)
                    .ok_or_else(unavailable)
            })
        })
    }

    #[cfg(test)]
    pub(crate) fn controlled_for_tests(native_ms: u64) -> Self {
        let clock = Arc::new(ControlledClock(AtomicU64::new(native_ms)));
        Self(Some(Arc::new(move || Ok(clock.clone()))))
    }
}

/// Adapts the original retained platform clock without requalifying it.
#[derive(Debug)]
struct CustodyBootClock(NativeBootClock);

impl NativeClock for CustodyBootClock {
    fn boot_uuid(&self) -> &str {
        self.0.boot_uuid()
    }

    fn millis(&self) -> Result<u64> {
        self.0.millis().ok_or_else(unavailable)
    }

    #[cfg(test)]
    fn invalidate_for_tests(&self) {
        self.0.invalidate_for_tests();
    }
}

#[cfg(test)]
#[derive(Debug)]
struct ControlledClock(AtomicU64);

#[cfg(test)]
impl NativeClock for ControlledClock {
    fn boot_uuid(&self) -> &str {
        "01234567-89ab-cdef-0123-456789abcdef"
    }

    fn millis(&self) -> Result<u64> {
        let now = self.0.load(Ordering::Acquire);
        (now > 0).then_some(now).ok_or_else(unavailable)
    }

    fn invalidate_for_tests(&self) {
        self.0.store(0, Ordering::Release);
    }

    fn advance_for_tests(&self, now: u64) -> Result<()> {
        let previous = self.0.load(Ordering::Acquire);
        if previous == 0 || now < previous {
            return Err(unavailable());
        }
        self.0
            .compare_exchange(previous, now, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
            .map_err(|_| unavailable())
    }
}

fn unavailable() -> CustodyStoreError {
    CustodyStoreError::InvalidState("MMP original elapsed clock qualification unavailable".into())
}
