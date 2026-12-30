//! Incoming files in a plain directory (Linux, tests). Partial files are hidden
//! `.anybridge-*.part` files in the target directory itself, so finishing is an atomic,
//! never-overwriting link on the same filesystem.

use crate::IncomingStore;
use crate::names;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::RwLock;

pub struct DirStore {
    dir: RwLock<PathBuf>,
}

impl DirStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        DirStore { dir: RwLock::new(dir.into()) }
    }

    pub fn dir(&self) -> PathBuf {
        self.dir.read().expect("dir lock").clone()
    }

    /// Change where *new* transfers go (ones in progress finish where they started).
    pub fn set_dir(&self, dir: impl Into<PathBuf>) {
        *self.dir.write().expect("dir lock") = dir.into();
    }

    fn is_ours(p: &Path) -> bool {
        p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(".anybridge-") && n.ends_with(".part"))
    }
}

impl IncomingStore for DirStore {
    fn create(&self, _name: &str, _size: u64) -> io::Result<(String, File)> {
        let dir = self.dir();
        fs::create_dir_all(&dir)?;
        loop {
            let p = dir.join(format!(".anybridge-{:016x}.part", rand::random::<u64>()));
            match OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(&p) {
                Ok(f) => return Ok((p.to_string_lossy().into_owned(), f)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }

    fn reopen(&self, token: &str) -> io::Result<File> {
        let p = Path::new(token);
        if !Self::is_ours(p) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a partial download"));
        }
        OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOFOLLOW).open(p)
    }

    fn finish(&self, token: &str, name: &str) -> io::Result<String> {
        let part = Path::new(token);
        if !Self::is_ours(part) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a partial download"));
        }
        let dir = part.parent().ok_or_else(|| io::Error::other("no parent directory"))?;
        let name = names::sanitize(name);
        for n in 0..10_000 {
            let target = dir.join(names::candidate(&name, n));
            // link() never replaces an existing file, so this can't clobber anything.
            let placed = match fs::hard_link(part, &target) {
                Ok(()) => {
                    let _ = fs::remove_file(part);
                    true
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
                // Filesystems without hard links (FAT, some FUSE): rename if free.
                Err(_) if fs::symlink_metadata(&target).is_err() => {
                    fs::rename(part, &target)?;
                    true
                }
                Err(_) => false,
            };
            if placed {
                let _ = fs::set_permissions(&target, fs::Permissions::from_mode(0o644));
                return Ok(target.to_string_lossy().into_owned());
            }
        }
        Err(io::Error::other("too many files with that name"))
    }

    fn discard(&self, token: &str) {
        let p = Path::new(token);
        if Self::is_ours(p) {
            let _ = fs::remove_file(p);
        }
    }

    fn free_space(&self) -> Option<u64> {
        let mut dir = self.dir();
        // The target may not exist yet: measure the closest existing ancestor.
        while !dir.exists() {
            dir = dir.parent()?.to_path_buf();
        }
        let c = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()).ok()?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: valid NUL-terminated path and a properly sized out-struct.
        if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
            return None;
        }
        Some(st.f_bavail as u64 * st.f_frsize as u64)
    }
}
