//! Metadata-only project-root derivation for saved-session catalog rows.
//!
//! The catalog stores a canonical project key so the resume picker can group
//! saved conversations. That key is display/index metadata only: it never
//! selects a trust root, authorizes filesystem access, or decides sandbox
//! policy. Trust selection stays with the product, which may recompute its own
//! authoritative root independently.

use std::path::Path;

/// Resolves one retained working directory to a canonical project key.
///
/// The walk starts at the directory itself (or its parent when the path names a
/// file), canonicalizes it, and returns the nearest ancestor containing a `.git`
/// directory or file. A directory with no marker resolves to its own canonical
/// path. Missing, unreadable, or unresolvable paths yield no key instead of an
/// invented identity.
pub fn saved_session_project_root(directory: Option<&str>) -> Option<String> {
    let directory = directory?;
    let start = Path::new(directory);
    let start = if start.is_file() {
        start.parent().unwrap_or(start)
    } else {
        start
    };
    let canonical_start = start.canonicalize().ok()?;
    let mut current = canonical_start.clone();
    loop {
        let marker = current.join(".git");
        match std::fs::symlink_metadata(&marker) {
            Ok(metadata) if metadata.is_dir() || metadata.is_file() => {
                return Some(current.to_string_lossy().into_owned());
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        if !current.pop() {
            return Some(canonical_start.to_string_lossy().into_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::saved_session_project_root;

    /// A nested directory resolves to the nearest enclosing repository root.
    #[test]
    fn nested_directory_resolves_to_repository_root() {
        let root = std::env::temp_dir().join(format!(
            "mez-transcript-project-root-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or_default()
        ));
        let nested = root.join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();

        let expected = root.canonicalize().unwrap().to_string_lossy().into_owned();
        assert_eq!(
            saved_session_project_root(Some(nested.to_str().unwrap())),
            Some(expected)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A directory without a marker resolves to itself; a missing path yields none.
    #[test]
    fn unmarked_and_missing_directories_are_handled() {
        let root = std::env::temp_dir().join(format!(
            "mez-transcript-project-root-plain-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let expected = root.canonicalize().unwrap().to_string_lossy().into_owned();
        assert_eq!(
            saved_session_project_root(Some(root.to_str().unwrap())),
            Some(expected)
        );
        assert_eq!(saved_session_project_root(None), None);
        assert_eq!(
            saved_session_project_root(Some("/definitely/missing/mez/path")),
            None
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
