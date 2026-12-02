//! Filesystem checks for explicitly supplied shell paths. Never executes them.

use std::{fs, path::Path};

/// Checks whether an absolute path refers to an executable regular file.
/// This is discovery evidence, not permission to launch or proof of dialect.
pub fn is_absolute_executable(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn executable_probe_requires_absolute_regular_file_with_execute_bits() {
        let fixture = tempfile::tempdir().unwrap();
        let shell = fixture.path().join("shell");
        let attempted_launch = fixture.path().join("unexpected-launch");
        fs::write(&shell, b"#!/bin/sh\ntouch \"${0%/*}/unexpected-launch\"\n").unwrap();
        fs::set_permissions(&shell, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!is_absolute_executable(&shell));
        fs::set_permissions(&shell, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(is_absolute_executable(&shell));
        let link = fixture.path().join("link");
        symlink(&shell, &link).unwrap();
        assert!(is_absolute_executable(&link));
        assert!(!is_absolute_executable(fixture.path()));
        assert!(!is_absolute_executable(Path::new("shell")));
        assert!(!attempted_launch.exists());
        fixture.close().unwrap();
    }
}
