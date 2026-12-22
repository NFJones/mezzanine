//! Local primary search configuration. Reads inspect only validated declarations
//! and credential metadata; writes publish configuration, not execution authority.

use std::{fs, io::Write};

use mez_config::search::{
    BUILTIN_SEARCH_PROFILE, SearchCredentialRef, SearchOptions, SearchProfile, SearchRegistry,
    is_search_name,
};
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::{CliOutputFormat, serialize_json, write_json_or_plain};
use crate::config::{
    ConfigFormat, ConfigPaths, ConfigScope, format_diagnostics, initial_config_toml,
    migrate_config_text, validate_config_text_with_document, write_search_config_file,
};
use crate::error::{MezError, Result};
use crate::security::{
    audit::{AuditActor, AuditRecord},
    auth::search::{SearchAuthStore, SearchProvider},
};

#[derive(Debug, Clone, clap::Args)]
pub(super) struct ConfigSearchCliArgs {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Clone, clap::Subcommand)]
enum Command {
    /// List profiles and local-only credential state.
    List,
    /// Show one profile, or the selected profile when omitted.
    Show { name: Option<String> },
    /// Add a new profile without selecting it.
    Add(ProfileArgs),
    /// Replace one profile definition; omitted settings use backend defaults.
    Update(ProfileArgs),
    /// Remove an unselected profile without changing credentials.
    Remove { name: String },
    /// Select an existing profile without enabling paid execution.
    Use { name: String },
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum Backend {
    Duckduckgo,
    Brave,
    Tavily,
    Exa,
    Serpapi,
}

impl From<Backend> for SearchOptions {
    fn from(value: Backend) -> Self {
        match value {
            Backend::Duckduckgo => Self::DuckDuckGo,
            Backend::Brave => Self::BraveWeb,
            Backend::Tavily => Self::TavilyBasic,
            Backend::Exa => Self::ExaNeural,
            Backend::Serpapi => Self::SerpApiGoogle,
        }
    }
}

#[derive(Debug, Clone, clap::Args)]
struct ProfileArgs {
    name: String,
    #[arg(long, value_enum)]
    backend: Backend,
    /// A non-secret search-auth:NAME or env:VARIABLE reference.
    #[arg(long)]
    credential_ref: Option<String>,
    #[arg(long)]
    max_results: Option<u64>,
    #[arg(long)]
    transport_bytes: Option<u64>,
    #[arg(long)]
    normalized_bytes: Option<u64>,
    #[arg(long)]
    timeout_ms: Option<u64>,
}

impl ProfileArgs {
    fn definition(&self) -> Result<Value> {
        let mut fields = Map::from_iter([(
            "backend".into(),
            SearchOptions::from(self.backend).backend_name().into(),
        )]);
        if let Some(reference) = &self.credential_ref {
            SearchCredentialRef::parse(reference)?;
            fields.insert("credential_ref".into(), reference.clone().into());
        }
        for (key, value) in [
            ("max_results", self.max_results),
            ("transport_bytes", self.transport_bytes),
            ("normalized_bytes", self.normalized_bytes),
            ("timeout_ms", self.timeout_ms),
        ] {
            if let Some(value) = value {
                fields.insert(key.into(), value.into());
            }
        }
        Ok(Value::Object(fields))
    }
}

impl ConfigSearchCliArgs {
    pub(super) fn is_read_only(&self) -> bool {
        matches!(self.command, Command::List | Command::Show { .. })
    }
}

#[derive(Serialize)]
struct ProfileView<'a> {
    name: &'a str,
    selected: bool,
    backend: &'static str,
    mode: &'static str,
    backend_option: Option<(&'static str, &'static str)>,
    max_results: usize,
    transport_bytes: usize,
    normalized_bytes: usize,
    timeout_ms: u64,
    credential_state: &'static str,
    remotely_verified: bool,
    executable: bool,
}

pub(super) fn run_config_search<W: Write>(
    args: &ConfigSearchCliArgs,
    paths: &ConfigPaths,
    output: CliOutputFormat,
    stdout: &mut W,
) -> Result<()> {
    let (path, original) = match paths.select_primary_file()? {
        Some(path) => {
            let text = fs::read_to_string(&path)?;
            (path, Some(text))
        }
        None => (paths.default_primary_file(), None),
    };
    let format = ConfigFormat::from_path(&path)?;
    // Validation uses the current schema. Keep migration in memory unless an
    // actual, validated edit is subsequently published.
    let text = match &original {
        Some(original) => migrate_config_text(format, original)?.text,
        None => initial_config_toml()?,
    };
    let (validation, document) =
        validate_config_text_with_document(format, &text, ConfigScope::Primary);
    if !validation.valid {
        return Err(MezError::config(
            "primary configuration is invalid; run mez config validate",
        ));
    }
    let root =
        document.ok_or_else(|| MezError::config("missing primary configuration document"))??;
    let registry = SearchRegistry::from_document(&root)?;

    if args.is_read_only() {
        let store = SearchAuthStore::new(paths.root().to_path_buf());
        let mut views = registry
            .profiles()
            .iter()
            .map(|(name, profile)| ProfileView {
                name,
                selected: name == registry.selected_name(),
                backend: profile.options.backend_name(),
                mode: "web",
                backend_option: profile.options.setting(),
                max_results: profile.limits.results(),
                transport_bytes: profile.limits.transport_bytes(),
                normalized_bytes: profile.limits.normalized_bytes(),
                timeout_ms: profile.limits.deadline_ms(),
                credential_state: credential_state(
                    &store,
                    profile.credential_ref.as_ref(),
                    profile.options,
                ),
                remotely_verified: false,
                executable: name == BUILTIN_SEARCH_PROFILE,
            });
        let serialized = if let Command::Show { name } = &args.command {
            let name = name.as_deref().unwrap_or(registry.selected_name());
            let view = views
                .find(|view| view.name == name)
                .ok_or_else(|| MezError::invalid_args("search profile does not exist"))?;
            serialize_json(&view)?
        } else {
            serialize_json(&views.collect::<Vec<_>>())?
        };
        return write_json_or_plain(stdout, output, &serialized);
    }

    let (verb, name, definition) = match &args.command {
        Command::Add(profile) => ("add", &profile.name, Some(profile.definition()?)),
        Command::Update(profile) => ("update", &profile.name, Some(profile.definition()?)),
        Command::Remove { name } => ("remove", name, None),
        Command::Use { name } => ("use", name, None),
        _ => return Err(MezError::invalid_state("not a search configuration write")),
    };
    if !is_search_name(name) {
        return Err(MezError::invalid_args("invalid search profile name"));
    }
    if name == BUILTIN_SEARCH_PROFILE && verb != "use" {
        return Err(MezError::conflict(
            "cannot change the built-in search profile",
        ));
    }
    if verb == "remove" && name == registry.selected_name() {
        return Err(MezError::conflict(
            "select a replacement before removing the current profile",
        ));
    }
    let exists = registry.profiles().contains_key(name);
    if exists && verb == "add" {
        return Err(MezError::conflict("search profile already exists"));
    }
    if !exists && verb != "add" {
        return Err(MezError::invalid_args("search profile does not exist"));
    }
    let unchanged = match (verb, &definition) {
        ("use", _) => name == registry.selected_name(),
        ("update", Some(definition)) => {
            let profile = SearchProfile::from_definition(definition)?;
            registry.profiles().get(name) == Some(&profile)
        }
        _ => false,
    };
    let proposed = if unchanged {
        text.clone()
    } else {
        edit_document(format, &text, &root, verb, name, definition)?
    };
    let changed = proposed != text;
    if changed {
        let (candidate, _) =
            validate_config_text_with_document(format, &proposed, ConfigScope::Primary);
        if !candidate.valid {
            return Err(MezError::config(format_diagnostics(&candidate.diagnostics)));
        }
        let mut audit = crate::runtime::runtime_audit_log_from_config(&root, Some(paths.root()))?;
        if let Some(audit) = &audit {
            audit.validate_config_destinations(Some(paths.root()), [&*path])?;
        }
        let mut record = |outcome| -> Result<()> {
            if let Some(audit) = &mut audit {
                audit.append(AuditRecord::config_change(
                    "local-cli",
                    AuditActor {
                        kind: "user".into(),
                        id: "local-cli".into(),
                    },
                    "user",
                    "search",
                    verb,
                    outcome,
                ))?;
            }
            Ok(())
        };
        record("started")?;
        if let Err(error) = write_search_config_file(&path, original.as_deref(), &proposed) {
            let _ = record("failed");
            return Err(error);
        }
        record("succeeded").map_err(|_| {
            MezError::config("search configuration was written; completion audit failed")
        })?;
    }
    write_json_or_plain(
        stdout,
        output,
        &serialize_json(&json!({"changed": changed, "profile": name}))?,
    )
}

fn credential_state(
    store: &SearchAuthStore,
    reference: Option<&SearchCredentialRef>,
    options: SearchOptions,
) -> &'static str {
    let expected = match options {
        SearchOptions::DuckDuckGo => None,
        SearchOptions::BraveWeb => Some(SearchProvider::Brave),
        SearchOptions::TavilyBasic => Some(SearchProvider::Tavily),
        SearchOptions::ExaNeural => Some(SearchProvider::Exa),
        SearchOptions::SerpApiGoogle => Some(SearchProvider::Serpapi),
    };
    match reference {
        None => "not_required",
        Some(SearchCredentialRef::Environment(_)) => "named_environment_unchecked",
        Some(SearchCredentialRef::Stored(name)) => match store.status(name) {
            Ok(status) if !status.configured => "missing",
            Ok(status) if status.provider != expected => "provider_mismatch",
            Ok(status) => status.presence,
            Err(_) => "store_unavailable",
        },
    }
}

// TOML preserves text outside the edited node. JSON and YAML preserve the
// unrelated structured values through their native serializers.
fn edit_document(
    format: ConfigFormat,
    text: &str,
    root: &Value,
    verb: &str,
    name: &str,
    definition: Option<Value>,
) -> Result<String> {
    if format == ConfigFormat::Toml {
        use toml_edit::{DocumentMut, InlineTable, Item, Table, Value as TomlValue};
        let mut doc: DocumentMut = text
            .parse()
            .map_err(|_| MezError::config("invalid primary TOML"))?;
        let search = doc
            .entry("search")
            .or_insert(Item::Table(Table::new()))
            .as_table_like_mut()
            .ok_or_else(|| MezError::config("search must be a table"))?;
        if verb == "use" {
            search.insert("default_profile", toml_edit::value(name));
        } else {
            if !search.contains_key("profiles") {
                search.insert(
                    "profiles",
                    Item::Value(TomlValue::InlineTable(InlineTable::new())),
                );
            }
            let profiles = search
                .get_mut("profiles")
                .and_then(Item::as_table_like_mut)
                .ok_or_else(|| MezError::config("search profiles must be a table"))?;
            if let Some(Value::Object(definition)) = definition {
                let mut profile = InlineTable::new();
                for (key, value) in definition {
                    let item = match value {
                        Value::String(s) => TomlValue::from(s),
                        Value::Number(n) => TomlValue::from(n.as_i64().ok_or_else(|| {
                            MezError::config("search profile integer cannot be represented in TOML")
                        })?),
                        _ => return Err(MezError::invalid_state("invalid typed profile field")),
                    };
                    profile.insert(&key, item);
                }
                profiles.insert(name, Item::Value(TomlValue::InlineTable(profile)));
            } else {
                profiles.remove(name);
            }
        }
        return Ok(doc.to_string());
    }
    let mut root = root.clone();
    let search = root
        .as_object_mut()
        .and_then(|r| {
            r.entry("search")
                .or_insert_with(|| json!({}))
                .as_object_mut()
        })
        .ok_or_else(|| MezError::config("search must be an object"))?;
    if verb == "use" {
        search.insert("default_profile".into(), name.into());
    } else {
        let profiles = search
            .entry("profiles")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| MezError::config("search profiles must be an object"))?;
        if let Some(definition) = definition {
            profiles.insert(name.into(), definition);
        } else {
            profiles.remove(name);
        }
    }
    match format {
        ConfigFormat::Json => serde_json::to_string_pretty(&root)
            .map(|text| text + "\n")
            .map_err(|_| MezError::config("could not render search configuration as JSON")),
        ConfigFormat::Yaml => serde_norway::to_string(&root)
            .map_err(|_| MezError::config("could not render search configuration as YAML")),
        ConfigFormat::Toml => unreachable!("TOML is handled above"),
    }
}
