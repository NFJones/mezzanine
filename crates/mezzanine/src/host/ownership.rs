//! Product selection and lifetime custody of persistent-host state ownership.

use std::path::Path;

use mez_host_platform::ownership::{
    HostOwnershipGuard as StateRootGuard, OwnershipError, ensure_private_directory,
};

use crate::error::{MezError, Result};
use crate::storage::lease::default_host_state_directory;

/// Keeps the selected host-state lock alive until product supervision stops.
#[derive(Debug)]
pub(crate) struct HostOwnershipGuard(StateRootGuard);

impl HostOwnershipGuard {
    pub(crate) fn acquire(config_root: &Path, owner_uid: u32) -> Result<Self> {
        ensure_private_directory(config_root, owner_uid).map_err(ownership_error)?;
        StateRootGuard::acquire(&default_host_state_directory(config_root), owner_uid)
            .map(Self)
            .map_err(ownership_error)
    }

    pub(crate) fn validate_config_root(&self, config_root: &Path) -> Result<()> {
        if self.0.state_root() != default_host_state_directory(config_root) {
            return Err(MezError::invalid_args(
                "persistent host ownership guard does not match the configured durable state root",
            ));
        }
        Ok(())
    }
}

fn ownership_error(error: OwnershipError) -> MezError {
    match error {
        OwnershipError::NotPrivate(message) => MezError::forbidden(message),
        OwnershipError::AlreadyOwned => {
            MezError::conflict("another persistent host already owns this durable host state")
        }
        OwnershipError::Io(error) => error.into(),
    }
}
