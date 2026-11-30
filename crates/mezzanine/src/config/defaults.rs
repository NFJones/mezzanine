//! Product wrappers over the pure first-run default documents.

pub(crate) type GeneratedConfigPlatform = crate::security::sandbox::SandboxPlatformAvailability;

use mez_config::{ConfigPlatformDefaults, initial_config_toml_for_platform as leaf_initial};
pub use mez_config::{DEFAULT_CONFIG_TOML, DEFAULT_PROJECT_CONFIG_TOML};

/// Returns the initial primary configuration without provider-specific entries.
pub(crate) fn initial_config_toml() -> crate::error::Result<String> {
    initial_config_toml_for_platform(GeneratedConfigPlatform::current())
}

/// Returns the initial primary configuration for one target platform.
pub(crate) fn initial_config_toml_for_platform(
    platform: GeneratedConfigPlatform,
) -> crate::error::Result<String> {
    leaf_initial(ConfigPlatformDefaults::new(
        platform.default_sandbox_name(),
        platform.default_approval_policy_name(),
    ))
    .map_err(crate::error::MezError::from)
}

/// Returns the provider default document for one provider name.
pub(crate) fn provider_default_config_toml(provider: &str) -> crate::error::Result<Option<String>> {
    mez_config::provider_default_config_toml(provider).map_err(crate::error::MezError::from)
}
