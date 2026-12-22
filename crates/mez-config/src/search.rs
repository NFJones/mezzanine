//! Validated primary search declarations. Parsing never reads credentials or
//! grants transport authority, even for an explicitly selected profile.

use std::collections::BTreeMap;

use mez_agent::search::{SearchBackend, SearchLimits};
use serde_json::{Map, Value};

use crate::{MezConfigError, Result};

/// The implicit, reserved credential-free profile.
pub const BUILTIN_SEARCH_PROFILE: &str = "duckduckgo";

/// A non-secret reference with no interpolation or fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchCredentialRef {
    /// A local search-auth identity.
    Stored(String),
    /// Exactly one named primary host environment slot.
    Environment(String),
}

/// Validates bounded ASCII names for profiles and search-auth identities.
pub fn is_search_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    (1..=64).contains(&name.len())
        && bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

impl SearchCredentialRef {
    /// Validates only the reference grammar; never reads a key or echoes input.
    pub fn parse(value: &str) -> Result<Self> {
        if let Some(name) = value.strip_prefix("search-auth:")
            && is_search_name(name)
        {
            return Ok(Self::Stored(name.to_owned()));
        }
        if let Some(name) = value.strip_prefix("env:") {
            let mut bytes = name.bytes();
            if (1..=128).contains(&name.len())
                && bytes
                    .next()
                    .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return Ok(Self::Environment(name.to_owned()));
            }
        }
        Err(MezConfigError::invalid_args(
            "invalid search credential reference",
        ))
    }
}

/// Closed options for the initial bounded, single-exchange web modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchOptions {
    DuckDuckGo,
    BraveWeb,
    TavilyBasic,
    ExaNeural,
    SerpApiGoogle,
}

impl SearchOptions {
    /// The shared backend identity associated with the options.
    pub const fn backend(self) -> SearchBackend {
        match self {
            Self::DuckDuckGo => SearchBackend::DuckDuckGo,
            Self::BraveWeb => SearchBackend::Brave,
            Self::TavilyBasic => SearchBackend::Tavily,
            Self::ExaNeural => SearchBackend::Exa,
            Self::SerpApiGoogle => SearchBackend::SerpApi,
        }
    }

    /// Canonical spelling used by configuration and local status.
    pub const fn backend_name(self) -> &'static str {
        match self {
            Self::DuckDuckGo => "duckduckgo",
            Self::BraveWeb => "brave",
            Self::TavilyBasic => "tavily",
            Self::ExaNeural => "exa",
            Self::SerpApiGoogle => "serpapi",
        }
    }

    /// The single explicitly allowed wire option, if defined.
    pub const fn setting(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::DuckDuckGo => None,
            Self::BraveWeb => Some(("mode", "web")),
            Self::TavilyBasic => Some(("search_depth", "basic")),
            Self::ExaNeural => Some(("search_type", "neural")),
            Self::SerpApiGoogle => Some(("engine", "google")),
        }
    }

    /// A policy ceiling for one exchange, not a claim about vendor maxima.
    pub const fn result_ceiling(self) -> u64 {
        match self {
            Self::DuckDuckGo => 50,
            Self::BraveWeb | Self::TavilyBasic => 20,
            Self::ExaNeural | Self::SerpApiGoogle => 10,
        }
    }
}

/// Validated declared profile. It carries no permission to resolve or use it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchProfile {
    pub options: SearchOptions,
    pub credential_ref: Option<SearchCredentialRef>,
    pub limits: SearchLimits,
}

impl SearchProfile {
    /// Validates and normalizes one profile definition without resolving its credential.
    pub fn from_definition(value: &Value) -> Result<Self> {
        parse_profile(value)
    }
}

/// Prepared search declarations, independent of inference configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchRegistry {
    selected: String,
    profiles: BTreeMap<String, SearchProfile>,
}

impl SearchRegistry {
    /// Parses only the structured `search` section. A missing section or
    /// selector chooses DDG without considering declared profiles or keys.
    pub fn from_document(root: &Value) -> Result<Self> {
        let mut profiles = BTreeMap::from([(
            BUILTIN_SEARCH_PROFILE.to_owned(),
            SearchProfile {
                options: SearchOptions::DuckDuckGo,
                credential_ref: None,
                limits: SearchLimits::legacy_ddg(None),
            },
        )]);
        let mut selected = BUILTIN_SEARCH_PROFILE;
        if let Some(search) = root.get("search") {
            let search = object(search, "search must be an object")?;
            closed(
                search,
                &["default_profile", "profiles"],
                "unknown search field",
            )?;
            if let Some(value) = search.get("default_profile") {
                selected = value
                    .as_str()
                    .filter(|name| is_search_name(name))
                    .ok_or_else(|| config("invalid search default profile name"))?;
            }
            if let Some(values) = search.get("profiles") {
                for (name, value) in object(values, "search profiles must be an object")? {
                    if !is_search_name(name) || name == BUILTIN_SEARCH_PROFILE {
                        return Err(config("invalid or reserved search profile name"));
                    }
                    profiles.insert(name.clone(), SearchProfile::from_definition(value)?);
                }
            }
        }
        if !profiles.contains_key(selected) {
            return Err(config("search default profile does not exist"));
        }
        Ok(Self {
            selected: selected.to_owned(),
            profiles,
        })
    }

    /// Name of the explicit selector or the implicit DuckDuckGo profile.
    pub fn selected_name(&self) -> &str {
        &self.selected
    }

    /// Profiles, including the built-in, in stable name order.
    pub fn profiles(&self) -> &BTreeMap<String, SearchProfile> {
        &self.profiles
    }
}

fn parse_profile(value: &Value) -> Result<SearchProfile> {
    let profile = object(value, "search profile must be an object")?;
    closed(
        profile,
        &[
            "backend",
            "credential_ref",
            "max_results",
            "transport_bytes",
            "normalized_bytes",
            "timeout_ms",
            "options",
        ],
        "unknown search profile field (raw secrets are not allowed)",
    )?;
    let options = match profile.get("backend").and_then(Value::as_str) {
        Some("duckduckgo") => SearchOptions::DuckDuckGo,
        Some("brave") => SearchOptions::BraveWeb,
        Some("tavily") => SearchOptions::TavilyBasic,
        Some("exa") => SearchOptions::ExaNeural,
        Some("serpapi") => SearchOptions::SerpApiGoogle,
        _ => return Err(config("search profile requires a supported backend")),
    };
    if let Some(value) = profile.get("options") {
        let fields = object(value, "search profile options must be an object")?;
        if fields.iter().any(|(key, value)| {
            options
                .setting()
                .is_none_or(|(field, allowed)| key != field || value.as_str() != Some(allowed))
        }) {
            return Err(config("unknown or unsupported option for search backend"));
        }
    }
    let ddg = options == SearchOptions::DuckDuckGo;
    let reference = match (ddg, profile.get("credential_ref")) {
        (true, None) => None,
        (true, Some(_)) => return Err(config("DuckDuckGo forbids a credential reference")),
        (false, Some(Value::String(reference))) => Some(SearchCredentialRef::parse(reference)?),
        (false, _) => {
            return Err(config(
                "paid search profile requires a credential reference",
            ));
        }
    };
    let result_cap = options.result_ceiling();
    let count = bounded(profile, "max_results", 10, result_cap)?;
    let normalized = bounded(
        profile,
        "normalized_bytes",
        if ddg { 256 * 1024 } else { 32 * 1024 },
        256 * 1024,
    )? as usize;
    let transport = bounded(profile, "transport_bytes", 1024 * 1024, 1024 * 1024)? as usize;
    let deadline = bounded(profile, "timeout_ms", 30_000, 30_000)?;
    let limits = if ddg {
        SearchLimits::legacy_ddg(Some(count)).narrow_normalized(normalized)
    } else {
        SearchLimits::strict(Some(count), result_cap as usize, Some(normalized))
    }
    .and_then(|limits| limits.narrow_exchange(transport, deadline))
    .map_err(|_| config("invalid search limits"))?;
    Ok(SearchProfile {
        options,
        credential_ref: reference,
        limits,
    })
}

fn bounded(map: &Map<String, Value>, key: &'static str, default: u64, ceiling: u64) -> Result<u64> {
    map.get(key).map_or(Ok(default), |value| {
        value
            .as_u64()
            .filter(|n| (1..=ceiling).contains(n))
            .ok_or_else(|| {
                config(format!(
                    "search {key} must be an integer from 1 through {ceiling}"
                ))
            })
    })
}

fn object<'a>(value: &'a Value, message: &'static str) -> Result<&'a Map<String, Value>> {
    value.as_object().ok_or_else(|| config(message))
}

fn closed(map: &Map<String, Value>, fields: &[&str], message: &'static str) -> Result<()> {
    if map.keys().any(|key| !fields.contains(&key.as_str())) {
        return Err(config(message));
    }
    Ok(())
}

fn config(message: impl Into<String>) -> MezConfigError {
    MezConfigError::config(message)
}
