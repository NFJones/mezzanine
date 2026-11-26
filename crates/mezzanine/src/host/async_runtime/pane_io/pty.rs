//! Tokio PTY readiness backend and process lifecycle adaptation.

use super::{
    AsRawFd, AsyncFd, AsyncPaneForegroundProcess, AsyncPaneIoFuture, AsyncPaneProcessIo, Duration,
    Instant, MezError, OwnedFd, PANE_INPUT_WRITE_READY_TIMEOUT, ProcessEvent, Result, Size, sleep,
    timeout,
};

/// Tokio readiness backend for a live portable-pty pane process.
///
/// The backend owns the `PaneProcess` after handoff from the actor and registers
/// a duplicated PTY master fd with Tokio. Reads are opportunistic nonblocking
/// polls, while output-activity waits and writes use reactor readiness. Process
/// termination is driven by nonblocking signal and `try_wait` polling.
#[derive(Debug)]
pub struct AsyncPtyPaneProcessIo {
    /// Stores the pane id value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pane_id: String,
    /// Stores the process value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    process: super::PaneProcess,
    /// Sticky for this exact backend: a later wait does not undo a reported
    /// termination error, including an adapter deadline before native polling.
    termination_failed: bool,
    /// Stores the pty value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pty: AsyncFd<AsyncPanePtyFd>,
}

impl AsyncPtyPaneProcessIo {
    /// Creates an async PTY backend for one live pane process.
    pub fn new(pane_id: impl Into<String>, process: super::PaneProcess) -> Result<Self> {
        let pane_id = pane_id.into();
        if pane_id.trim().is_empty() {
            return Err(MezError::invalid_args(
                "async pane PTY process backend pane id must not be empty",
            ));
        }
        let fd = match process.duplicate_master_fd() {
            Ok(fd) => fd,
            Err(error) => {
                return Err(error.into());
            }
        };
        let pty = match AsyncFd::new(AsyncPanePtyFd { fd }) {
            Ok(pty) => pty,
            Err(error) => {
                return Err(error.into());
            }
        };
        Ok(Self {
            pane_id,
            process,
            termination_failed: false,
            pty,
        })
    }

    /// Consumes the I/O backend, closing both PTY descriptors before the
    /// worker returns. A lifecycle event alone is not a native wait receipt.
    pub(super) fn finish_native_io(self) -> Option<super::PaneExitStatus> {
        if self.termination_failed {
            return None;
        }
        self.process.clean_native_wait_status()
    }
}

impl AsyncPaneProcessIo for AsyncPtyPaneProcessIo {
    /// Reports whether the live pane process can acknowledge shell records.
    #[cfg(target_os = "macos")]
    fn supports_shell_input_acknowledgements(&self) -> bool {
        self.process.supports_shell_input_acknowledgements()
    }

    /// Runs the read output operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn read_output<'a>(&'a mut self, max_bytes: usize) -> AsyncPaneIoFuture<'a, Option<Vec<u8>>> {
        Box::pin(async move {
            let bytes = self.process.read_available_output(max_bytes)?;
            if bytes.is_empty() {
                Ok(None)
            } else {
                Ok(Some(bytes))
            }
        })
    }

    /// Runs the output activity operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn output_activity<'a>(&'a mut self) -> Option<AsyncPaneIoFuture<'a, ()>> {
        Some(Box::pin(async move {
            let mut guard = self.pty.readable().await?;
            guard.clear_ready();
            Ok(())
        }))
    }

    /// Runs the write input operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn write_input<'a>(&'a mut self, bytes: &'a [u8]) -> AsyncPaneIoFuture<'a, usize> {
        let bytes = bytes.to_vec();
        Box::pin(async move {
            let mut written = 0usize;
            while written < bytes.len() {
                self.process.buffer_available_output_for_write()?;
                let mut guard =
                    match timeout(PANE_INPUT_WRITE_READY_TIMEOUT, self.pty.writable()).await {
                        Ok(Ok(guard)) => guard,
                        Ok(Err(error)) => {
                            if written > 0 {
                                return Ok(written);
                            }
                            return Err(error.into());
                        }
                        Err(_) => {
                            if written > 0 {
                                return Ok(written);
                            }
                            return Err(MezError::invalid_state(format!(
                                "pane PTY input write timed out after {} ms",
                                PANE_INPUT_WRITE_READY_TIMEOUT.as_millis()
                            )));
                        }
                    };
                match guard.try_io(|inner| {
                    mez_mux::process::write_pty_fd_nonblocking_io(
                        inner.get_ref().fd.as_raw_fd(),
                        &bytes[written..],
                    )
                }) {
                    Ok(Ok(count)) if count > 0 => {
                        written = written.saturating_add(count);
                    }
                    Ok(Ok(_)) => {
                        if written > 0 {
                            return Ok(written);
                        }
                        return Err(MezError::invalid_state(
                            "async pane PTY write accepted zero bytes",
                        ));
                    }
                    Ok(Err(error)) => {
                        if written > 0 {
                            return Ok(written);
                        }
                        return Err(error.into());
                    }
                    Err(_would_block) => continue,
                }
            }
            Ok(written)
        })
    }

    /// Runs the poll exit operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn poll_exit<'a>(&'a mut self) -> AsyncPaneIoFuture<'a, Option<ProcessEvent>> {
        let pane_id = self.pane_id.clone();
        Box::pin(async move {
            let Some(status) = self.process.poll_exit()? else {
                return Ok(None);
            };
            if self.process.has_pending_output() || !self.process.output_reader_closed() {
                return Ok(None);
            }
            Ok(Some(ProcessEvent::Exited {
                pane_id,
                primary_pid: Some(self.process.primary_pid()),
                exit_code: status.code,
                signal: status.signal.map(|signal| signal.to_string()),
            }))
        })
    }

    /// Runs the foreground process operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn foreground_process<'a>(
        &'a mut self,
    ) -> AsyncPaneIoFuture<'a, Option<AsyncPaneForegroundProcess>> {
        Box::pin(async move {
            let Some(process_group_id) = self.process.foreground_process_group_id() else {
                return Ok(None);
            };
            Ok(Some(AsyncPaneForegroundProcess {
                process_name: self.process.foreground_process_name(),
                process_group_id,
                current_working_directory: self.process.current_working_directory(),
            }))
        })
    }

    /// Runs the resize operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn resize<'a>(&'a mut self, size: Size) -> AsyncPaneIoFuture<'a, ()> {
        Box::pin(async move { self.process.resize(size).map_err(Into::into) })
    }

    /// Runs the terminate operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn terminate<'a>(&'a mut self, force: bool) -> AsyncPaneIoFuture<'a, ProcessEvent> {
        let pane_id = self.pane_id.clone();
        Box::pin(async move {
            let status = terminate_pane_process_async(&mut self.process, force)
                .await
                .inspect_err(|_| self.termination_failed = true)?;
            Ok(ProcessEvent::Exited {
                pane_id,
                primary_pid: Some(self.process.primary_pid()),
                exit_code: status.code,
                signal: status.signal.map(|signal| signal.to_string()),
            })
        })
    }
}

/// Carries Async Pane Pty Fd state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug)]
struct AsyncPanePtyFd {
    /// Stores the fd value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    fd: OwnedFd,
}

impl AsRawFd for AsyncPanePtyFd {
    /// Runs the as raw fd operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.fd.as_raw_fd()
    }
}

/// Terminates one pane process without blocking the async executor.
///
/// The primary child is polled before signaling so a naturally completed pane
/// is reaped without consulting a stale PTY foreground process group. Forced
/// termination sends KILL immediately; graceful termination progresses through
/// HUP, TERM, and KILL with bounded asynchronous waits. Signal and wait errors
/// are returned to the caller.
pub(super) async fn terminate_pane_process_async(
    process: &mut super::PaneProcess,
    force: bool,
) -> Result<super::PaneExitStatus> {
    if let Some(status) = process.poll_exit()? {
        return Ok(status);
    }
    let deadline = Instant::from_std(process.begin_native_termination(force)?);
    loop {
        // Read-only native status observation is safe after the deadline;
        // issuing a new signal/escalation after it is not.
        if let Some(status) = process.poll_exit()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            return Err(MezError::invalid_state(
                "pane process native termination deadline expired; exact ownership retained",
            ));
        }
        if let Some(status) = process.poll_native_termination(force)? {
            return Ok(status);
        }
        sleep(Duration::from_millis(10).min(deadline.saturating_duration_since(Instant::now())))
            .await;
    }
}
