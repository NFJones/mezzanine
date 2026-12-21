//! Native proof for the extension's own socket writer. Keep the selected
//! destination locked through settlement, not through reply delivery.

use super::*;
use crate::runtime::{UnixOriginProcess, UnixParentProcess};
use std::sync::Arc;

pub(crate) struct ExtensionWriter {
    daemon: Arc<UnixParentProcess>,
    route: PairingRoute,
    _route_lock: std::fs::File,
}

impl ExtensionWriter {
    pub(crate) fn capture(
        origin: &UnixOriginProcess,
        root: &Path,
        server: &str,
        socket: &Path,
        generation: u64,
    ) -> Result<Self> {
        if origin.uid() != current_effective_uid() || !origin.writer_confirmed() {
            return Err(MezError::forbidden("Copilot extension writer unavailable"));
        }
        let daemon = origin.capture_parent().map_err(|_| unreadable())?;
        verify_host(origin, &daemon)?;
        let launch = harness_pairing::observed_launch_envelope(daemon.identity.process_id)?;
        let route = launch_route(&daemon.identity, launch.as_ref(), Some(root))?;
        let lock =
            lock_current_destination(root, &daemon.identity, &route, server, socket, generation)?;
        verify_host(origin, &daemon)?;
        Ok(Self {
            daemon: Arc::new(daemon),
            route,
            _route_lock: lock,
        })
    }

    pub(crate) fn daemon(&self) -> &ProcessParentIdentity {
        &self.daemon.identity
    }

    pub(crate) fn daemon_lifetime(&self) -> Arc<UnixParentProcess> {
        Arc::clone(&self.daemon)
    }

    pub(crate) fn route(&self) -> &PairingRoute {
        &self.route
    }

    pub(crate) fn daemon_is_live(&self) -> bool {
        self.daemon.is_live()
    }

    pub(crate) fn revalidate(&self, origin: &UnixOriginProcess) -> Result<()> {
        verify_host(origin, &self.daemon)
    }

    /// Match the host's startup record to the SDK session and the code-owned
    /// observer entry under the daemon's vendor root. These selectors do not
    /// attest loaded bytes or authorize a pane, project, or requesting client.
    pub(crate) fn revalidate_session(
        &self,
        origin: &UnixOriginProcess,
        session: &str,
    ) -> Result<()> {
        self.revalidate(origin)?;
        let writer = origin.reobserve().map_err(|_| unreadable())?;
        let environment = process_environment_for_pid(writer.process_id).ok_or_else(unreadable)?;
        let mut sessions = environment
            .iter()
            .filter(|entry| entry.key == b"SESSION_ID");
        if !sessions
            .next()
            .is_some_and(|entry| entry.value.as_slice() == session.as_bytes())
            || sessions.next().is_some()
        {
            return Err(MezError::forbidden(
                "Copilot extension session does not match",
            ));
        }
        let daemon_env =
            process_environment_for_pid(self.daemon.identity.process_id).ok_or_else(unreadable)?;
        let startup_path = |key: &[u8]| -> Result<Option<PathBuf>> {
            let mut values = daemon_env.iter().filter(|entry| entry.key == key);
            let first = values.next();
            if values.next().is_some() {
                return Err(unreadable());
            }
            first
                .map(|entry| {
                    let path = PathBuf::from(OsString::from_vec(entry.value.to_vec()));
                    path.is_absolute().then_some(path).ok_or_else(unreadable)
                })
                .transpose()
        };
        let vendor = match startup_path(b"COPILOT_HOME")? {
            Some(path) => path,
            None => startup_path(b"HOME")?
                .ok_or_else(unreadable)?
                .join(".copilot"),
        };
        let entry = vendor.join("extensions/mezzanine/extension.mjs");
        let mut extensions = environment
            .iter()
            .filter(|item| item.key == b"EXTENSION_PATH");
        if !extensions
            .next()
            .is_some_and(|item| item.value.as_slice() == entry.as_os_str().as_encoded_bytes())
            || extensions.next().is_some()
        {
            return Err(MezError::forbidden("Copilot observer entry does not match"));
        }
        self.revalidate(origin)
    }
}

fn verify_host(origin: &UnixOriginProcess, daemon: &UnixParentProcess) -> Result<()> {
    let writer = origin.reobserve().map_err(|_| unreadable())?;
    let parent = daemon.reobserve().map_err(|_| unreadable())?;
    if !origin.writer_confirmed() || !verify_managed_extension_host(&writer, &parent) {
        return Err(MezError::forbidden("Copilot extension host not qualified"));
    }
    Ok(())
}

fn unreadable() -> MezError {
    MezError::invalid_state("Copilot extension native evidence unavailable")
}
