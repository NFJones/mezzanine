//! Add an omitted DuckDuckGo selector without inspecting credentials.

use super::ops::parse_json_compatible_config;
use super::{ConfigFormat, MezError, Result};

const DEFAULT: &str = "duckduckgo";

pub(super) fn migrate_v107_to_v108(format: ConfigFormat, text: &str) -> Result<String> {
    match format {
        ConfigFormat::Toml => {
            let mut document = text
                .parse::<toml_edit::DocumentMut>()
                .map_err(|_| MezError::config("invalid TOML config in search migration"))?;
            if !document.contains_key("search") {
                document["search"] = toml_edit::Item::Table(toml_edit::Table::new());
            }
            if let Some(search) = document
                .get_mut("search")
                .and_then(|item| item.as_table_like_mut())
                && !search.contains_key("default_profile")
            {
                search.insert("default_profile", toml_edit::value(DEFAULT));
            }
            document["version"] = toml_edit::value(108);
            Ok(document.to_string())
        }
        ConfigFormat::Yaml | ConfigFormat::Json => {
            let mut document = parse_json_compatible_config(format, text)?;
            let root = document
                .as_object_mut()
                .ok_or_else(|| MezError::config("configuration root must be an object"))?;
            if let Some(search) = root
                .entry("search")
                .or_insert_with(|| serde_json::json!({}))
                .as_object_mut()
            {
                search
                    .entry("default_profile")
                    .or_insert_with(|| DEFAULT.into());
            }
            root.insert("version".to_string(), 108.into());
            match format {
                ConfigFormat::Yaml => serde_norway::to_string(&document)
                    .map_err(|_| MezError::config("failed to render YAML search migration")),
                ConfigFormat::Json => serde_json::to_string_pretty(&document)
                    .map(|text| text + "\n")
                    .map_err(|_| MezError::config("failed to render JSON search migration")),
                ConfigFormat::Toml => unreachable!("TOML has its own migration branch"),
            }
        }
    }
}
