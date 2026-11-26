//! Runtime handle for a spawned pane process.
//!
//! The handle owns the PTY master, tracks process-group termination, and reads
//! or writes pane bytes through the master file descriptor in nonblocking mode.

use std::collections::VecDeque;
use std::io;
#[cfg(unix)]
use std::os::fd::{BorrowedFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use portable_pty::MasterPty;
use rustix::event::{PollFd, PollFlags, Timespec, poll as rustix_poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::{Errno, dup as rustix_dup, read as rustix_read, write as rustix_write};
use rustix::process::Signal;

use crate::{MuxError as MezError, Result};
use mez_terminal::TerminalSize;

use super::process_metadata::{
    RawEnvironmentEntry, current_working_directory_for_pid, process_environment_for_pid,
    process_executable_path_for_pid, process_name_for_pid,
};
use super::pty::{PTY_IO_CHUNK_BYTES, pty_size};
use super::types::ShellInputPacing;
use super::types::{PaneExitStatus, ShellInputDelivery};

/// Defines the DEFAULT OUTPUT BACKLOG LIMIT BYTES const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const DEFAULT_OUTPUT_BACKLOG_LIMIT_BYTES: usize = 16 * 1024 * 1024;
/// Maximum time a synchronous pane input write may wait for PTY progress.
///
/// The runtime uses pane input for agent-owned shell transactions. If the PTY
/// stops accepting bytes, the caller needs a bounded error instead of blocking
/// before shell-transaction timeout bookkeeping can run.
const PANE_INPUT_WRITE_STALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum pane input bytes written in one PTY write attempt.
///
/// PTYs are interactive streams, not bulk pipes. Keeping every physical write
/// comfortably below common line-discipline and remote transport thresholds
/// makes large paste and agent-action payloads observable as a sequence of
/// bounded progress steps instead of one fragile all-or-nothing write.
#[doc(hidden)]
pub const PTY_INPUT_WRITE_CHUNK_BYTES: usize = 1024;
/// Raw acknowledgement byte emitted after one generated shell-input record.
#[doc(hidden)]
pub const SHELL_INPUT_RECORD_ACK_BYTE: u8 = 0x1e;

/// Reports whether a generated shell-input record requests acknowledgement.
#[doc(hidden)]
pub fn shell_input_record_requires_ack(record: &[u8]) -> bool {
    record.ends_with(b"printf '\\036'\n") || shell_input_record_starts_fish_receiver(record)
}

/// Reports whether a record transfers terminal ownership to the Fish receiver.
///
/// This fixed trigger requires a fresh raw acknowledgement on every host before
/// encoded source may enter the terminal; prompt output cannot release it.
#[doc(hidden)]
pub fn shell_input_record_starts_fish_receiver(record: &[u8]) -> bool {
    record.starts_with(b"__mez_agent_wrapper_receive '__MEZ_WRAPPER_SOURCE_END_")
        && record.ends_with(b"__'\n")
}

/// Reports whether one deferred receiver record completes a logical frame.
///
/// Version-one sidecar and managed Bash/Zsh RX2 data records are physical
/// transport chunks inside a larger logical frame. Their frame-end record is
/// acknowledged only after the shell receiver validates accumulated sequence,
/// length, and digest. Command records, authenticated sentinels, and legacy
/// payloads keep the historical per-record acknowledgement contract.
#[doc(hidden)]
pub fn receiver_input_record_requires_ack(record: &[u8]) -> bool {
    record.starts_with(b"S1E ")
        || record.starts_with(b"MEZ_BASH_RX2_FRAME_END ")
        || record.starts_with(b"MEZ_ZSH_RX2_FRAME_END ")
        || record.starts_with(b"MEZ_ZSH_RX2_END ")
        || (!record.starts_with(b"S1B ")
            && !record.starts_with(b"S1D ")
            && !record.starts_with(b"MEZ_BASH_RX2_FRAME ")
            && !record.starts_with(b"MEZ_BASH_RX2_DATA ")
            && !record.starts_with(b"MEZ_ZSH_RX2_FRAME ")
            && !record.starts_with(b"MEZ_ZSH_RX2_DATA "))
}

/// Reports whether one dependency-free loader record requires acknowledgement.
///
/// Loader data records are bounded physical terminal lines but are consumed by
/// an already-running POSIX reader rather than an interactive editor. Linux
/// streams those records and acknowledges only the marker-correlated terminator.
/// Darwin acknowledges every record after the reader consumes it because PTY
/// echo does not prove that the constrained typeahead buffer has drained.
#[doc(hidden)]
pub fn loader_input_record_requires_ack(record: &[u8]) -> bool {
    cfg!(target_os = "macos") || record.starts_with(b"MEZ_LOADER_END_")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies synchronous pane-input writes allow thirty seconds of stalled PTY
    /// progress before surfacing a bounded failure.
    ///
    /// Agent shell transactions can need several seconds to drain large
    /// generated wrappers through slower remotes, but they still must not hang
    /// indefinitely when the PTY stops accepting input.
    #[test]
    fn sync_pane_input_write_timeout_is_thirty_seconds() {
        assert_eq!(PANE_INPUT_WRITE_STALL_TIMEOUT, Duration::from_secs(30));
    }

    /// Verifies only the canonical generated Fish receiver trigger waits for
    /// the receiver's raw acknowledgement before subsequent source records.
    ///
    /// Startup and prompt output can already be buffered when the trigger is
    /// written, so generic output activity must not release the first Base64
    /// record. Similar user commands must retain ordinary output pacing.
    #[test]
    fn generated_fish_receiver_trigger_requires_explicit_acknowledgement() {
        assert!(shell_input_record_requires_ack(
            b"__mez_agent_wrapper_receive '__MEZ_WRAPPER_SOURCE_END_marker-1__'\n"
        ));
        assert!(!shell_input_record_requires_ack(
            b"__mez_agent_wrapper_receive 'ordinary-user-argument'\n"
        ));
        assert!(!shell_input_record_requires_ack(
            b"printf ordinary-output\n"
        ));
        assert!(shell_input_record_requires_ack(
            b"encoded-wrapper-chunk; printf '\\036'\n"
        ));
    }

    /// Verifies physical sidecar chunks advance without acknowledgements until
    /// a logical frame-end record requests validated receiver progress.
    #[test]
    fn receiver_acknowledges_logical_sidecar_frame_boundaries() {
        assert!(!receiver_input_record_requires_ack(b"S1B 0 12 digest\n"));
        assert!(!receiver_input_record_requires_ack(b"S1D 0 cGF5bG9hZA==\n"));
        assert!(receiver_input_record_requires_ack(b"S1E 0\n"));
        assert!(!receiver_input_record_requires_ack(
            b"MEZ_ZSH_RX2_FRAME token marker 0 12 digest 1\n"
        ));
        assert!(!receiver_input_record_requires_ack(
            b"MEZ_ZSH_RX2_DATA token marker 0 0 cGF5bG9hZA==\n"
        ));
        assert!(receiver_input_record_requires_ack(
            b"MEZ_ZSH_RX2_FRAME_END token marker 0 1\n"
        ));
        assert!(receiver_input_record_requires_ack(
            b"MEZ_ZSH_RX2_END token marker 1 1 7 digest\n"
        ));
        assert!(!receiver_input_record_requires_ack(
            b"MEZ_BASH_RX2_FRAME token marker 0 12 digest 1\n"
        ));
        assert!(!receiver_input_record_requires_ack(
            b"MEZ_BASH_RX2_DATA token marker 0 cGF5bG9hZA==\n"
        ));
        assert!(receiver_input_record_requires_ack(
            b"MEZ_BASH_RX2_FRAME_END token marker 0 1 12 digest\n"
        ));
        assert!(receiver_input_record_requires_ack(
            b"MEZ_BASH_RX2_END token marker 1 7 digest\n"
        ));
        assert!(receiver_input_record_requires_ack(b"C dHJ1ZQo=\n"));
        assert!(receiver_input_record_requires_ack(
            b"__MEZ_COMMAND_PAYLOAD_END_marker__\n"
        ));
    }

    /// Verifies Linux streams loader data while Darwin explicitly acknowledges
    /// every consumed record to protect its constrained PTY typeahead buffer.
    #[test]
    fn loader_acknowledgement_policy_matches_host_pty_requirements() {
        assert_eq!(
            loader_input_record_requires_ack(b"cGF5bG9hZA==\n"),
            cfg!(target_os = "macos")
        );
        assert!(loader_input_record_requires_ack(
            b"MEZ_LOADER_END_0123456789abcdef0123456789abcdef\n"
        ));
    }

    /// Verifies repeated interrupted PTY polls consume the original timeout
    /// budget instead of restarting it after each signal.
    ///
    /// Pane shutdown and blocking input writes both rely on bounded PTY poll
    /// waits. Simulating several EINTR wakeups through elapsed-time accounting
    /// ensures signal storms cannot extend those waits indefinitely.
    #[test]
    fn pty_poll_timeout_budget_is_preserved_after_repeated_eintr() {
        let timeout = Duration::from_millis(100);
        let mut elapsed = Duration::ZERO;

        for interrupted_after in [10, 30, 40].map(Duration::from_millis) {
            elapsed += interrupted_after;
            assert_eq!(
                remaining_pty_poll_timeout(timeout, elapsed),
                Some(timeout - elapsed)
            );
        }

        elapsed += Duration::from_millis(30);
        assert_eq!(remaining_pty_poll_timeout(timeout, elapsed), None);
    }
}

/// Carries Pane Process state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
pub struct PaneProcess {
    /// Stores the child value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) child: super::retirement::RetainedPaneChild,
    /// Stores the master value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) master: Box<dyn MasterPty + Send>,
    /// Stores the output backlog value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) output_backlog: VecDeque<u8>,
    /// Reusable initialized storage for nonblocking PTY reads.
    ///
    /// The fixed-size allocation avoids allocating and zeroing a fresh buffer
    /// for every readiness cycle.
    pub(super) output_read_buffer: Vec<u8>,
    /// Stores the output backlog limit bytes value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) output_backlog_limit_bytes: usize,
    /// Stores the output activity sequence value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) output_activity_sequence: u64,
    /// Stores the output closed value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) output_closed: bool,
    /// Whether the pane was launched as its configured interactive shell.
    #[cfg(target_os = "macos")]
    pub(super) shell_input_acknowledgements_supported: bool,
    /// Monotonic count of shell-record acknowledgement bytes read from the PTY.
    ///
    /// Shell receiver handoff snapshots this counter before writing a record and
    /// waits for it to advance, avoiding repeated scans of the retained output
    /// backlog. Saturation preserves monotonic comparisons over process life.
    pub(super) shell_input_acknowledgements_seen: usize,
    /// Exact environment requested when this pane was spawned on macOS.
    ///
    /// Darwin can omit another process's environment from `KERN_PROCARGS2`,
    /// so retain the launch contract as a fallback for pane-root evidence.
    #[cfg(target_os = "macos")]
    pub(super) launch_environment: Vec<RawEnvironmentEntry>,
    /// Stores the primary pid value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) primary_pid: u32,
    /// Stores the process group leader value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) process_group_leader: Option<i32>,
    /// Stores the initial working directory value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) initial_working_directory: Option<PathBuf>,
    /// Stores the exit status value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) exit_status: Option<PaneExitStatus>,
}

impl std::fmt::Debug for PaneProcess {
    /// Runs the fmt operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PaneProcess")
            .field("primary_pid", &self.primary_pid)
            .field("process_group_leader", &self.process_group_leader)
            .field("exit_status", &self.exit_status)
            .finish_non_exhaustive()
    }
}

impl PaneProcess {
    /// Runs the primary pid operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn primary_pid(&self) -> u32 {
        self.primary_pid
    }

    /// Returns the process-group leader recorded when the pane process was
    /// spawned.
    ///
    /// Portable PTY backends can expose a process-group leader that differs
    /// from the child pid returned as `primary_pid`. Foreground-shell checks use
    /// this value to compare PTY foreground process groups against the shell's
    /// process group instead of assuming pid and pgid are identical.
    pub fn process_group_leader(&self) -> Option<i32> {
        self.process_group_leader
    }

    /// Returns the live process name when the host exposes it.
    ///
    /// On Linux this reads `/proc/<pid>/comm`, so the value tracks the current
    /// executable name after shell `exec` replacement. Platforms without an
    /// equivalent non-invasive process query return `None`.
    pub fn process_name(&self) -> Option<String> {
        process_name_for_pid(self.primary_pid)
    }

    /// Reports whether this process can acknowledge generated shell records.
    #[doc(hidden)]
    #[cfg(target_os = "macos")]
    pub fn supports_shell_input_acknowledgements(&self) -> bool {
        self.shell_input_acknowledgements_supported
    }

    /// Returns the foreground process-group id currently owning the pane PTY.
    ///
    /// Interactive shells move foreground jobs into their own process group; this
    /// lets the runtime derive mux-like pane titles from the active program even
    /// when that program does not emit an OSC title sequence.
    pub fn foreground_process_group_id(&self) -> Option<u32> {
        foreground_process_group_id(self.master.as_raw_fd()?)
    }

    /// Returns the host-reported foreground process-group leader name.
    ///
    /// This is best-effort because process metadata can disappear as jobs exit
    /// and not all hosts expose process names through `/proc`-style interfaces.
    pub fn foreground_process_name(&self) -> Option<String> {
        process_name_for_pid(self.foreground_process_group_id()?)
    }

    /// Returns the process current working directory when the host exposes it.
    ///
    /// On Linux this reads `/proc/<pid>/cwd`, so the value tracks directory
    /// changes made by the pane's primary process. If the process exits before
    /// the host metadata can be read, this falls back to the directory used at
    /// spawn time so pane state remains stable for short-lived commands.
    pub fn current_working_directory(&self) -> Option<PathBuf> {
        current_working_directory_for_pid(self.primary_pid)
            .or_else(|| self.initial_working_directory.clone())
    }

    /// Returns the live process executable path when the host exposes it.
    ///
    /// On Linux this reads `/proc/<pid>/exe`, so the value tracks shell
    /// `exec` replacement. Platforms without an equivalent non-invasive
    /// process query return `None`.
    pub fn executable_path(&self) -> Option<PathBuf> {
        process_executable_path_for_pid(self.primary_pid)
    }

    /// Returns the live process exec-time environment when the host exposes it.
    ///
    /// On Linux this reads `/proc/<pid>/environ`; the result reflects the
    /// environment captured when the process was executed and does not track
    /// later variable changes. On macOS, panes spawned by this process use
    /// their exact launch contract because `KERN_PROCARGS2` can omit or briefly
    /// misattribute a child environment; the kernel reader remains a fallback
    /// for handles without launch metadata. Values may contain arbitrary
    /// non-UTF-8 bytes and must be treated as protected runtime state.
    pub fn environment(&self) -> Option<Vec<RawEnvironmentEntry>> {
        #[cfg(target_os = "macos")]
        if !self.launch_environment.is_empty() {
            return Some(self.launch_environment.clone());
        }
        process_environment_for_pid(self.primary_pid).filter(|environment| !environment.is_empty())
    }

    /// Runs the resize operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn resize(&self, size: TerminalSize) -> Result<()> {
        self.master
            .resize(pty_size(size))
            .map_err(|error| MezError::invalid_state(format!("pane PTY resize failed: {error}")))
    }

    /// Writes complete input bytes while preserving concurrent pane output.
    ///
    /// PTY terminal echo can fill the master output buffer while a large shell
    /// transaction is still being written, especially on macOS. When a write
    /// would block this method drains available output into the normal bounded
    /// backlog before waiting for writability. It returns an error if no write
    /// progress occurs within the configured stall timeout or the output
    /// backlog cannot accept enough data to unblock the terminal.
    pub fn write_input(&mut self, input: &[u8]) -> Result<()> {
        let fd = self.master_fd()?;
        let mut written = 0usize;
        let mut last_progress = Instant::now();
        while written < input.len() {
            let chunk_end = written
                .saturating_add(PTY_INPUT_WRITE_CHUNK_BYTES)
                .min(input.len());
            match write_pty_fd_nonblocking_io(fd, &input[written..chunk_end]) {
                Ok(0) => {
                    return Err(MezError::invalid_state(
                        "pane PTY write accepted zero bytes",
                    ));
                }
                Ok(count) => {
                    written = written.saturating_add(count);
                    last_progress = Instant::now();
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    self.buffer_available_output(self.output_backlog_limit_bytes)?;
                    if last_progress.elapsed() >= PANE_INPUT_WRITE_STALL_TIMEOUT {
                        return Err(MezError::invalid_state(format!(
                            "pane PTY input write timed out after {} ms",
                            PANE_INPUT_WRITE_STALL_TIMEOUT.as_millis()
                        )));
                    }
                    let _ = wait_for_pty_fd_writability(Some(fd), Duration::from_millis(50))?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// Writes generated shell source one complete interactive record at a time.
    ///
    /// Darwin can accept several terminal records before its interactive shell
    /// consumes the first one, overflowing the shell's own typeahead buffer.
    /// macOS therefore waits for fresh pane output after every record while
    /// retaining that output in the ordinary backlog. Other Unix hosts use the
    /// normal streaming writer after the Fish receiver ownership trigger has
    /// received its fresh raw acknowledgement.
    pub fn write_shell_input(&mut self, input: &[u8]) -> Result<()> {
        self.write_shell_delivery(&ShellInputDelivery::generated_source(input.to_vec()))
    }

    /// Writes a typed generated-shell delivery through the current pacing owner.
    pub fn write_shell_delivery(&mut self, delivery: &ShellInputDelivery) -> Result<()> {
        delivery
            .validate_logical_records()
            .map_err(|error| MezError::invalid_args(error.to_string()))?;
        let input = delivery.bytes.as_slice();
        // A canonical receiver trigger owns its ACK contract independently of
        // general launch metadata. Explicit Fish children can have that
        // receiver installed even when ordinary shell pacing was not inferred.
        let fish_receiver_trigger_end =
            if matches!(delivery.pacing, ShellInputPacing::GeneratedSource) {
                input
                    .iter()
                    .position(|byte| *byte == b'\n')
                    .map(|index| index + 1)
                    .filter(|end| shell_input_record_starts_fish_receiver(&input[..*end]))
            } else {
                None
            };
        #[cfg(not(target_os = "macos"))]
        {
            if input.is_empty() {
                return Ok(());
            }
            if matches!(delivery.pacing, ShellInputPacing::LoaderAcknowledged) {
                if !delivery.receiver_acknowledgements {
                    return Err(MezError::invalid_state(
                        "loader-acknowledged shell delivery was not negotiated",
                    ));
                }
                self.buffer_available_output_for_write()?;
                let baseline = self.shell_input_acknowledgements_seen;
                self.write_input(input)?;
                if !self.wait_for_shell_input_ack_after(baseline, PANE_INPUT_WRITE_STALL_TIMEOUT)? {
                    return Err(MezError::invalid_state(
                        "foreign loader did not acknowledge its terminator",
                    ));
                }
                return Ok(());
            }
            if let Some(end) = fish_receiver_trigger_end {
                self.buffer_available_output_for_write()?;
                let baseline = self.shell_input_acknowledgements_seen;
                self.write_input(&input[..end])?;
                if !self.wait_for_shell_input_ack_after(baseline, PANE_INPUT_WRITE_STALL_TIMEOUT)? {
                    return Err(MezError::invalid_state(
                        "Fish wrapper receiver did not acknowledge terminal ownership",
                    ));
                }
                return self.write_input(&input[end..]);
            }
            self.write_input(input)
        }

        #[cfg(target_os = "macos")]
        {
            let receiver_acknowledged =
                matches!(delivery.pacing, ShellInputPacing::ReceiverAcknowledged);
            let loader_acknowledged =
                matches!(delivery.pacing, ShellInputPacing::LoaderAcknowledged);
            if receiver_acknowledged
                && (!delivery.receiver_acknowledgements
                    || !self.supports_shell_input_acknowledgements())
            {
                return Err(MezError::invalid_state(
                    "receiver-acknowledged shell delivery was not negotiated",
                ));
            }
            if loader_acknowledged && !delivery.receiver_acknowledgements {
                return Err(MezError::invalid_state(
                    "loader-acknowledged shell delivery was not negotiated",
                ));
            }
            if !self.supports_shell_input_acknowledgements()
                && !loader_acknowledged
                && fish_receiver_trigger_end.is_none()
            {
                return self.write_input(input);
            }
            let mut written = 0usize;
            while written < input.len() {
                let record_len = input[written..]
                    .iter()
                    .position(|byte| *byte == b'\n')
                    .map_or(input.len() - written, |index| index + 1);
                let record = &input[written..written + record_len];
                // Attribute only output observed after this record boundary.
                // A delayed acknowledgement from earlier generated work may
                // already be readable even though it has not reached the
                // monotonic counter yet. Drain it before capturing baselines so
                // it cannot release this record and shift pacing one step ahead.
                self.buffer_available_output_for_write()?;
                let activity = self.output_activity_sequence();
                let acknowledgement_count = self.shell_input_acknowledgements_seen;
                self.write_input(record)?;
                written = written.saturating_add(record_len);
                let receiver_record_acknowledged =
                    receiver_acknowledged && receiver_input_record_requires_ack(record);
                let loader_record_acknowledged =
                    loader_acknowledged && loader_input_record_requires_ack(record);
                // Even a standalone canonical trigger must settle ownership
                // before a later delivery can supply its encoded source.
                if receiver_record_acknowledged
                    || loader_record_acknowledged
                    || (!receiver_acknowledged
                        && !loader_acknowledged
                        && (written < input.len()
                            || shell_input_record_starts_fish_receiver(record)))
                {
                    let waits_for_acknowledgement = receiver_record_acknowledged
                        || loader_record_acknowledged
                        || shell_input_record_requires_ack(record);
                    let acknowledged = if waits_for_acknowledgement {
                        self.wait_for_shell_input_ack_after(
                            acknowledgement_count,
                            PANE_INPUT_WRITE_STALL_TIMEOUT,
                        )?
                    } else {
                        self.wait_for_output_activity_after(
                            activity,
                            PANE_INPUT_WRITE_STALL_TIMEOUT,
                        )
                    };
                    if !acknowledged {
                        return Err(MezError::invalid_state(format!(
                            "pane shell input pacing timed out after {} ms: record_index={} record_count={} delivery_id={:?} pacing={:?} wait_kind={} activity_before={} activity_after={} acknowledgements_before={} acknowledgements_after={} supported={} foreground_process_group={:?} foreground_process={:?} record={:?} backlog_tail={:?}",
                            PANE_INPUT_WRITE_STALL_TIMEOUT.as_millis(),
                            input[..written.saturating_sub(record_len)]
                                .iter()
                                .filter(|byte| **byte == b'\n')
                                .count()
                                .saturating_add(1),
                            input
                                .iter()
                                .filter(|byte| **byte == b'\n')
                                .count()
                                .saturating_add(usize::from(!input.ends_with(b"\n"))),
                            delivery.delivery_id,
                            delivery.pacing,
                            if waits_for_acknowledgement {
                                "acknowledgement"
                            } else {
                                "output_activity"
                            },
                            activity,
                            self.output_activity_sequence(),
                            acknowledgement_count,
                            self.shell_input_acknowledgements_seen,
                            self.supports_shell_input_acknowledgements(),
                            self.foreground_process_group_id(),
                            self.foreground_process_name(),
                            String::from_utf8_lossy(&record[..record.len().min(96)]),
                            String::from_utf8_lossy(
                                &self
                                    .output_backlog
                                    .iter()
                                    .rev()
                                    .take(256)
                                    .copied()
                                    .collect::<Vec<u8>>()
                            ),
                        )));
                    }
                    self.buffer_available_output_for_write()?;
                }
            }
            Ok(())
        }
    }

    /// Waits until the pane shell emits one additional record acknowledgement.
    fn wait_for_shell_input_ack_after(
        &mut self,
        acknowledgement_count: usize,
        timeout: Duration,
    ) -> Result<bool> {
        let started = Instant::now();
        loop {
            self.buffer_available_output_for_write()?;
            if self.shell_input_acknowledgements_seen > acknowledgement_count {
                return Ok(true);
            }
            let elapsed = started.elapsed();
            if elapsed >= timeout
                || !wait_for_pty_fd_readiness(self.master_fd().ok(), timeout - elapsed)?
            {
                return Ok(false);
            }
        }
    }

    /// Buffers currently readable PTY output without consuming the backlog.
    ///
    /// Async pane writers call this between write-readiness attempts so
    /// terminal echo cannot deadlock a large input write. Buffered bytes remain
    /// available through `read_available_output` in their original order.
    #[doc(hidden)]
    pub fn buffer_available_output_for_write(&mut self) -> Result<()> {
        self.buffer_available_output(self.output_backlog_limit_bytes)
    }

    /// Runs the read available output operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn read_available_output(&mut self, max_bytes: usize) -> Result<Vec<u8>> {
        if max_bytes == 0 {
            return Err(MezError::invalid_args(
                "pane output read limit must be greater than zero",
            ));
        }

        self.buffer_available_output(max_bytes)?;

        let read_len = max_bytes.min(self.output_backlog.len());
        Ok(drain_output_backlog(&mut self.output_backlog, read_len))
    }

    /// Returns the monotonic blocking output-activity sequence.
    ///
    /// Synchronous compatibility paths use this sequence before polling output,
    /// then wait for a larger sequence value instead of sleeping blindly.
    pub fn output_activity_sequence(&self) -> u64 {
        self.output_activity_sequence
    }

    /// Blocks until output activity exceeds `sequence` or `timeout` expires.
    ///
    /// Returns `true` when newer PTY activity is already known or the master fd
    /// becomes readable/hung up, and `false` when the timeout elapses.
    pub fn wait_for_output_activity_after(&self, sequence: u64, timeout: Duration) -> bool {
        if self.output_activity_sequence > sequence || self.output_closed {
            return true;
        }
        wait_for_pty_fd_readiness(self.master_fd().ok(), timeout).unwrap_or(false)
    }

    /// Returns whether the PTY master has observed EOF, hangup, or shutdown.
    pub fn output_reader_closed(&self) -> bool {
        self.output_closed
    }

    /// Returns whether output remains buffered or waiting to be drained.
    pub fn has_pending_output(&mut self) -> bool {
        let _ = self.buffer_available_output(1);
        !self.output_backlog.is_empty()
    }

    /// Runs the buffer available output operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn buffer_available_output(&mut self, target_bytes: usize) -> Result<()> {
        if self.output_closed || target_bytes == 0 {
            return Ok(());
        }
        while self.output_backlog.len() < target_bytes {
            let available_backlog = self
                .output_backlog_limit_bytes
                .saturating_sub(self.output_backlog.len());
            if available_backlog == 0 {
                break;
            }
            let read_limit = target_bytes
                .saturating_sub(self.output_backlog.len())
                .min(available_backlog)
                .clamp(1, PTY_IO_CHUNK_BYTES);
            let master_fd = self.master_fd()?;
            match read_pty_fd_nonblocking(master_fd, &mut self.output_read_buffer[..read_limit])? {
                PtyRead::Bytes(count) => {
                    if !append_output_chunk_to_backlog(
                        &mut self.output_backlog,
                        &self.output_read_buffer[..count],
                        self.output_backlog_limit_bytes,
                    ) {
                        break;
                    }
                    {
                        self.shell_input_acknowledgements_seen = self
                            .shell_input_acknowledgements_seen
                            .saturating_add(shell_input_acknowledgement_count(
                                &self.output_read_buffer[..count],
                            ));
                    }
                    self.output_activity_sequence = self.output_activity_sequence.saturating_add(1);
                }
                PtyRead::WouldBlock => break,
                PtyRead::Closed => {
                    self.output_closed = true;
                    self.output_activity_sequence = self.output_activity_sequence.saturating_add(1);
                    break;
                }
            }
        }
        Ok(())
    }

    /// Runs the poll exit operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn poll_exit(&mut self) -> Result<Option<PaneExitStatus>> {
        if let Some(status) = self.exit_status {
            return Ok(Some(status));
        }

        let Some(status) = self.child.try_wait()? else {
            return Ok(None);
        };
        let status = PaneExitStatus::from_portable_exit_status(status);
        self.exit_status = Some(status);
        Ok(Some(status))
    }

    /// Runs the recorded exit status operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn recorded_exit_status(&self) -> Option<PaneExitStatus> {
        self.exit_status
    }

    /// Observes an exact native wait with no latched cleanup failure. This
    /// does not poll, signal, attest PTY closure, or prove an adapter joined.
    pub fn clean_native_wait_status(&self) -> Option<PaneExitStatus> {
        self.child
            .clean_wait_status()
            .cloned()
            .map(PaneExitStatus::from_portable_exit_status)
    }

    /// Duplicates the PTY master fd for registration with Tokio readiness.
    ///
    /// The duplicated descriptor refers to the same nonblocking open file
    /// description as the portable-pty master. Async pane workers use it only
    /// for readiness and data transfer while this handle retains resize and
    /// process metadata ownership.
    #[cfg(unix)]
    pub fn duplicate_master_fd(&self) -> Result<OwnedFd> {
        rustix_dup(borrow_raw_pty_fd(self.master_fd()?))
            .map_err(io::Error::from)
            .map_err(Into::into)
    }

    /// Returns the raw PTY master fd exposed by portable-pty on Unix hosts.
    #[cfg(unix)]
    pub(super) fn master_fd(&self) -> Result<RawFd> {
        self.master
            .as_raw_fd()
            .ok_or_else(|| MezError::invalid_state("pane PTY master did not expose a raw fd"))
    }

    /// Runs the wait operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn wait(&mut self) -> Result<PaneExitStatus> {
        let status = self.child.wait()?;
        let status = PaneExitStatus::from_portable_exit_status(status);
        self.exit_status = Some(status);
        Ok(status)
    }

    /// Terminates the pane process group and returns the primary child status.
    ///
    /// Polls before signaling the immutable native birth group, never cached
    /// foreground metadata. HUP/TERM grace is clipped to the child's original
    /// absolute cleanup deadline. Group errors do not skip independent exact
    /// root force and bounded wait; the first typed failure is returned even
    /// when that wait succeeds. Unproven children remain owned for retry.
    pub fn terminate(&mut self, grace: Duration) -> Result<PaneExitStatus> {
        if let Some(status) = self.poll_exit()? {
            return Ok(status);
        }
        let deadline = self.child.begin_termination(false)?;
        let mut first = None;
        loop {
            match self.child.poll_termination_with_grace(false, grace) {
                Ok(Some(status)) => {
                    let status = PaneExitStatus::from_portable_exit_status(status);
                    self.exit_status = Some(status);
                    return first.map_or(Ok(status), Err);
                }
                Ok(None) => {}
                Err(error) => {
                    first.get_or_insert(error);
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let error = MezError::invalid_state(
                    "owned native child did not reap before its cleanup deadline",
                );
                self.child.record_failure("native synchronous wait", &error);
                return Err(first.unwrap_or(error));
            }
            match self.wait_until_exit(Duration::from_millis(5).min(remaining)) {
                Ok(Some(status)) => return first.map_or(Ok(status), Err),
                Ok(None) => {}
                Err(error) => {
                    self.child.record_failure("native synchronous wait", &error);
                    first.get_or_insert(error);
                }
            }
        }
    }

    /// Signals checked native birth authority, not public foreground metadata.
    /// KILL independently addresses the exact root even if group signaling
    /// fails; no signal is issued after an authoritative successful wait.
    #[doc(hidden)]
    pub fn send_signal_to_process_group(&mut self, signal: Signal) -> Result<()> {
        if self.poll_exit()?.is_some() {
            return Ok(());
        }
        if !self.child.record_signal(signal)? {
            return Ok(());
        }
        if signal == Signal::KILL {
            self.child.force_retirement()
        } else {
            self.child.signal_group(signal)
        }
    }

    /// Kills the exact native root independently of cached foreground metadata.
    /// Native completion still requires a subsequent successful poll/wait.
    pub fn kill_owned_root(&mut self) -> Result<()> {
        self.child.kill().map_err(Into::into)
    }

    /// Starts/continues one absolute native termination budget across handoffs.
    pub fn begin_native_termination(&mut self, force: bool) -> Result<Instant> {
        self.child.begin_termination(force)
    }

    /// Advances retained native signal/wait progress without blocking.
    pub fn poll_native_termination(&mut self, force: bool) -> Result<Option<PaneExitStatus>> {
        let Some(status) = self.child.poll_termination(force)? else {
            return Ok(None);
        };
        let status = PaneExitStatus::from_portable_exit_status(status);
        self.exit_status = Some(status);
        Ok(Some(status))
    }

    /// Runs the wait until exit operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn wait_until_exit(&mut self, timeout: Duration) -> Result<Option<PaneExitStatus>> {
        let started = Instant::now();
        loop {
            let activity_sequence = self.output_activity_sequence();
            if let Some(status) = self.poll_exit()? {
                return Ok(Some(status));
            }
            let elapsed = started.elapsed();
            if elapsed >= timeout {
                return Ok(None);
            }
            if self.wait_for_output_activity_after(activity_sequence, timeout - elapsed) {
                let _ = self.read_available_output(PTY_IO_CHUNK_BYTES)?;
            }
        }
    }
}

/// Runs the configure pty master nonblocking operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn configure_pty_master_nonblocking(master: &dyn MasterPty) -> Result<()> {
    let fd = master
        .as_raw_fd()
        .ok_or_else(|| MezError::invalid_state("pane PTY master did not expose a raw fd"))?;
    let borrowed = borrow_raw_pty_fd(fd);
    let flags = fcntl_getfl(borrowed).map_err(io::Error::from)?;
    if !flags.contains(OFlags::NONBLOCK) {
        fcntl_setfl(borrowed, flags | OFlags::NONBLOCK).map_err(io::Error::from)?;
    }
    Ok(())
}

/// Carries Pty Read state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PtyRead {
    /// Represents the Bytes case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Bytes(usize),
    /// Represents the Would Block case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    WouldBlock,
    /// Represents the Closed case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Closed,
}

/// Runs the read pty fd nonblocking operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn read_pty_fd_nonblocking(fd: RawFd, buffer: &mut [u8]) -> Result<PtyRead> {
    if buffer.is_empty() {
        return Err(MezError::invalid_args(
            "pane PTY read buffer must not be empty",
        ));
    }
    loop {
        match rustix_read(borrow_raw_pty_fd(fd), &mut *buffer) {
            Ok(0) => return Ok(PtyRead::Closed),
            Ok(count) => return Ok(PtyRead::Bytes(count)),
            Err(Errno::INTR) => continue,
            Err(Errno::IO) => return Ok(PtyRead::Closed),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Ok(PtyRead::WouldBlock);
            }
            Err(error) => return Err(io::Error::from(error).into()),
        }
    }
}

/// Runs the write pty fd nonblocking io operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
#[doc(hidden)]
pub fn write_pty_fd_nonblocking_io(fd: RawFd, bytes: &[u8]) -> io::Result<usize> {
    rustix_write(borrow_raw_pty_fd(fd), bytes).map_err(io::Error::from)
}

/// Runs the wait for pty fd readiness operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn wait_for_pty_fd_readiness(fd: Option<RawFd>, timeout: Duration) -> Result<bool> {
    wait_for_pty_fd_events(fd, PollFlags::IN, timeout)
}

/// Runs the wait for pty fd writability operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn wait_for_pty_fd_writability(fd: Option<RawFd>, timeout: Duration) -> Result<bool> {
    wait_for_pty_fd_events(fd, PollFlags::OUT, timeout)
}

/// Runs the wait for pty fd events operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn wait_for_pty_fd_events(fd: Option<RawFd>, flags: PollFlags, timeout: Duration) -> Result<bool> {
    let Some(fd) = fd else {
        return Ok(false);
    };
    let mut poll_fd = [PollFd::from_borrowed_fd(borrow_raw_pty_fd(fd), flags)];
    let started = Instant::now();
    let mut remaining = timeout;
    loop {
        let timeout_spec = duration_to_timespec(remaining)?;
        match rustix_poll(&mut poll_fd, Some(&timeout_spec)) {
            Ok(_) => {
                let revents = poll_fd[0].revents();
                return Ok(revents.intersects(flags | PollFlags::HUP | PollFlags::ERR));
            }
            Err(Errno::INTR) => {}
            Err(error) => return Err(io::Error::from(error).into()),
        }

        let Some(next_remaining) = remaining_pty_poll_timeout(timeout, started.elapsed()) else {
            return Ok(false);
        };
        remaining = next_remaining;
    }
}

/// Computes the remaining PTY poll timeout after an interrupted wait.
///
/// Returning `None` means the original timeout budget has already elapsed and
/// callers should treat the poll as timed out rather than issuing another
/// blocking wait with a refreshed full timeout.
fn remaining_pty_poll_timeout(timeout: Duration, elapsed: Duration) -> Option<Duration> {
    if elapsed >= timeout {
        None
    } else {
        Some(timeout - elapsed)
    }
}

/// Runs the duration to timespec operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn duration_to_timespec(duration: Duration) -> Result<Timespec> {
    Timespec::try_from(duration)
        .map_err(|_| MezError::invalid_args("pane PTY poll timeout is too large"))
}

/// Runs the borrow raw pty fd operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn borrow_raw_pty_fd(fd: RawFd) -> BorrowedFd<'static> {
    // SAFETY: pane PTY descriptors are validated by portable-pty and borrowed
    // only for immediate syscalls; ownership remains with the live pane handle
    // or a duplicated async worker descriptor.
    unsafe { BorrowedFd::borrow_raw(fd) }
}

/// Runs the append output chunk to backlog operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn append_output_chunk_to_backlog(
    backlog: &mut VecDeque<u8>,
    bytes: &[u8],
    limit_bytes: usize,
) -> bool {
    if bytes.is_empty() {
        return true;
    }
    if limit_bytes == 0 || bytes.len() > limit_bytes {
        return false;
    }
    if backlog.len().saturating_add(bytes.len()) > limit_bytes {
        return false;
    }
    backlog.extend(bytes.iter().copied());
    true
}

/// Removes up to `max_bytes` from a possibly wrapped output backlog in order.
pub(super) fn drain_output_backlog(backlog: &mut VecDeque<u8>, max_bytes: usize) -> Vec<u8> {
    let read_len = max_bytes.min(backlog.len());
    let mut output = Vec::with_capacity(read_len);
    let (front, wrapped) = backlog.as_slices();
    let front_len = read_len.min(front.len());
    output.extend_from_slice(&front[..front_len]);
    let wrapped_len = read_len.saturating_sub(front_len);
    output.extend_from_slice(&wrapped[..wrapped_len]);
    backlog.drain(..read_len);
    output
}

/// Counts shell-record acknowledgement bytes in one newly read PTY chunk.
pub(super) fn shell_input_acknowledgement_count(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .filter(|byte| **byte == SHELL_INPUT_RECORD_ACK_BYTE)
        .count()
}

/// Converts a host process-group value into a usable foreground-group id.
///
/// POSIX reserves positive values for process-group ids. Zero means that a
/// terminal temporarily has no foreground owner on some hosts, while negative
/// values report failure and must not reach positive-only PID APIs.
#[cfg(any(unix, test))]
pub(super) fn foreground_process_group_id_from_raw(process_group: i32) -> Option<u32> {
    (process_group > 0)
        .then(|| u32::try_from(process_group).ok())
        .flatten()
}

/// Returns the foreground process group without constructing a PID from an
/// absent Darwin terminal owner.
#[cfg(target_os = "macos")]
fn foreground_process_group_id(fd: std::os::fd::RawFd) -> Option<u32> {
    // SAFETY: `fd` comes from portable-pty's live master handle and is borrowed
    // only for the duration of this immediate tcgetpgrp query.
    let process_group = unsafe { libc::tcgetpgrp(fd) };
    foreground_process_group_id_from_raw(process_group)
}

/// Returns the foreground process group through rustix on Unix hosts whose
/// backend already rejects a terminal with no foreground owner.
#[cfg(all(unix, not(target_os = "macos")))]
fn foreground_process_group_id(fd: std::os::fd::RawFd) -> Option<u32> {
    // SAFETY: `fd` comes from portable-pty's live master handle and is borrowed
    // only for the duration of this immediate tcgetpgrp query.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    let process_group = rustix::termios::tcgetpgrp(fd).ok()?;
    foreground_process_group_id_from_raw(process_group.as_raw_pid())
}

/// Runs the foreground process group id operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
#[cfg(not(unix))]
fn foreground_process_group_id(_fd: i32) -> Option<u32> {
    None
}
