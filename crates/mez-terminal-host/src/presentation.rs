//! Applies terminal presentation modes to one local endpoint. This owner
//! tracks cleanup obligations, not the identity or acceptance of a rendered view.

use std::io;
use std::time::Duration;

use mez_mux::attached_client::{
    attached_terminal_enhanced_keyboard_reporting_frame,
    attached_terminal_enter_presentation_frame, attached_terminal_restore_presentation_frame,
};

use crate::async_fd::AsyncTerminalFds;

const RESTORE_TIMEOUT: Duration = Duration::from_millis(50);

/// The unwritten suffix of each reset sequence. Stack pop is non-idempotent;
/// neither a completed pop nor any part of its prefix can be sent twice.
#[derive(Debug, Default)]
struct RestoreProgress {
    keyboard_pop: &'static [u8],
    presentation_reset: &'static [u8],
}

impl RestoreProgress {
    async fn write<F>(&mut self, mut write: impl FnMut(&'static [u8]) -> F) -> io::Result<()>
    where
        F: Future<Output = io::Result<usize>>,
    {
        for remaining in [&mut self.keyboard_pop, &mut self.presentation_reset] {
            while !remaining.is_empty() {
                let written = write(remaining).await?;
                // The writer returns a positive count for nonempty input.
                // Record it before any further await can suspend cleanup.
                *remaining = &remaining[written..];
            }
        }
        Ok(())
    }
}

/// Owns presentation reset through the last write, before the descriptor
/// driver restores file status flags. The caller owns client and frame policy.
#[derive(Debug)]
pub struct TerminalPresentation<'fd> {
    fds: AsyncTerminalFds<'fd>,
    active: bool,
    restore: RestoreProgress,
}

impl<'fd> TerminalPresentation<'fd> {
    /// Takes ownership of a registered local endpoint without writing to it.
    pub fn new(fds: AsyncTerminalFds<'fd>) -> Self {
        Self {
            fds,
            active: false,
            restore: RestoreProgress::default(),
        }
    }

    /// Borrows the endpoint to read input or apply caller-encoded frames.
    pub fn fds(&self) -> &AsyncTerminalFds<'fd> {
        &self.fds
    }

    /// Reports whether one Kitty keyboard reporting push is outstanding.
    pub fn keyboard_reporting(&self) -> bool {
        !self.restore.keyboard_pop.is_empty()
    }

    /// Records an observed push or pop only after the entire transition prefix
    /// was written. This records a local mode, not a frame delivery receipt.
    pub fn record_keyboard_transition(&mut self, enabled: bool) {
        self.restore.keyboard_pop = if enabled {
            attached_terminal_enhanced_keyboard_reporting_frame(false)
        } else {
            &[]
        };
    }

    /// Enters presentation once, arming cleanup before the first write so
    /// failed or cancelled entry retains its obligation to reset the terminal.
    pub async fn enter(&mut self) -> io::Result<()> {
        if self.active {
            return Ok(());
        }
        self.restore.presentation_reset = attached_terminal_restore_presentation_frame();
        self.fds
            .write_all(attached_terminal_enter_presentation_frame())
            .await?;
        self.active = true;
        Ok(())
    }

    /// Tries the keyboard pop and presentation reset in order under one
    /// deadline. A timeout ends the best-effort cleanup; I/O errors are
    /// returned for the caller to classify. If cancelled, finish cleanup (or
    /// drop this endpoint) before writing more frames or changing modes.
    pub async fn restore(&mut self) -> io::Result<()> {
        if self.restore.keyboard_pop.is_empty() && self.restore.presentation_reset.is_empty() {
            return Ok(());
        }
        let fds = &self.fds;
        let result = tokio::time::timeout(
            RESTORE_TIMEOUT,
            self.restore.write(|bytes| fds.write_some(bytes)),
        )
        .await;
        self.active = false;
        self.restore = RestoreProgress::default();
        result.unwrap_or(Ok(()))
    }
}

impl Drop for TerminalPresentation<'_> {
    fn drop(&mut self) {
        let _ = self.fds.write_best_effort(self.restore.keyboard_pop);
        let _ = self.fds.write_best_effort(self.restore.presentation_reset);
    }
}

#[cfg(test)]
mod tests;
