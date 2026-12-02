//! Termios and size operations on terminal descriptors selected by the caller.

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};

use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::Errno;
use rustix::termios::{OptionalActions, Termios, tcgetattr, tcgetwinsize, tcsetattr};

/// Temporary raw mode on a borrowed terminal. The borrow keeps the descriptor
/// alive through explicit restoration or drop; the guard never closes it.
#[derive(Debug)]
pub struct TerminalRawModeGuard<'fd> {
    fd: BorrowedFd<'fd>,
    original: Option<Termios>,
}

impl<'fd> TerminalRawModeGuard<'fd> {
    /// Captures termios and immediately enables raw mode. Returns the native
    /// error if either operation fails.
    pub fn enable(fd: BorrowedFd<'fd>) -> Result<Self, Errno> {
        let original = tcgetattr(fd)?;
        let mut raw = original.clone();
        raw.make_raw();
        tcsetattr(fd, OptionalActions::Now, &raw)?;
        Ok(Self {
            fd,
            original: Some(original),
        })
    }

    /// Attempts to restore the captured termios once. Later calls are no-ops,
    /// including after a failed restore.
    pub fn restore(&mut self) -> Result<(), Errno> {
        if let Some(original) = self.original.take() {
            tcsetattr(self.fd, OptionalActions::Now, &original)?;
        }
        Ok(())
    }
}

impl Drop for TerminalRawModeGuard<'_> {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

/// Probes the terminal's nonzero `(columns, rows)`. Non-TTY endpoints and
/// terminals with an unknown size have no dimensions; other errors survive.
pub fn terminal_dimensions(fd: BorrowedFd<'_>) -> io::Result<Option<(u16, u16)>> {
    match tcgetwinsize(fd) {
        Ok(size) if size.ws_col > 0 && size.ws_row > 0 => Ok(Some((size.ws_col, size.ws_row))),
        Ok(_) | Err(Errno::NOTTY) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Temporarily enables nonblocking I/O on caller-selected descriptors, without
/// closing them. Keep the guard alive while readiness registration uses them.
/// Restoration is best effort and also runs on partially completed setup.
#[derive(Debug, Default)]
pub struct NonblockingTerminalFds<'fd> {
    saved: Vec<(BorrowedFd<'fd>, OFlags)>,
}

impl<'fd> NonblockingTerminalFds<'fd> {
    /// Saves the descriptor's current status flags and enables nonblocking I/O.
    /// A repeated descriptor within this guard is a no-op.
    pub fn enable(&mut self, fd: BorrowedFd<'fd>) -> io::Result<()> {
        if self
            .saved
            .iter()
            .any(|(saved, _)| saved.as_raw_fd() == fd.as_raw_fd())
        {
            return Ok(());
        }
        let original = fcntl_getfl(fd)?;
        if !original.contains(OFlags::NONBLOCK) {
            fcntl_setfl(fd, original | OFlags::NONBLOCK)?;
        }
        self.saved.push((fd, original));
        Ok(())
    }

    /// Restores captured status flags and forgets the saved descriptors.
    pub fn restore(&mut self) {
        // Different descriptors may alias one open file description. Unwind
        // in reverse so the earliest snapshot wins for aliases.
        for (fd, flags) in self.saved.drain(..).rev() {
            let _ = fcntl_setfl(fd, flags);
        }
    }
}

impl Drop for NonblockingTerminalFds<'_> {
    fn drop(&mut self) {
        self.restore();
    }
}
