//! Crate-local generated fixtures, independent of any product test support.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Returns a unique process-local identifier for generated test artifacts.
pub(crate) fn new_test_id() -> String {
    let unique = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or_default();
    format!("{}-{:x}-{:x}", std::process::id(), nanos, unique)
}

/// Creates a private directory tree for generated tests.
pub(crate) fn create_private_directory(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Seeds the authored nested parent a historical layout fixture requires.
///
/// Production planning must reject an unavailable array parent; this test-only
/// helper supplies precisely that parent at the compiled path.
pub(crate) fn seed_nested_layout(root: &Path, manifest: &crate::installer::Manifest) {
    for entry in &manifest.entries {
        if matches!(&entry.artifact,
            crate::reconciliation::Artifact::JsoncArrayEntry { pointer, .. }
                if pointer == "/tui/plugin")
        {
            fs::write(root.join(&entry.path), br#"{"tui":{"plugin":[]}}"#).unwrap();
        }
    }
}
