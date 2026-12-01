//! Filesystem permission helpers for transcript persistence.
//!
//! Transcript files may contain conversation content, so Unix platforms keep
//! the store directory private to the user and files readable only by the user.

use std::path::Path;

use crate::error::Result;

/// Sets private directory permissions on one store directory.
pub fn set_private_dir_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::fs as std_fs;
        use std::os::unix::fs::PermissionsExt;

        std_fs::set_permissions(path, std_fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Sets private file permissions on one store file.
pub fn set_private_file_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::fs as std_fs;
        use std::os::unix::fs::PermissionsExt;

        std_fs::set_permissions(path, std_fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{set_private_dir_permissions, set_private_file_permissions};
    use std::os::unix::fs::PermissionsExt;

    /// Store directories are private and files are user-readable only.
    #[test]
    fn private_permissions_are_user_only() {
        let root = std::env::temp_dir().join(format!(
            "mez-transcript-perms-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or_default()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        set_private_dir_permissions(&root).unwrap();
        let file = root.join("row.tsv");
        std::fs::write(&file, b"row\n").unwrap();
        set_private_file_permissions(&file).unwrap();

        assert_eq!(
            std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
