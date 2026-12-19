//! Tantivy's memory-mapped directory with an explicitly released writer lock.

use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tantivy::TantivyError;
use tantivy::directory::error::{
    DeleteError, LockError, OpenDirectoryError, OpenReadError, OpenWriteError,
};
use tantivy::directory::{
    Directory, DirectoryLock, FileHandle, INDEX_WRITER_LOCK, Lock, MmapDirectory, WatchCallback,
    WatchHandle, WritePtr,
};

#[derive(Clone, Debug)]
pub(super) struct IndexDirectory {
    inner: MmapDirectory,
    root: PathBuf,
}

impl IndexDirectory {
    pub(super) fn open(root: &Path) -> Result<Self, TantivyError> {
        let root = root
            .canonicalize()
            .map_err(|error| OpenDirectoryError::wrap_io_error(error, root.to_owned()))?;
        let inner = MmapDirectory::open(&root)?;
        Ok(Self { inner, root })
    }

    fn lock_writer(&self) -> Result<WriterLock, LockError> {
        let file = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.root.join(&INDEX_WRITER_LOCK.filepath))
            .map_err(LockError::wrap_io_error)?;
        match file.try_lock() {
            Ok(()) => Ok(WriterLock(file)),
            Err(TryLockError::WouldBlock) => Err(LockError::LockBusy),
            Err(TryLockError::Error(error)) => Err(LockError::wrap_io_error(error)),
        }
    }
}

impl Directory for IndexDirectory {
    fn acquire_lock(&self, lock: &Lock) -> Result<DirectoryLock, LockError> {
        if lock.filepath == INDEX_WRITER_LOCK.filepath {
            return Ok(DirectoryLock::from(Box::new(self.lock_writer()?)));
        }
        self.inner.acquire_lock(lock)
    }

    fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
        self.inner.get_file_handle(path)
    }

    fn delete(&self, path: &Path) -> Result<(), DeleteError> {
        self.inner.delete(path)
    }

    fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
        self.inner.exists(path)
    }

    fn open_write(&self, path: &Path) -> Result<WritePtr, OpenWriteError> {
        self.inner.open_write(path)
    }

    fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
        self.inner.atomic_read(path)
    }

    fn atomic_write(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        self.inner.atomic_write(path, bytes)
    }

    fn sync_directory(&self) -> io::Result<()> {
        self.inner.sync_directory()
    }

    fn watch(&self, callback: WatchCallback) -> tantivy::Result<WatchHandle> {
        self.inner.watch(callback)
    }
}

struct WriterLock(File);

impl Drop for WriterLock {
    fn drop(&mut self) {
        // A child between fork and exec can still have this open file description. A
        // close alone would leave the lock held when the builder opens the next writer.
        self.0.unlock().ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copied_descriptor_does_not_keep_a_released_writer_lock() {
        let temp = tempfile::tempdir().unwrap();
        let directory = IndexDirectory::open(temp.path()).unwrap();
        let lock = directory.lock_writer().unwrap();
        // Like an inherited descriptor before exec, the copy outlives the lock guard.
        let copy = lock.0.try_clone().unwrap();
        assert!(matches!(
            directory.inner.acquire_lock(&INDEX_WRITER_LOCK),
            Err(LockError::LockBusy)
        ));
        drop(lock);
        // Check the lock with Tantivy's original directory to verify compatibility.
        let _next = directory.inner.acquire_lock(&INDEX_WRITER_LOCK).unwrap();
        drop(copy);
    }
}
