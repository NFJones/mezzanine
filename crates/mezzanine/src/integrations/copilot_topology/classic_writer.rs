//! Native qualification for the managed classic hook's actual socket writer.
//! Run off actor. Passing these checks does not enroll a source or settle a
//! callback; the caller still owns the source transaction and reply fence.

use super::*;
use crate::integrations::copilot_paired_hook::{RELINKER_COMMAND, ROUTE_COMMAND};
use crate::runtime::{UnixOriginProcess, UnixParentProcess};
use std::os::unix::fs::MetadataExt;

fn unavailable() -> MezError {
    MezError::forbidden("Copilot classic writer unavailable")
}

/// Retains the daemon lifetime and the route publication lock. Drop the
/// guard at actor settlement before handing the reply to the socket writer.
pub(crate) struct ClassicWriter {
    daemon: UnixParentProcess,
    extension: Option<UnixParentProcess>,
    association: String,
    _route_lock: std::fs::File,
}

impl ClassicWriter {
    pub(crate) fn daemon(&self) -> &ProcessParentIdentity {
        &self.daemon.identity
    }

    /// Inert binding to the verified receipt or daemon startup namespace.
    pub(crate) fn association(&self) -> &str {
        &self.association
    }

    /// Nonblocking check for the final actor publication fence.
    pub(crate) fn daemon_is_live(&self) -> bool {
        self.daemon.is_live()
            && self
                .extension
                .as_ref()
                .is_none_or(UnixParentProcess::is_live)
    }

    /// Full native recheck on the worker after durable I/O.
    pub(crate) fn revalidate(&self, origin: &UnixOriginProcess) -> Result<()> {
        revalidate_chain(origin, &self.daemon, self.extension.as_ref())
    }

    /// Qualify a relinker of this Mez executable, anchored to the actual Unix
    /// writer. The server instance, socket and root must be receiver-owned.
    pub(crate) fn capture(
        origin: &UnixOriginProcess,
        root: &Path,
        server: &str,
        socket: &Path,
        generation: u64,
    ) -> Result<Self> {
        let (_, mode) = observe_relinker(origin)?;
        let parent = origin.capture_parent().map_err(|_| unavailable())?;
        let (daemon, extension) = match mode {
            RelinkerMode::Classic => (parent, None),
            RelinkerMode::Extension => (
                parent.capture_parent().map_err(|_| unavailable())?,
                Some(parent),
            ),
        };
        revalidate_chain(origin, &daemon, extension.as_ref())?;
        let envelope = harness_pairing::observed_launch_envelope(daemon.identity.process_id)
            .map_err(|_| unavailable())?;
        let route = launch_route(&daemon.identity, envelope.as_ref(), Some(root))
            .map_err(|_| unavailable())?;
        let lock =
            lock_current_destination(root, &daemon.identity, &route, server, socket, generation)?;
        // Route lookup may have waited on filesystem reads. Recheck the kernel
        // anchors and command before handing the lock to the transaction owner.
        revalidate_chain(origin, &daemon, extension.as_ref())?;
        Ok(Self {
            daemon,
            extension,
            association: harness_pairing::digest(&[
                "copilot-lifecycle-association/1",
                &route.token,
            ]),
            _route_lock: lock,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RelinkerMode {
    Classic,
    Extension,
}

/// Fixed modes must retain their respective parent shapes. In particular a
/// recovery worker cannot fall back to the direct path after reparenting.
fn revalidate_chain(
    origin: &UnixOriginProcess,
    daemon: &UnixParentProcess,
    extension: Option<&UnixParentProcess>,
) -> Result<()> {
    let (writer, mode) = observe_relinker(origin)?;
    let daemon = daemon.reobserve().map_err(|_| unavailable())?;
    let valid = match (mode, extension) {
        (RelinkerMode::Classic, None) => {
            writer.parent_process_id == daemon.process_id
                && verify_managed_server(&daemon) == Some(true)
        }
        (RelinkerMode::Extension, Some(extension)) => {
            let host = extension.reobserve().map_err(|_| unavailable())?;
            writer.parent_process_id == host.process_id
                && verify_managed_extension_host(&host, &daemon)
        }
        _ => false,
    };
    if !valid || observe_relinker(origin)? != (writer, mode) {
        return Err(unavailable());
    }
    Ok(())
}

fn observe_relinker(origin: &UnixOriginProcess) -> Result<(ProcessParentIdentity, RelinkerMode)> {
    if !origin.writer_confirmed() || origin.uid() != current_effective_uid() {
        return Err(unavailable());
    }
    let writer = origin.reobserve().map_err(|_| unavailable())?;
    let exe = format!("/proc/{}/exe", writer.process_id);
    let receiver = std::fs::metadata("/proc/self/exe").map_err(|_| unavailable())?;
    let same_executable = || {
        std::fs::metadata(&exe).is_ok_and(|candidate| {
            candidate.is_file()
                && (candidate.dev(), candidate.ino()) == (receiver.dev(), receiver.ino())
        })
    };
    if !same_executable() {
        return Err(unavailable());
    }
    let mode =
        mez_mux::process::classify_linux_process_arguments(writer.process_id, relinker_command)
            .flatten()
            .ok_or_else(unavailable)?;
    if !same_executable()
        || origin.reobserve().map_err(|_| unavailable())? != writer
        || !origin.writer_confirmed()
    {
        return Err(unavailable());
    }
    Ok((writer, mode))
}

fn relinker_command(arguments: &[Vec<u8>]) -> Option<RelinkerMode> {
    let [program, mode] = arguments else {
        return None;
    };
    if program.is_empty() {
        return None;
    }
    if mode == RELINKER_COMMAND.to_bytes() {
        Some(RelinkerMode::Classic)
    } else if mode == ROUTE_COMMAND.as_bytes() {
        Some(RelinkerMode::Extension)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classic_writer_requires_only_the_fixed_relinker_mode() {
        let argv = |args: &[&[u8]]| args.iter().map(|arg| arg.to_vec()).collect::<Vec<_>>();
        let mode = RELINKER_COMMAND.to_bytes();
        assert_eq!(
            relinker_command(&argv(&[b"/bin/mez", mode])),
            Some(RelinkerMode::Classic)
        );
        assert_eq!(
            relinker_command(&argv(&[b"/bin/mez", ROUTE_COMMAND.as_bytes()])),
            Some(RelinkerMode::Extension)
        );
        assert_eq!(
            relinker_command(&argv(&[b"/bin/mez", mode, b"extra"])),
            None
        );
        assert_eq!(
            relinker_command(&argv(&[b"/bin/mez", ROUTE_COMMAND.as_bytes(), b"extra"])),
            None
        );
        assert_eq!(
            relinker_command(&argv(&[b"/bin/mez", b"harness-peer"])),
            None
        );
    }
}
