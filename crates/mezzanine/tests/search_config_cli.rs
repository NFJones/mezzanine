//! Search profile commands against the actual binary and a disposable home.

use std::{fs, path::PathBuf, process::Command};

use serde_json::{Value, json};

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        let path = fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("mez-search-config-{:032x}", rand::random::<u128>()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn root(&self) -> PathBuf {
        self.0.join(".config/mezzanine")
    }

    fn invoke(&self, args: &[&str], success: bool) -> Vec<u8> {
        self.invoke_config(&[&["search"], args].concat(), success)
    }

    fn invoke_config(&self, args: &[&str], success: bool) -> Vec<u8> {
        let output = Command::new(env!("CARGO_BIN_EXE_mez"))
            .env_clear()
            .env("HOME", &self.0)
            .env("MEZ_TMPDIR", &self.0)
            .env("PATH", "/usr/bin:/bin")
            .env("TERM", "dumb")
            .env("SYNTHETIC_BRAVE", "not-a-real-secret-canary")
            .current_dir(&self.0)
            .args(["--json", "config"])
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!String::from_utf8_lossy(&output.stdout).contains("not-a-real-secret-canary"));
        assert!(!stderr.contains("not-a-real-secret-canary"));
        assert_eq!(output.status.success(), success, "{stderr}");
        output.stdout
    }

    fn run(&self, args: &[&str]) -> Value {
        serde_json::from_slice(&self.invoke(args, true)).unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Required audit must not append into the file being edited, even through
/// another name for the same inode.
#[test]
fn search_cli_refuses_audit_overlap_without_changing_primary_bytes() {
    for audit_path in [
        "config.toml",
        "audit-alias.jsonl",
        "audit-dangling.jsonl",
        "missing/../config.toml",
        "config.yaml",
    ] {
        let home = Home::new();
        let root = home.root();
        fs::create_dir_all(&root).unwrap();
        let config = root.join("config.toml");
        let original = format!("[audit]\nenabled=true\nrequired=true\npath='{audit_path}'\n");
        fs::write(&config, &original).unwrap();
        if audit_path == "audit-alias.jsonl" {
            fs::hard_link(&config, root.join(audit_path)).unwrap();
        } else if audit_path == "audit-dangling.jsonl" {
            std::os::unix::fs::symlink("config.yaml", root.join(audit_path)).unwrap();
        }
        home.invoke(&["add", "work", "--backend", "duckduckgo"], false);
        assert_eq!(fs::read_to_string(&config).unwrap(), original);
        assert!(!root.join("missing").exists());
        assert!(!root.join("config.yaml").exists());
    }
}

/// Possessing an environment value cannot select or activate a paid profile.
#[test]
fn search_cli_edits_primary_selection_without_activating() {
    let home = Home::new();
    let initial = home.run(&["list"]);
    assert_eq!(initial[0]["name"], "duckduckgo");
    assert_eq!(initial[0]["selected"], true);
    assert_eq!(initial[0]["credential_state"], "not_required");
    assert!(!home.root().exists());

    let root = home.root();
    fs::create_dir_all(&root).unwrap();
    let config = root.join("config.json");
    let initial =
        json!({"version":108, "history":{"lines":31}, "audit":{"enabled":true,"required":true}});
    fs::write(&config, initial.to_string()).unwrap();
    let read = || serde_json::from_slice::<Value>(&fs::read(&config).unwrap()).unwrap();
    home.run(&[
        "add",
        "work",
        "--backend",
        "brave",
        "--credential-ref",
        "env:SYNTHETIC_BRAVE",
    ]);
    let view = home.run(&["show", "work"]);
    assert_eq!(view["credential_state"], "named_environment_unchecked");
    assert_eq!(view["remotely_verified"], false);
    assert_eq!(view["executable"], false);
    assert_eq!(home.run(&["show"])["name"], "duckduckgo");

    let mut expected = read();
    home.run(&["use", "work"]);
    expected["search"]["default_profile"] = "work".into();
    assert_eq!(read(), expected);
    assert_eq!(home.run(&["show"])["name"], "work");
    home.invoke(&["remove", "work"], false);
    assert_eq!(read(), expected);

    home.run(&[
        "update",
        "work",
        "--backend",
        "exa",
        "--credential-ref",
        "search-auth:local",
        "--timeout-ms",
        "600",
    ]);
    let view = home.run(&["show"]);
    assert_eq!(view["backend"], "exa");
    assert_eq!(view["timeout_ms"], 600);
    assert_eq!(view["credential_state"], "missing");
    let before = fs::read(&config).unwrap();
    home.invoke(
        &[
            "update",
            "work",
            "--backend",
            "exa",
            "--credential-ref",
            "not-a-real-secret-canary",
        ],
        false,
    );
    assert_eq!(fs::read(&config).unwrap(), before);
    home.run(&["use", "duckduckgo"]);
    home.run(&["remove", "work"]);
    assert_eq!(home.run(&["list"]).as_array().unwrap().len(), 1);
    assert_eq!(read()["history"], initial["history"]);
    let audit = fs::read_to_string(root.join("audit.jsonl")).unwrap();
    assert!(audit.contains("succeeded"));
    assert!(audit.contains("started"));
    assert!(!audit.contains("SYNTHETIC_BRAVE") && !audit.contains("search-auth:local"));
}

/// Neither inspection nor a refused write may publish a migration.
#[test]
fn search_cli_read_does_not_migrate_and_required_audit_blocks_write() {
    let home = Home::new();
    let root = home.root();
    fs::create_dir_all(&root).unwrap();
    let path = root.join("config.toml");
    let original = "version=108\n[audit]\nenabled=true\nrequired=true\npath='blocked'\n";
    fs::create_dir(root.join("blocked")).unwrap();
    fs::write(&path, original).unwrap();
    assert_eq!(home.run(&["show"])["name"], "duckduckgo");
    home.invoke(&["add", "other", "--backend", "duckduckgo"], false);
    assert_eq!(fs::read_to_string(path).unwrap(), original);
}

/// Only a successful edit may publish the v107 to v108 upgrade.
#[test]
fn search_cli_publishes_schema_and_edit_together() {
    let home = Home::new();
    let root = home.root();
    fs::create_dir_all(&root).unwrap();
    let path = root.join("config.toml");
    let original = "version=107\n[history]\nlines=31\n";
    fs::write(&path, original).unwrap();
    assert_eq!(home.run(&["show"])["name"], "duckduckgo");
    assert_eq!(home.run(&["use", "duckduckgo"])["changed"], false);
    home.invoke(&["add", "work", "--backend", "brave"], false);
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    home.run(&[
        "add",
        "work",
        "--backend",
        "brave",
        "--credential-ref",
        "env:SYNTHETIC_BRAVE",
    ]);
    let updated: toml::Table = fs::read_to_string(path).unwrap().parse().unwrap();
    assert_eq!(updated["version"].as_integer(), Some(108));
    assert_eq!(updated["history"]["lines"].as_integer(), Some(31));
    assert_eq!(
        updated["search"]["default_profile"].as_str(),
        Some("duckduckgo")
    );
    assert_eq!(home.run(&["show", "work"])["backend"], "brave");
}

/// Equivalent definitions must not rewrite authored syntax or publish migration.
#[test]
fn search_cli_equivalent_update_preserves_legacy_bytes() {
    for (filename, original) in [
        (
            "config.toml",
            "version = 107\n[search.profiles.work]\nbackend = 'brave' # keep\ncredential_ref = 'env:SYNTHETIC_BRAVE'\nmax_results = 10\n",
        ),
        (
            "config.yaml",
            "version: 107\nsearch:\n  profiles:\n    work:\n      backend: brave # keep\n      credential_ref: env:SYNTHETIC_BRAVE\n      max_results: 10\n",
        ),
    ] {
        let home = Home::new();
        fs::create_dir_all(home.root()).unwrap();
        let path = home.root().join(filename);
        fs::write(&path, original).unwrap();
        let outcome = home.run(&[
            "update",
            "work",
            "--backend",
            "brave",
            "--credential-ref",
            "env:SYNTHETIC_BRAVE",
        ]);
        assert_eq!(outcome["changed"], false, "{filename}");
        assert_eq!(fs::read_to_string(path).unwrap(), original, "{filename}");
    }
}

#[test]
fn search_cli_first_edit_keeps_platform_defaults() {
    let normal = Home::new();
    normal.invoke_config(&["init"], true);
    let home = Home::new();
    home.run(&["add", "work", "--backend", "duckduckgo"]);
    let read = |home: &Home| {
        fs::read_to_string(home.root().join("config.toml"))
            .unwrap()
            .parse::<toml::Table>()
            .unwrap()
    };
    let mut edited = read(&home);
    let mut expected = read(&normal);
    assert!(edited["search"]["profiles"].get("work").is_some());
    assert_eq!(
        edited.remove("search").unwrap()["default_profile"],
        expected.remove("search").unwrap()["default_profile"]
    );
    assert_eq!(edited, expected);
}

#[test]
fn search_cli_edits_blank_yaml_and_legacy_inline_toml() {
    for (filename, original) in [
        ("config.yaml", "\n# blank configuration\n"),
        ("config.toml", "version = 107\nsearch = { profiles = {} }\n"),
    ] {
        let home = Home::new();
        fs::create_dir_all(home.root()).unwrap();
        let path = home.root().join(filename);
        fs::write(&path, original).unwrap();
        assert_eq!(home.run(&["show"])["name"], "duckduckgo");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        home.run(&["add", "work", "--backend", "duckduckgo"]);
        assert_eq!(home.run(&["show", "work"])["backend"], "duckduckgo");
        assert!(fs::read_to_string(path).unwrap().contains("108"));
    }
}

/// A syntax-valid YAML mapping must not bypass validation of search settings.
#[test]
fn search_cli_validate_refuses_non_normalizable_yaml_with_search() {
    for search in ["search: false", "search: {}", "search.profiles: {}"] {
        let home = Home::new();
        fs::create_dir_all(home.root()).unwrap();
        let path = home.root().join("config.yaml");
        let original = format!("version: 108\n{search}\n? [complex, key]\n: 1\n");
        fs::write(&path, &original).unwrap();
        let result: Value =
            serde_json::from_slice(&home.invoke_config(&["validate"], true)).unwrap();
        assert_eq!(result["valid"], false, "{search}");
        assert!(
            result["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|diagnostic| diagnostic["path"] == "search")
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }
}
