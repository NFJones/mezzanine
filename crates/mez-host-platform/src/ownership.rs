//! Nonblocking lifetime lock for a caller-selected durable host state root.

use std::fs;
use std::io::{self, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};

const HOST_OWNER_LOCK_FILE_NAME: &str = "owner.lock";

/// The exact native ownership operation that could not be completed.
#[derive(Debug)]
pub enum OwnershipError {
    /// A directory or lock failed private ownership validation.
    NotPrivate(String),
    /// Another live descriptor holds the lock.
    AlreadyOwned,
    /// A native operation failed before the guard could be returned.
    Io(io::Error),
}

impl From<io::Error> for OwnershipError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

type Result<T> = std::result::Result<T, OwnershipError>;

/// Exclusive lifetime ownership of one durable persistent-host state root.
#[derive(Debug)]
pub struct HostOwnershipGuard {
    state_root: PathBuf,
    lock: fs::File,
}

impl HostOwnershipGuard {
    /// Acquires exclusive nonblocking ownership of the selected state root.
    ///
    /// The returned guard must remain alive until every host listener and
    /// durable-state worker has stopped. A live owner returns a conflict before
    /// the caller may initialize identity, advance generations, or recover
    /// sessions.
    pub fn acquire(state_root: &Path, owner_uid: u32) -> Result<Self> {
        ensure_private_directory(state_root, owner_uid)?;
        let path = state_root.join(HOST_OWNER_LOCK_FILE_NAME);
        let descriptor = open(
            &path,
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(std::io::Error::from)?;
        let mut lock = fs::File::from(descriptor);
        validate_private_lock(&path, owner_uid, &lock.metadata()?)?;
        match flock(&lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(error) if error == rustix::io::Errno::WOULDBLOCK => {
                return Err(OwnershipError::AlreadyOwned);
            }
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
        write_owner_diagnostics(&mut lock)?;
        Ok(Self {
            state_root: state_root.to_path_buf(),
            lock,
        })
    }

    /// Returns the original selected path, not a fresh trust observation.
    pub fn state_root(&self) -> &Path {
        &self.state_root
    }
}

impl Drop for HostOwnershipGuard {
    fn drop(&mut self) {
        let _ = flock(&self.lock, FlockOperation::Unlock);
    }
}

/// Creates a private directory if missing and validates its final component.
pub fn ensure_private_directory(path: &Path, owner_uid: u32) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    builder.mode(0o700);
    builder.create(path)?;
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink()
        || !metadata.is_dir()
        || metadata.uid() != owner_uid
        || metadata.permissions().mode() & 0o077 != 0
    {
        return Err(OwnershipError::NotPrivate(
            "durable host state directory must be private and owned by the current user".into(),
        ));
    }
    Ok(())
}

fn validate_private_lock(path: &Path, owner_uid: u32, metadata: &fs::Metadata) -> Result<()> {
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.uid() != owner_uid
        || metadata.permissions().mode() & 0o077 != 0
    {
        return Err(OwnershipError::NotPrivate(format!(
            "durable host ownership lock {} must be a private regular file owned by the current user",
            path.display()
        )));
    }
    Ok(())
}

fn write_owner_diagnostics(lock: &mut fs::File) -> Result<()> {
    lock.set_len(0)?;
    lock.seek(SeekFrom::Start(0))?;
    writeln!(lock, "pid={}", std::process::id())?;
    lock.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_root_lock_refuses_a_second_owner_until_the_guard_drops() {
        let fixture = tempfile::tempdir().unwrap();
        let uid = fs::metadata(fixture.path()).unwrap().uid();
        let root = fixture.path().join("selected-state");
        let first = HostOwnershipGuard::acquire(&root, uid).unwrap();
        assert_eq!(first.state_root(), root);
        let lock_path = root.join(HOST_OWNER_LOCK_FILE_NAME);
        let diagnostic = fs::read(&lock_path).unwrap();
        assert_eq!(
            diagnostic,
            format!("pid={}\n", std::process::id()).as_bytes()
        );
        assert!(matches!(
            HostOwnershipGuard::acquire(&root, uid),
            Err(OwnershipError::AlreadyOwned)
        ));
        assert_eq!(fs::read(&lock_path).unwrap(), diagnostic);
        drop(first);
        assert!(HostOwnershipGuard::acquire(&root, uid).is_ok());
        fixture.close().unwrap();
    }

    #[test]
    fn state_root_lock_refuses_nonprivate_directory_and_lock() {
        let fixture = tempfile::tempdir().unwrap();
        let uid = fs::metadata(fixture.path()).unwrap().uid();
        let root = fixture.path().join("selected-state");
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            HostOwnershipGuard::acquire(&root, uid),
            Err(OwnershipError::NotPrivate(_))
        ));
        let lock_path = root.join(HOST_OWNER_LOCK_FILE_NAME);
        assert!(!lock_path.exists());
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&lock_path, b"existing diagnostics").unwrap();
        fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            HostOwnershipGuard::acquire(&root, uid),
            Err(OwnershipError::NotPrivate(_))
        ));
        assert_eq!(fs::read(lock_path).unwrap(), b"existing diagnostics");
        fixture.close().unwrap();
    }
}
