//! Config Paths implementation.
//!
//! This module owns the config paths boundary for Mezzanine. It keeps related
//! state transitions and helper routines localized so neighboring modules
//! interact through typed APIs instead of duplicating subsystem details.

use super::{
    ConfigDiagnostic, ConfigFormat, ConfigMutation, ConfigMutationOperation, ConfigMutationValue,
    ConfigScope, MezError, OpenOptions, PRIMARY_CONFIG_FILENAMES, Path, PathBuf, Result, Write,
    env, fs, initial_config_toml, plan_config_mutations, provider_default_config_toml,
};
use std::io::ErrorKind;
use std::time::{SystemTime, UNIX_EPOCH};
#[cfg(test)]
use tokio::io::AsyncWriteExt;

// Config path discovery and private file/directory helpers.

/// Carries Config Paths state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
pub struct ConfigPaths {
    /// Stores the root value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) root: PathBuf,
}

impl ConfigPaths {
    /// Runs the from process env operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn from_process_env() -> Result<Self> {
        let home = env::var_os("HOME").ok_or_else(|| {
            MezError::config("HOME is not set; cannot locate ~/.config/mezzanine")
        })?;
        Ok(Self::from_home(PathBuf::from(home)))
    }

    /// Runs the from home operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn from_home(home: PathBuf) -> Self {
        Self {
            root: home.join(".config").join("mezzanine"),
        }
    }

    /// Runs the from root operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn from_root(root: PathBuf) -> Self {
        Self { root }
    }

    /// Runs the root operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Runs the default primary file operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn default_primary_file(&self) -> PathBuf {
        self.root.join("config.toml")
    }

    /// Runs the supported primary files operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn supported_primary_files(&self) -> Vec<PathBuf> {
        PRIMARY_CONFIG_FILENAMES
            .iter()
            .map(|file_name| self.root.join(file_name))
            .collect()
    }

    /// Runs the select primary file operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn select_primary_file(&self) -> Result<Option<PathBuf>> {
        let existing = self
            .supported_primary_files()
            .into_iter()
            .filter(|path| path.is_file())
            .collect::<Vec<_>>();

        match existing.len() {
            0 => Ok(None),
            1 => Ok(existing.into_iter().next()),
            _ => Err(MezError::config(format!(
                "multiple primary config files found in {}",
                self.root.display()
            ))),
        }
    }

    /// Runs the select primary file async operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub async fn select_primary_file_async(&self) -> Result<Option<PathBuf>> {
        let mut existing = Vec::new();
        for path in self.supported_primary_files() {
            if tokio::fs::metadata(&path)
                .await
                .map(|metadata| metadata.is_file())
                .unwrap_or(false)
            {
                existing.push(path);
            }
        }

        match existing.len() {
            0 => Ok(None),
            1 => Ok(existing.into_iter().next()),
            _ => Err(MezError::config(format!(
                "multiple primary config files found in {}",
                self.root.display()
            ))),
        }
    }

    /// Runs the ensure default config operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn ensure_default_config(&self) -> Result<PathBuf> {
        self.ensure_config_directories()?;

        if let Some(path) = self.select_primary_file()? {
            return Ok(path);
        }

        let path = self.default_primary_file();
        let _lock = acquire_config_publication_lock(&path, std::time::Duration::from_secs(1))?;
        if let Some(selected) = self.select_primary_file()? {
            return Ok(selected);
        }
        match Self::write_new_default_config(&path) {
            Ok(()) => Ok(path),
            Err(error) if error.io_kind() == Some(ErrorKind::AlreadyExists) => {
                self.select_primary_file()?.ok_or_else(|| {
                    MezError::config("default config was created concurrently but is unavailable")
                })
            }
            Err(error) => Err(error),
        }
    }

    /// Ensure only the previously selected primary file. Concurrent creation
    /// is not authority to look up and adopt another destination.
    pub(crate) fn ensure_selected_primary_config(&self, expected: &Path) -> Result<()> {
        let selected = self.select_primary_file()?;
        if selected.as_deref().is_some_and(|path| path == expected) {
            return Ok(());
        }
        if selected.is_some() || expected != self.default_primary_file() {
            return Err(MezError::conflict(
                "approved primary config destination changed",
            ));
        }
        self.ensure_config_directories()?;
        let _lock = lock_config_publication(expected)?;
        if self.select_primary_file()?.is_some() {
            return Err(MezError::conflict(
                "approved primary config destination changed",
            ));
        }
        Self::write_new_default_config(expected)
    }

    fn ensure_config_directories(&self) -> Result<()> {
        ensure_private_dir(&self.root)?;
        ensure_private_dir(
            &self
                .root
                .join(crate::integrations::macros::MACROS_DIRECTORY_NAME),
        )
    }

    /// Publish a complete private default without replacing an existing leaf,
    /// even if a non-cooperating writer creates it after the selection check.
    fn write_new_default_config(path: &Path) -> Result<()> {
        publish_new_private_config_file(path, &initial_config_toml()?)
    }

    /// Runs the ensure default config async operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub async fn ensure_default_config_async(&self) -> Result<PathBuf> {
        ensure_private_dir_async(&self.root).await?;
        ensure_private_dir_async(
            &self
                .root
                .join(crate::integrations::macros::MACROS_DIRECTORY_NAME),
        )
        .await?;

        if let Some(path) = self.select_primary_file_async().await? {
            return Ok(path);
        }

        let path = self.default_primary_file();
        let mut file = match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .await
        {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                return self.select_primary_file_async().await?.ok_or_else(|| {
                    MezError::config("default config was created concurrently but is unavailable")
                });
            }
            Err(error) => return Err(error.into()),
        };
        let default_config = initial_config_toml()?;
        file.write_all(default_config.as_bytes()).await?;
        set_private_file_permissions_async(&path).await?;
        Ok(path)
    }

    /// Materializes defaults for an authenticated built-in provider.
    ///
    /// Existing provider configuration is user-authored and therefore remains
    /// authoritative. Missing provider model records and fields are filled
    /// without replacing explicit values. Generated defaults are TOML-only
    /// because primary JSON and YAML files are explicit user configurations
    /// rather than files created by Mez's default-config path.
    pub fn materialize_authenticated_provider_defaults(&self, provider: &str) -> Result<()> {
        let Some(defaults) = provider_default_config_toml(provider)? else {
            return Ok(());
        };
        let path = self.ensure_default_config()?;
        if ConfigFormat::from_path(&path)? != ConfigFormat::Toml {
            return Ok(());
        }
        let text = fs::read_to_string(&path)?;
        let mut document = text
            .parse::<toml_edit::DocumentMut>()
            .map_err(|error| MezError::config(format!("invalid TOML config: {error}")))?;
        let has_configured_providers = document
            .as_table()
            .get("providers")
            .and_then(toml_edit::Item::as_table)
            .is_some_and(|providers| !providers.is_empty());
        let (default_profile, auto_sizing_profiles) = match provider {
            "openai" => (
                "default",
                [
                    "auto-size-router",
                    "auto-size-small",
                    "auto-size-medium",
                    "auto-size-large",
                ],
            ),
            "anthropic" => (
                "anthropic-fast",
                [
                    "anthropic-fast",
                    "anthropic-fast",
                    "anthropic-default",
                    "anthropic-default",
                ],
            ),
            "deepseek" => (
                "deepseek-fast",
                [
                    "deepseek-fast",
                    "deepseek-fast",
                    "deepseek-default",
                    "deepseek-default",
                ],
            ),
            _ => return Ok(()),
        };
        let mutations = if !has_configured_providers {
            vec![
                config_string_mutation("agents.default_provider", provider),
                config_string_mutation("agents.default_model_profile", default_profile),
                config_string_mutation(
                    "agents.auto_sizing.router_model_profile",
                    auto_sizing_profiles[0],
                ),
                config_string_mutation(
                    "agents.auto_sizing.small_model_profile",
                    auto_sizing_profiles[1],
                ),
                config_string_mutation(
                    "agents.auto_sizing.medium_model_profile",
                    auto_sizing_profiles[2],
                ),
                config_string_mutation(
                    "agents.auto_sizing.large_model_profile",
                    auto_sizing_profiles[3],
                ),
            ]
        } else {
            Vec::new()
        };
        let plan =
            plan_config_mutations(ConfigFormat::Toml, &text, ConfigScope::Primary, mutations)?;
        document = plan
            .text
            .parse::<toml_edit::DocumentMut>()
            .map_err(|error| MezError::config(format!("invalid TOML config: {error}")))?;
        let defaults = defaults
            .parse::<toml_edit::DocumentMut>()
            .map_err(|error| MezError::config(format!("invalid built-in TOML config: {error}")))?;
        merge_authenticated_provider_defaults(&mut document, &defaults, provider)?;
        super::validation::persist_config_text_from_preimage(
            &path,
            ConfigScope::Primary,
            &document.to_string(),
            Some(&text),
        )
    }
}

/// Merges one authenticated provider catalog without replacing user-authored values.
fn merge_authenticated_provider_defaults(
    target: &mut toml_edit::DocumentMut,
    defaults: &toml_edit::DocumentMut,
    provider: &str,
) -> Result<()> {
    merge_missing_named_table(target, defaults, "providers", provider, true)?;
    for section in ["model_profiles", "model_presets"] {
        let Some(default_table) = defaults
            .as_table()
            .get(section)
            .and_then(toml_edit::Item::as_table)
        else {
            continue;
        };
        for (name, _) in default_table {
            merge_missing_named_table(target, defaults, section, name, false)?;
        }
    }
    Ok(())
}

/// Copies one named table, recursively filling missing provider fields when requested.
fn merge_missing_named_table(
    target: &mut toml_edit::DocumentMut,
    defaults: &toml_edit::DocumentMut,
    section: &str,
    name: &str,
    recursive: bool,
) -> Result<()> {
    let Some(default_item) = defaults
        .as_table()
        .get(section)
        .and_then(toml_edit::Item::as_table)
        .and_then(|table| table.get(name))
        .cloned()
    else {
        return Ok(());
    };
    let section_table = target
        .as_table_mut()
        .entry(section)
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_mut()
        .ok_or_else(|| MezError::config(format!("{section} must be a table")))?;
    let Some(existing) = section_table.get_mut(name) else {
        section_table.insert(name, default_item);
        return Ok(());
    };
    if recursive {
        let existing = existing
            .as_table_mut()
            .ok_or_else(|| MezError::config(format!("{section}.{name} must be a table")))?;
        let defaults = default_item.as_table().ok_or_else(|| {
            MezError::config(format!("built-in {section}.{name} must be a table"))
        })?;
        merge_missing_toml_items(existing, defaults);
    }
    Ok(())
}

/// Recursively copies missing TOML items while preserving every existing scalar.
fn merge_missing_toml_items(target: &mut toml_edit::Table, defaults: &toml_edit::Table) {
    for (key, default_item) in defaults {
        match target.get_mut(key) {
            Some(existing) => {
                if let (Some(existing), Some(defaults)) =
                    (existing.as_table_mut(), default_item.as_table())
                {
                    merge_missing_toml_items(existing, defaults);
                }
            }
            None => {
                target.insert(key, default_item.clone());
            }
        }
    }
}

/// Builds one provider-default scalar mutation.
fn config_string_mutation(path: &str, value: &str) -> ConfigMutation {
    ConfigMutation {
        path: path.to_string(),
        operation: ConfigMutationOperation::Set(ConfigMutationValue::String(value.to_string())),
    }
}

/// Runs the ensure private dir operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn ensure_private_dir(path: &Path) -> Result<()> {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if metadata.file_type().is_symlink() {
            return Err(MezError::config(format!(
                "config directory {} must not be a symlink",
                path.display()
            )));
        }
        if !metadata.is_dir() {
            return Err(MezError::config(format!(
                "config path {} exists but is not a directory",
                path.display()
            )));
        }
    } else {
        fs::create_dir_all(path)?;
    }

    set_private_dir_permissions(path)?;
    Ok(())
}

/// Runs the ensure private dir async operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
#[cfg(test)]
pub(super) async fn ensure_private_dir_async(path: &Path) -> Result<()> {
    if let Ok(metadata) = tokio::fs::symlink_metadata(path).await {
        if metadata.file_type().is_symlink() {
            return Err(MezError::config(format!(
                "config directory {} must not be a symlink",
                path.display()
            )));
        }
        if !metadata.is_dir() {
            return Err(MezError::config(format!(
                "config path {} exists but is not a directory",
                path.display()
            )));
        }
    } else {
        tokio::fs::create_dir_all(path).await?;
    }

    set_private_dir_permissions_async(path).await?;
    Ok(())
}

/// Runs the set private dir permissions operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn set_private_dir_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = fs::Permissions::from_mode(0o700);
        fs::set_permissions(path, permissions)?;
    }

    #[cfg(not(unix))]
    {
        let _ = path;
    }

    Ok(())
}

/// Runs the set private dir permissions async operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
#[cfg(test)]
pub(super) async fn set_private_dir_permissions_async(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = std::fs::Permissions::from_mode(0o700);
        tokio::fs::set_permissions(path, permissions).await?;
    }

    #[cfg(not(unix))]
    {
        let _ = path;
    }

    Ok(())
}

/// Runs the set private file permissions operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn set_private_file_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = fs::Permissions::from_mode(0o600);
        fs::set_permissions(path, permissions)?;
    }

    #[cfg(not(unix))]
    {
        let _ = path;
    }

    Ok(())
}

/// Runs the set private file permissions async operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
#[cfg(test)]
pub(super) async fn set_private_file_permissions_async(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = std::fs::Permissions::from_mode(0o600);
        tokio::fs::set_permissions(path, permissions).await?;
    }

    #[cfg(not(unix))]
    {
        let _ = path;
    }

    Ok(())
}

/// Serializes cooperating writers around the preimage check and replacement.
/// `Some(None)` is an explicit expectation that the destination is absent.
pub(crate) fn publish_private_config_file(
    path: &Path,
    expected: Option<Option<&str>>,
    text: Option<&str>,
) -> Result<()> {
    let _lock = lock_config_publication(path)?;
    if let Ok(metadata) = fs::symlink_metadata(path)
        && metadata.file_type().is_symlink()
    {
        return Err(MezError::config(format!(
            "config file {} must not be a symlink",
            path.display()
        )));
    }

    if let Some(expected) = expected {
        check_config_publication_preimage(path, expected)?;
    }

    if let Some(text) = text {
        if expected == Some(None)
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| PRIMARY_CONFIG_FILENAMES.contains(&name))
        {
            return publish_first_primary_config_locked(path, text);
        }
        write_private_config_file_atomic(path, text)
    } else {
        fs::remove_file(path)?;
        sync_parent_directory(path);
        Ok(())
    }
}

/// Atomically replaces a private config file with validated text.
///
/// # Parameters
/// - `path`: Destination config file.
/// - `text`: Complete file contents to persist.
fn write_private_config_file_atomic(path: &Path, text: &str) -> Result<()> {
    let temp_path = private_config_temp_path(path);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)?;
    let write_result = (|| -> Result<()> {
        file.write_all(text.as_bytes())?;
        file.flush()?;
        file.sync_all()?;
        set_private_file_permissions(&temp_path)?;
        fs::rename(&temp_path, path)?;
        set_private_file_permissions(path)?;
        sync_parent_directory(path);
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    write_result
}

/// Runs the write private config file async operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
#[cfg(test)]
pub(super) async fn write_private_config_file_async(path: &Path, text: &str) -> Result<()> {
    if let Ok(metadata) = tokio::fs::symlink_metadata(path).await
        && metadata.file_type().is_symlink()
    {
        return Err(MezError::config(format!(
            "config file {} must not be a symlink",
            path.display()
        )));
    }

    if let Some(parent) = path.parent() {
        ensure_private_dir_async(parent).await?;
    }

    write_private_config_file_atomic_async(path, text).await
}

/// Atomically replaces a private config file with validated text asynchronously.
///
/// # Parameters
/// - `path`: Destination config file.
/// - `text`: Complete file contents to persist.
#[cfg(test)]
async fn write_private_config_file_atomic_async(path: &Path, text: &str) -> Result<()> {
    let temp_path = private_config_temp_path(path);
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .await?;
    let write_result = async {
        file.write_all(text.as_bytes()).await?;
        file.flush().await?;
        file.sync_all().await?;
        set_private_file_permissions_async(&temp_path).await?;
        tokio::fs::rename(&temp_path, path).await?;
        set_private_file_permissions_async(path).await?;
        sync_parent_directory_async(path).await;
        Ok(())
    }
    .await;
    if write_result.is_err() {
        let _ = tokio::fs::remove_file(&temp_path).await;
    }
    write_result
}

/// Builds a sibling temporary path used for atomic config replacement.
///
/// # Parameters
/// - `path`: Destination config file.
fn private_config_temp_path(path: &Path) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("config");
    path.with_file_name(format!(
        ".{file_name}.mez-tmp-{}-{nonce}",
        std::process::id()
    ))
}

/// Best-effort directory fsync for atomic rename durability.
///
/// # Parameters
/// - `path`: File whose parent directory should be synchronized.
fn sync_parent_directory(path: &Path) {
    if let Some(parent) = path.parent()
        && let Ok(directory) = fs::File::open(parent)
    {
        let _ = directory.sync_all();
    }
}

/// Best-effort async directory fsync for atomic rename durability.
///
/// # Parameters
/// - `path`: File whose parent directory should be synchronized.
#[cfg(test)]
async fn sync_parent_directory_async(path: &Path) {
    if let Some(parent) = path.parent()
        && let Ok(directory) = tokio::fs::File::open(parent).await
    {
        let _ = directory.sync_all().await;
    }
}

/// Publishes a validated search edit only over the observed bytes or absence.
/// The lock serializes cooperating writers, not arbitrary external file edits.
pub(crate) fn write_search_config_file(
    path: &Path,
    expected: Option<&str>,
    text: &str,
) -> Result<()> {
    let _lock = lock_config_publication(path)?;
    check_config_publication_preimage(path, expected)?;
    if expected.is_some() {
        return write_private_config_file_atomic(path, text);
    }
    publish_first_primary_config_locked(path, text)
}

/// Reselects under the publication lock before installing a new primary.
fn publish_first_primary_config_locked(path: &Path, text: &str) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| MezError::config("config path has no parent"))?;
    if ConfigPaths::from_root(parent.to_path_buf())
        .select_primary_file()?
        .is_some()
    {
        return Err(MezError::conflict(
            "primary config selection changed before creation",
        ));
    }
    publish_new_private_config_file(path, text)
}

/// Publishes complete bytes under a new name without overwriting a newcomer.
fn publish_new_private_config_file(path: &Path, text: &str) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    let temp_path = private_config_temp_path(path);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp_path)?;
    let publish = (|| -> Result<()> {
        file.write_all(text.as_bytes())?;
        set_private_file_permissions(&temp_path)?;
        file.sync_all()?;
        fs::hard_link(&temp_path, path)?;
        Ok(())
    })();
    let cleanup = fs::remove_file(&temp_path);
    if publish.is_ok() {
        sync_parent_directory(path);
    }
    publish?;
    cleanup?;
    Ok(())
}

fn lock_config_publication(path: &Path) -> Result<fs::File> {
    acquire_config_publication_lock(path, std::time::Duration::ZERO)
}

/// Startup may wait for another creator to publish; mutation callers instead
/// refuse contention so an approved operation is not silently retried.
fn acquire_config_publication_lock(path: &Path, wait: std::time::Duration) -> Result<fs::File> {
    use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};
    use std::os::unix::fs::MetadataExt;

    let parent = path
        .parent()
        .ok_or_else(|| MezError::config("config path has no parent"))?;
    ensure_private_dir(parent)?;
    let lock = open(
        parent.join(".mez-config-write.lock"),
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(std::io::Error::from)?;
    let lock = fs::File::from(lock);
    let metadata = lock.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != crate::runtime::current_effective_uid()
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
    {
        return Err(MezError::config(
            "config publication lock is not a private regular file",
        ));
    }
    let start = std::time::Instant::now();
    loop {
        match flock(&lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(lock),
            Err(error) if error == rustix::io::Errno::WOULDBLOCK => {
                let remaining = wait.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    return Err(MezError::conflict(
                        "another configuration write is publishing",
                    ));
                }
                std::thread::sleep(remaining.min(std::time::Duration::from_millis(5)));
            }
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
    }
}

fn check_config_publication_preimage(path: &Path, expected: Option<&str>) -> Result<()> {
    use rustix::fs::{Mode, OFlags, open};
    use std::io::Read;

    let matches = match open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => {
            let file = fs::File::from(fd);
            if let Some(expected) = expected.filter(|_| file.metadata().is_ok_and(|m| m.is_file()))
            {
                let mut bytes = Vec::new();
                file.take(expected.len() as u64 + 1)
                    .read_to_end(&mut bytes)?;
                bytes == expected.as_bytes()
            } else {
                false
            }
        }
        Err(error) if error == rustix::io::Errno::NOENT => expected.is_none(),
        Err(error) => return Err(std::io::Error::from(error).into()),
    };
    if !matches {
        return Err(MezError::conflict(
            "configuration changed on disk; reload before retrying",
        ));
    }
    Ok(())
}

/// Runs the format diagnostics operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn format_diagnostics(diagnostics: &[ConfigDiagnostic]) -> String {
    mez_config::document::format_diagnostics(diagnostics)
}

#[cfg(test)]
mod search_publication_tests {
    use super::*;

    /// Both entry points must respect the primary publication lock. Once a
    /// different format is selected, an earlier approved TOML destination
    /// cannot replace it or create a competing primary.
    #[test]
    fn first_creation_rechecks_primary_selection_under_publication_lock() {
        let root = std::env::temp_dir().join(format!(
            "mez-config-first-publication-{:032x}",
            rand::random::<u128>()
        ));
        fs::create_dir(&root).unwrap();
        let paths = ConfigPaths::from_root(root.clone());
        let toml = paths.default_primary_file();
        let yaml = root.join("config.yaml");
        let held = lock_config_publication(&toml).unwrap();
        assert_eq!(
            paths
                .ensure_selected_primary_config(&toml)
                .unwrap_err()
                .kind(),
            crate::error::MezErrorKind::Conflict
        );
        let (done, result) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| done.send(paths.ensure_default_config()).unwrap());
            assert!(matches!(
                result.recv_timeout(std::time::Duration::from_millis(25)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ));
            assert!(!toml.exists());
            fs::write(&yaml, "history:\n  lines: 19\n").unwrap();
            drop(held);
        });
        assert_eq!(result.recv().unwrap().unwrap(), yaml);
        assert!(paths.ensure_selected_primary_config(&toml).is_err());
        assert!(!toml.exists());
        assert_eq!(fs::read_to_string(yaml).unwrap(), "history:\n  lines: 19\n");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn search_write_requires_the_observed_bytes_or_absence() {
        let root = std::env::temp_dir().join(format!(
            "mez-config-preimage-{:032x}",
            rand::random::<u128>()
        ));
        fs::create_dir(&root).unwrap();
        let path = root.join("config.toml");
        assert!(write_search_config_file(&path, Some("old"), "new").is_err());
        assert!(!path.exists());
        let sibling = root.join("config.yaml");
        fs::write(&sibling, "history:\n  lines: 19\n").unwrap();
        assert!(write_search_config_file(&path, None, "new").is_err());
        assert!(publish_private_config_file(&path, Some(None), Some("new")).is_err());
        assert!(!path.exists());
        assert_eq!(
            fs::read_to_string(&sibling).unwrap(),
            "history:\n  lines: 19\n"
        );
        fs::remove_file(sibling).unwrap();
        write_search_config_file(&path, None, "original").unwrap();
        assert!(write_search_config_file(&path, None, "new").is_err());
        assert!(write_search_config_file(&path, Some("origina"), "new").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        write_search_config_file(&path, Some("original"), "new").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        fs::remove_dir_all(root).unwrap();
    }

    /// Neither publisher may enter the preimage-to-rename interval while a
    /// cooperating primary writer owns it. Dropping the lock permits a fresh
    /// checked write, not publication over stale bytes.
    #[test]
    fn search_and_generic_publishers_share_primary_write_exclusion() {
        let root = std::env::temp_dir().join(format!(
            "mez-config-exclusion-{:032x}",
            rand::random::<u128>()
        ));
        fs::create_dir(&root).unwrap();
        let path = root.join("config.toml");
        write_search_config_file(&path, None, "original").unwrap();

        let held = lock_config_publication(&path).unwrap();
        for outcome in [
            write_search_config_file(&path, Some("original"), "search"),
            publish_private_config_file(&path, Some(Some("original")), Some("generic")),
        ] {
            assert_eq!(
                outcome.unwrap_err().kind(),
                crate::error::MezErrorKind::Conflict
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        }
        drop(held);

        publish_private_config_file(&path, Some(Some("original")), Some("generic")).unwrap();
        assert!(write_search_config_file(&path, Some("original"), "search").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "generic");
        write_search_config_file(&path, Some("generic"), "search").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "search");
        fs::remove_dir_all(root).unwrap();
    }
}
