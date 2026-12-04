//! Cross-platform file-backed single-instance lock (shared by macOS and Linux backends).
//!
//! Uses Rust standard library kernel file locking (`File::try_lock` / `File::unlock`), which the
//! operating system releases automatically if the holding process crashes or exits unexpectedly.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

/// Kernel-enforced single-instance lock backed by `std::fs::File::try_lock`.
#[derive(Debug)]
pub struct FileSingleInstanceLock {
    file: Option<File>,
}

impl FileSingleInstanceLock {
    /// Builds a sanitized per-user lock file path inside `base_dir`.
    pub fn lock_path_for(base_dir: &Path, user_tag: &str) -> PathBuf {
        let safe_user: String = user_tag
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .take(32)
            .collect();
        let suffix = if safe_user.is_empty() {
            "user"
        } else {
            safe_user.as_str()
        };
        base_dir.join(format!("clipboardx-instance-{suffix}.lock"))
    }

    /// Computes the default per-user lock file path (`$XDG_RUNTIME_DIR` or system temp dir).
    pub fn default_lock_path() -> PathBuf {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let user_tag = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "user".to_owned());
        Self::lock_path_for(&base, &user_tag)
    }

    /// Attempts a non-blocking exclusive lock at `path`.
    /// Returns `None` if another holder currently owns the lock or the file cannot be opened.
    pub fn try_acquire_at(path: &Path) -> Option<Self> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .ok()?;
        file.try_lock().ok()?;
        Some(Self { file: Some(file) })
    }

    /// Attempts to acquire the default per-user single-instance lock.
    pub fn try_acquire_default() -> Option<Self> {
        Self::try_acquire_at(&Self::default_lock_path())
    }

    /// Explicitly unlocks and closes the underlying lock file handle (idempotent).
    pub fn release(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = file.unlock();
        }
    }
}

impl Drop for FileSingleInstanceLock {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn sanitizes_user_tag_when_building_lock_path() {
        let base = Path::new("/run/user/1000");
        assert_eq!(
            FileSingleInstanceLock::lock_path_for(base, "alice_01"),
            base.join("clipboardx-instance-alice_01.lock")
        );
        assert_eq!(
            FileSingleInstanceLock::lock_path_for(base, "../bad/user!"),
            base.join("clipboardx-instance-baduser.lock")
        );
        assert_eq!(
            FileSingleInstanceLock::lock_path_for(base, "///"),
            base.join("clipboardx-instance-user.lock")
        );
    }

    #[test]
    fn blocks_second_holder_and_reacquires_cleanly_after_release() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let lock_path = std::env::temp_dir().join(format!(
            "clipboardx-shared-lock-{}-{nanos}.lock",
            std::process::id()
        ));

        let first = FileSingleInstanceLock::try_acquire_at(&lock_path);
        assert!(first.is_some());
        let second = FileSingleInstanceLock::try_acquire_at(&lock_path);
        assert!(second.is_none());

        if let Some(mut guard) = first {
            guard.release();
            // Second release must be a harmless no-op.
            guard.release();
        }

        let third = FileSingleInstanceLock::try_acquire_at(&lock_path);
        assert!(third.is_some());
        drop(third);

        // Dropping automatically releases the lock so a fourth acquisition succeeds.
        let fourth = FileSingleInstanceLock::try_acquire_at(&lock_path);
        assert!(fourth.is_some());
        drop(fourth);
        let _ = std::fs::remove_file(&lock_path);
    }
}
