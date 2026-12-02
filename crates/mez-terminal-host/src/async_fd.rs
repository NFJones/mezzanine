//! Tokio readiness and byte I/O for caller-selected terminal descriptors.
//! These operations do not encode frames or accept delivery receipts.

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};

use rustix::io::{Errno, read, write};
use tokio::io::unix::AsyncFd;

use crate::fd::NonblockingTerminalFds;

/// The endpoint that became ready, paired with its original descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalReady {
    Input(RawFd),
    Control(RawFd),
    Output(RawFd),
}

/// Borrows descriptors through readiness registration and I/O. Dropping the
/// endpoint deregisters them and restores the original status flags.
#[derive(Debug)]
pub struct AsyncTerminalFds<'fd> {
    input: AsyncFd<BorrowedFd<'fd>>,
    output: AsyncFd<BorrowedFd<'fd>>,
    control: Option<AsyncFd<BorrowedFd<'fd>>>,
    _flags: NonblockingTerminalFds<'fd>,
}

impl<'fd> AsyncTerminalFds<'fd> {
    /// Registers the descriptors inside a Tokio I/O runtime. Failed setup
    /// restores any status flags changed before the failure.
    pub fn new(
        input: BorrowedFd<'fd>,
        output: BorrowedFd<'fd>,
        control: Option<BorrowedFd<'fd>>,
    ) -> io::Result<Self> {
        let mut flags = NonblockingTerminalFds::default();
        flags.enable(input)?;
        flags.enable(output)?;
        if let Some(control) = control {
            flags.enable(control)?;
        }
        Ok(Self {
            input: AsyncFd::new(input)?,
            output: AsyncFd::new(output)?,
            control: control.map(AsyncFd::new).transpose()?,
            _flags: flags,
        })
    }

    /// Borrows the registered output, for example to query terminal size.
    pub fn output(&self) -> BorrowedFd<'_> {
        *self.output.get_ref()
    }

    /// Prefers input, then control, then output. Skip output during idle waits
    /// so a writable terminal cannot drive a busy redraw loop.
    pub async fn ready(&self, include_output: bool) -> io::Result<TerminalReady> {
        tokio::select! {
            biased;
            result = self.input.readable() => {
                let _ready = result?;
                Ok(TerminalReady::Input(self.input.get_ref().as_raw_fd()))
            }
            result = async {
                match &self.control {
                    Some(control) => control.readable().await,
                    None => std::future::pending().await,
                }
            } => {
                Ok(TerminalReady::Control(result?.get_inner().as_raw_fd()))
            }
            result = self.output.writable(), if include_output => {
                let _ready = result?;
                Ok(TerminalReady::Output(self.output.get_ref().as_raw_fd()))
            }
        }
    }

    /// Reads up to `max_bytes`; EOF yields an empty vector. Clears cached
    /// readiness after a successful read so the next wait observes new input.
    pub async fn read_input(&self, max_bytes: usize) -> io::Result<Vec<u8>> {
        let mut buffer = vec![0; max_bytes];
        loop {
            let mut ready = self.input.readable().await?;
            match ready.try_io(|inner| {
                loop {
                    match read(inner.get_ref(), buffer.as_mut_slice()) {
                        Err(Errno::INTR) => continue,
                        result => break result.map_err(io::Error::from),
                    }
                }
            }) {
                Ok(result) => {
                    buffer.truncate(result?);
                    ready.clear_ready();
                    return Ok(buffer);
                }
                Err(_) => continue,
            }
        }
    }

    /// Tries a nonblocking write. `None` means backpressure; zero for nonempty
    /// input is a `WriteZero` error rather than successful progress.
    pub fn try_write(&self, bytes: &[u8]) -> io::Result<Option<usize>> {
        match write_checked(self.output(), bytes) {
            Ok(count) => Ok(Some(count)),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Waits for writable output, then clears the observation before the
    /// caller retries a direct nonblocking write.
    pub async fn wait_output_writable(&self) -> io::Result<()> {
        self.output.writable().await?.clear_ready();
        Ok(())
    }

    /// Writes caller-encoded bytes using Tokio readiness. Callers provide any
    /// deadline and determine what successful completion permits.
    pub async fn write_all(&self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            bytes = &bytes[self.write_some(bytes).await?..];
        }
        Ok(())
    }

    /// Reports progress from one successful write, without awaiting another
    /// syscall after bytes are accepted. The caller can then retain its offset.
    pub(crate) async fn write_some(&self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        loop {
            let mut ready = self.output.writable().await?;
            if let Ok(result) = ready.try_io(|inner| write_checked(*inner.get_ref(), bytes)) {
                return result;
            }
        }
    }

    /// Attempts reset bytes during drop without waiting for writable output.
    pub fn write_best_effort(&self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            match write_checked(self.output(), bytes) {
                Ok(count) => bytes = &bytes[count..],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

fn write_checked(fd: BorrowedFd<'_>, bytes: &[u8]) -> io::Result<usize> {
    if bytes.is_empty() {
        return Ok(0);
    }
    match write(fd, bytes) {
        Ok(0) => Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "async attached terminal output write made no progress",
        )),
        result => result.map_err(io::Error::from),
    }
}
