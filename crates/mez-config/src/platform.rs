//! Platform facts supplied by the product for first-run defaults.
//!
//! Probing the host belongs to the product; this leaf only consumes the
//! resulting names.

/// Sandbox and approval names selected for first-run defaults.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConfigPlatformDefaults {
    sandbox_name: &'static str,
    approval_policy_name: &'static str,
}

impl ConfigPlatformDefaults {
    /// Builds the facts the product probed for this host.
    pub const fn new(sandbox_name: &'static str, approval_policy_name: &'static str) -> Self {
        Self {
            sandbox_name,
            approval_policy_name,
        }
    }

    /// Returns the sandbox selected for omitted or newly generated settings.
    pub const fn default_sandbox_name(self) -> &'static str {
        self.sandbox_name
    }

    /// Returns the approval policy paired with the selected default sandbox.
    pub const fn default_approval_policy_name(self) -> &'static str {
        self.approval_policy_name
    }
}
