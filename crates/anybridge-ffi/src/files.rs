//! File transfer glue: Android decides where files live (MediaStore Downloads or a folder
//! the user picked via the Storage Access Framework) and hands Rust plain file descriptors.

use anybridge_files::{IncomingStore, TransferInfo, TransferObserver};
use std::fs::File;
use std::io;
use std::os::fd::FromRawFd;
use std::sync::{Arc, RwLock};

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum FileError {
    #[error("{msg}")]
    Failed { msg: String },
}

impl From<uniffi::UnexpectedUniFFICallbackError> for FileError {
    fn from(e: uniffi::UnexpectedUniFFICallbackError) -> Self {
        FileError::Failed { msg: e.reason }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct IncomingFile {
    /// Opaque (a content URI); persisted so a transfer can resume after a restart.
    pub token: String,
    /// Read/write fd, detached from its ParcelFileDescriptor: Rust takes ownership.
    pub fd: i32,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct Transfer {
    pub id: u64,
    pub peer_id: String,
    pub peer_name: String,
    pub incoming: bool,
    pub file_name: String,
    pub size: u64,
    pub transferred: u64,
    pub bytes_per_sec: u64,
    /// queued | waiting | active | done | failed | cancelled
    pub state: String,
    /// Content URI of a received file.
    pub location: Option<String>,
    pub error: Option<String>,
}

impl From<TransferInfo> for Transfer {
    fn from(t: TransferInfo) -> Self {
        let state = serde_state(t.state);
        Transfer {
            id: t.id,
            peer_id: t.peer_id,
            peer_name: t.peer_name,
            incoming: t.incoming,
            file_name: t.file_name,
            size: t.size,
            transferred: t.transferred,
            bytes_per_sec: t.bytes_per_sec,
            state,
            location: t.location,
            error: t.error,
        }
    }
}

fn serde_state(s: anybridge_files::TransferState) -> String {
    use anybridge_files::TransferState::*;
    match s {
        Queued => "queued",
        Waiting => "waiting",
        Active => "active",
        Done => "done",
        Failed => "failed",
        Cancelled => "cancelled",
    }
    .into()
}

/// Implemented in Kotlin. Called from Rust threads; may block briefly (disk/provider I/O).
#[uniffi::export(with_foreign)]
pub trait FileHost: Send + Sync {
    /// Create a hidden/pending file for an incoming transfer.
    fn create_incoming(&self, name: String, size: u64) -> Result<IncomingFile, FileError>;
    /// Reopen a pending file created earlier; returns a read/write fd.
    fn reopen_incoming(&self, token: String) -> Result<i32, FileError>;
    /// Publish the finished file under `name` (or a unique variant). Returns its URI.
    fn finish_incoming(&self, token: String, name: String) -> Result<String, FileError>;
    fn discard_incoming(&self, token: String);
    /// Free bytes where received files go, if known.
    fn free_space(&self) -> Option<u64>;
    fn on_transfer(&self, transfer: Transfer);
}

#[derive(Default)]
pub struct HostSlot(RwLock<Option<Arc<dyn FileHost>>>);

impl HostSlot {
    pub fn set(&self, h: Option<Arc<dyn FileHost>>) {
        *self.0.write().expect("host lock") = h;
    }
    fn get(&self) -> io::Result<Arc<dyn FileHost>> {
        self.0.read().expect("host lock").clone().ok_or_else(|| io::Error::other("the app is not ready to receive files"))
    }
}

fn own_fd(fd: i32) -> io::Result<File> {
    if fd < 0 {
        return Err(io::Error::other("bad file descriptor"));
    }
    // SAFETY: Kotlin detached this fd and transfers ownership to us.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn io_err(e: FileError) -> io::Error {
    io::Error::other(e.to_string())
}

impl IncomingStore for HostSlot {
    fn create(&self, name: &str, size: u64) -> io::Result<(String, File)> {
        let f = self.get()?.create_incoming(name.to_string(), size).map_err(io_err)?;
        Ok((f.token, own_fd(f.fd)?))
    }
    fn reopen(&self, token: &str) -> io::Result<File> {
        own_fd(self.get()?.reopen_incoming(token.to_string()).map_err(io_err)?)
    }
    fn finish(&self, token: &str, name: &str) -> io::Result<String> {
        self.get()?.finish_incoming(token.to_string(), name.to_string()).map_err(io_err)
    }
    fn discard(&self, token: &str) {
        if let Ok(h) = self.get() {
            h.discard_incoming(token.to_string());
        }
    }
    fn free_space(&self) -> Option<u64> {
        self.get().ok()?.free_space()
    }
}

impl TransferObserver for HostSlot {
    fn on_transfer(&self, t: &TransferInfo) {
        if let Ok(h) = self.get() {
            h.on_transfer(t.clone().into());
        }
    }
}

pub fn file_from_fd(fd: i32) -> io::Result<File> {
    own_fd(fd)
}
