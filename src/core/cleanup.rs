use std::path::{Path, PathBuf};
use std::sync::Arc;

use once_cell::sync::Lazy;
use parking_lot::Mutex;

#[cfg(windows)]
fn remove_temp_file(path: &Path) -> std::io::Result<()> {
    if let Ok(metadata) = std::fs::symlink_metadata(path) {
        if !metadata.file_type().is_symlink() {
            let mut permissions = metadata.permissions();
            if permissions.readonly() {
                // This branch is Windows-only. On Windows, set_readonly(false)
                // clears FILE_ATTRIBUTE_READONLY rather than widening Unix
                // mode bits as the cross-platform Clippy lint warns about.
                #[allow(clippy::permissions_set_readonly_false)]
                permissions.set_readonly(false);
                let _ = std::fs::set_permissions(path, permissions);
            }
        }

        // DeleteFileW refuses directory symlinks. The raw directory attribute
        // describes the link entry itself and lets cleanup choose RemoveDirectoryW
        // without following the link target.
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
        if metadata.file_type().is_symlink()
            && metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0
        {
            return std::fs::remove_dir(path);
        }
    }
    std::fs::remove_file(path)
}

// All creators may run concurrently. The interrupt path gets exclusive
// access so it cannot drain between creating a name and registering its
// identity. The signal is sticky, preventing later workers from starting.
static CREATING_STAGE: parking_lot::RwLock<()> = parking_lot::RwLock::new(());

#[allow(dead_code)] // CLI copy and link creation.
pub(crate) fn begin_staging(
) -> Result<parking_lot::RwLockReadGuard<'static, ()>, super::error::BcmrError> {
    let guard = CREATING_STAGE.read();
    super::interrupt::check()?;
    Ok(guard)
}

pub fn cleanup_partial_files() {
    let _exclusive = CREATING_STAGE.write();
    global().drain_and_remove();
}

// A temporary name can be reused between creation and cancellation. Pin the
// inode when possible, including while the global interrupt handler drains
// the registry. Unknown or changed entries are never ours to unlink.
struct Registration {
    path: PathBuf,
    identity: Option<Identity>,
}

#[cfg(unix)]
struct Identity {
    dev: u64,
    ino: u64,
    _pin: Option<Arc<std::fs::File>>,
}

#[cfg(windows)]
type Identity = same_file::Handle;

#[cfg(unix)]
fn identify(path: &Path, pin: Option<Arc<std::fs::File>>) -> std::io::Result<Identity> {
    use std::os::unix::fs::MetadataExt;
    let metadata = match &pin {
        Some(file) => file.metadata()?,
        None => path.symlink_metadata()?,
    };
    if !metadata.is_file() && !metadata.is_symlink() {
        return Err(std::io::Error::other("not a regular file or symlink"));
    }
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
    let pin = if pin.is_none() {
        use rustix::fs::{open, Mode, OFlags};
        // Request path-only access directly. Combining OpenOptions::read
        // with O_PATH can instead attempt a normal open and return ELOOP
        // for the very link whose identity we need to retain.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let flags = OFlags::PATH | OFlags::NOFOLLOW;
        #[cfg(target_os = "macos")]
        let flags = if metadata.is_symlink() {
            OFlags::from_bits_retain(libc::O_SYMLINK as _)
        } else {
            OFlags::NOFOLLOW | OFlags::NONBLOCK
        };
        let file = std::fs::File::from(open(path, flags | OFlags::CLOEXEC, Mode::empty())?);
        let actual = file.metadata()?;
        if actual.dev() != metadata.dev() || actual.ino() != metadata.ino() {
            return Err(std::io::Error::other("temporary entry changed"));
        }
        Some(Arc::new(file))
    } else {
        pin
    };
    Ok(Identity {
        dev: metadata.dev(),
        ino: metadata.ino(),
        _pin: pin,
    })
}

#[cfg(windows)]
fn identify(path: &Path, file: Option<Arc<std::fs::File>>) -> std::io::Result<Identity> {
    let entry = crate::core::move_file::entry_handle(path)?;
    if let Some(file) = file {
        if same_file::Handle::from_file(file.try_clone()?)? != entry {
            return Err(std::io::Error::other("temporary entry changed"));
        }
    }
    Ok(entry)
}

impl Registration {
    #[cfg(unix)]
    fn matches(&self) -> bool {
        use std::os::unix::fs::MetadataExt;
        self.identity.as_ref().is_some_and(|id| {
            self.path
                .symlink_metadata()
                .is_ok_and(|md| md.dev() == id.dev && md.ino() == id.ino && md.nlink() == 1)
        })
    }

    #[cfg(windows)]
    fn matches(&self) -> bool {
        self.identity.as_ref().is_some_and(|id| {
            crate::core::move_file::entry_handle(&self.path).is_ok_and(|actual| {
                &actual == id
                    && crate::core::io::windows_link_count(actual.as_file())
                        .is_ok_and(|count| count == 1)
            })
        })
    }

    #[cfg(unix)]
    #[allow(clippy::unnecessary_cast)]
    fn remove(&self) -> std::io::Result<()> {
        use rustix::fs::{statat, unlinkat, AtFlags};
        let Some(id) = &self.identity else {
            return Ok(());
        };
        let Some(name) = self.path.file_name() else {
            return Ok(());
        };
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let directory = crate::core::io::open_search_directory(parent)?;
        let actual = statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if actual.st_dev as u64 != id.dev || actual.st_ino as u64 != id.ino || actual.st_nlink != 1
        {
            return Err(std::io::Error::other("temporary entry changed"));
        }
        unlinkat(&directory, name, AtFlags::empty())?;
        Ok(())
    }

    #[cfg(windows)]
    fn remove(&self) -> std::io::Result<()> {
        if !self.matches() {
            return Err(std::io::Error::other("temporary entry changed"));
        }
        remove_temp_file(&self.path)
    }
}

pub struct TempFileGuard {
    entry: Arc<Registration>,
    active: bool,
}

impl TempFileGuard {
    #[allow(dead_code)] // Existing library API, with best-effort cleanup.
    pub fn new(path: PathBuf) -> Self {
        let identity = identify(&path, None).ok();
        Self::track(path, identity)
    }

    #[allow(dead_code)] // Used by the CLI when staging a new symlink.
    pub(crate) fn try_new(path: PathBuf) -> std::io::Result<Self> {
        let identity = identify(&path, None)?;
        Ok(Self::track(path, Some(identity)))
    }

    fn track(path: PathBuf, identity: Option<Identity>) -> Self {
        let entry = Arc::new(Registration { path, identity });
        global().paths.lock().push(Arc::clone(&entry));
        Self {
            entry,
            active: true,
        }
    }

    #[allow(dead_code)] // Local CLI copy stages.
    pub(crate) fn for_file(path: &Path, file: &Arc<std::fs::File>) -> std::io::Result<Self> {
        let identity = identify(path, Some(Arc::clone(file)))?;
        Ok(Self::track(path.to_owned(), Some(identity)))
    }

    #[allow(dead_code)]
    pub(crate) fn matches(&self) -> bool {
        self.active && self.entry.matches()
    }

    #[allow(dead_code)]
    pub(crate) fn remove(&mut self) -> std::io::Result<()> {
        self.entry.remove()?;
        self.disarm();
        Ok(())
    }

    pub fn disarm(&mut self) {
        self.active = false;
        global()
            .paths
            .lock()
            .retain(|entry| !Arc::ptr_eq(entry, &self.entry));
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = self.entry.remove();
            self.disarm();
        }
    }
}

pub struct CleanupRegistry {
    paths: Mutex<Vec<Arc<Registration>>>,
}

impl CleanupRegistry {
    pub const fn new() -> Self {
        Self {
            paths: Mutex::new(Vec::new()),
        }
    }

    /// Keep the path-based API for library callers. The CLI guards unregister
    /// individual registrations by identity, even when a name is reused.
    #[allow(dead_code)]
    pub fn register(&self, path: &Path) {
        let identity = identify(path, None).ok();
        self.paths.lock().push(Arc::new(Registration {
            path: path.to_owned(),
            identity,
        }));
    }

    #[allow(dead_code)]
    pub fn unregister(&self, path: &Path) {
        self.paths.lock().retain(|entry| entry.path != path);
    }

    pub fn drain_and_remove(&self) {
        let drained = std::mem::take(&mut *self.paths.lock());
        for entry in drained {
            let _ = entry.remove();
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.paths.lock().len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.paths.lock().is_empty()
    }
}

impl Default for CleanupRegistry {
    fn default() -> Self {
        Self::new()
    }
}

static GLOBAL: Lazy<CleanupRegistry> = Lazy::new(CleanupRegistry::new);

pub fn global() -> &'static CleanupRegistry {
    &GLOBAL
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_unregister_roundtrip() {
        let r = CleanupRegistry::new();
        let p = PathBuf::from("/tmp/does-not-matter-42");
        assert!(r.is_empty());
        r.register(&p);
        assert_eq!(r.len(), 1);
        r.unregister(&p);
        assert!(r.is_empty());
    }

    #[test]
    fn drain_removes_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::write(&a, b"hi").unwrap();
        std::fs::write(&b, b"yo").unwrap();
        let r = CleanupRegistry::new();
        r.register(&a);
        r.register(&b);
        r.drain_and_remove();
        assert!(!a.exists());
        assert!(!b.exists());
        assert!(r.is_empty());
    }

    #[test]
    fn drain_ignores_reused_names_and_late_files() {
        let dir = tempfile::tempdir().unwrap();
        let replaced = dir.path().join("old");
        let late = dir.path().join("late");
        std::fs::write(&replaced, b"original").unwrap();
        let r = CleanupRegistry::new();
        r.register(&replaced);
        r.register(&late);
        std::fs::rename(&replaced, dir.path().join("saved")).unwrap();
        std::fs::write(&replaced, b"independent").unwrap();
        std::fs::write(&late, b"other").unwrap();
        r.drain_and_remove();
        assert_eq!(std::fs::read(replaced).unwrap(), b"independent");
        assert_eq!(std::fs::read(late).unwrap(), b"other");
        assert!(r.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn pins_symlinks_without_following_live_or_missing_targets() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let name = dir.path().join("stage");
        for live in [false, true] {
            if live {
                std::fs::write(&target, b"original").unwrap();
            }
            std::os::unix::fs::symlink(&target, &name).unwrap();
            let identity = identify(&name, None).unwrap();
            let entry = Registration {
                path: name.clone(),
                identity: Some(identity),
            };
            assert!(entry.matches());
            entry.remove().unwrap();
            assert!(!name.is_symlink());
            if live {
                assert_eq!(std::fs::read(&target).unwrap(), b"original");
            } else {
                assert!(!target.exists());
            }
        }
    }

    #[test]
    fn hardlinked_stage_does_not_change_the_other_name() {
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join("stage");
        let saved = dir.path().join("saved");
        std::fs::write(&stage, b"new data").unwrap();
        let guard = TempFileGuard::new(stage.clone());
        assert!(guard.matches());
        std::fs::hard_link(&stage, &saved).unwrap();
        assert!(!guard.matches());
        drop(guard);
        assert_eq!(std::fs::read(&saved).unwrap(), b"new data");
        assert_eq!(std::fs::read(&stage).unwrap(), b"new data");
    }

    #[test]
    fn drain_tolerates_missing_files() {
        let r = CleanupRegistry::new();
        r.register(Path::new("/tmp/this-does-not-exist-xyz"));
        r.drain_and_remove();
    }

    #[cfg(windows)]
    #[test]
    fn drain_removes_readonly_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("readonly-stage");
        std::fs::write(&path, b"private stage").unwrap();
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions).unwrap();

        let registry = CleanupRegistry::new();
        registry.register(&path);
        registry.drain_and_remove();

        assert!(!path.exists());
        assert!(registry.is_empty());
    }
}
