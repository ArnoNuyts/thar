//! Whole-file saves with an external-edit guard.
//!
//! [`SaveGuard`] compares every save against the bytes the caller last
//! accepted. The file watcher owns that baseline: if the target no longer
//! matches it, the save is refused instead of silently replacing an edit made
//! by another program. This is the write path's "byte-compare against the
//! current file shape" rule, implemented before the write rather than after it.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use thar_core::{ReadLimits, Todo, serialize_file, validate_file_bytes, validate_file_content};

use crate::atomic;
use crate::backup::{self, BackupPolicy};
use crate::error::StoreError;

/// A session's write path to the todo file.
#[derive(Debug)]
pub struct SaveGuard {
    path: PathBuf,
    limits: ReadLimits,
    policy: BackupPolicy,
    backed_up: bool,
}

impl SaveGuard {
    /// Create a guard for `path` with the session's read limits.
    ///
    /// This does no I/O. The baseline is supplied by the caller on every save,
    /// because the file watcher already reads the file and owns the accepted
    /// bytes. The limits are the ones the session loaded with, so a save rejects
    /// the same oversize or over-long file a reload would reject.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>, limits: ReadLimits, policy: BackupPolicy) -> Self {
        Self {
            path: path.into(),
            limits,
            policy,
            backed_up: policy == BackupPolicy::None,
        }
    }

    /// Serialize and atomically replace the file.
    ///
    /// The argument is any iterator of `&Todo`, so a caller that shares todos
    /// through `Rc<Todo>` can save without cloning the values.
    ///
    /// `expected` is the accepted baseline owned by the file watcher. A target
    /// that differs from it (including a file deleted after a non-empty
    /// baseline) refuses the save.
    ///
    /// Returns the bytes written, so the caller can adopt them as the new
    /// baseline without a second read.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::ChangedOnDisk`] when the target no longer matches
    /// `expected`, [`StoreError::Invalid`] when the text violates the file
    /// limits, and [`StoreError::Io`] for a filesystem failure. The target is
    /// untouched on every error.
    pub fn save<'a>(
        &mut self,
        todos: impl IntoIterator<Item = &'a Todo>,
        expected: &[u8],
    ) -> Result<Vec<u8>, StoreError> {
        let text = serialize_file(todos);
        validate_file_content(&text, &self.limits)?;
        validate_file_bytes(text.len() as u64, &self.limits)?;
        let bytes = text.into_bytes();

        let current = match read_current(&self.path, expected.len().saturating_add(1)) {
            Ok(current) => current,
            Err(error) => return Err(StoreError::io(&self.path, error)),
        };
        if current != expected {
            return Err(StoreError::ChangedOnDisk {
                path: self.path.clone(),
            });
        }

        if !self.backed_up {
            backup::create(&self.path, &current, self.policy)?;
            self.backed_up = true;
        }

        atomic::write_atomic(&self.path, &bytes)
            .map_err(|error| StoreError::io(&self.path, error))?;

        Ok(bytes)
    }
}

/// Read at most `limit` bytes of `path`, returning empty for a missing file.
fn read_current(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(u64::try_from(limit).unwrap_or(u64::MAX))
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Create an empty todo file if it does not exist.
///
/// Creation is exclusive, matching `createEmptyFileExclusively` in
/// `logic/todo-file-helpers.ts`: an existing file counts as already created,
/// even when it is read-only.
///
/// # Errors
///
/// Returns the operating-system error when the file cannot be created.
pub fn ensure_file(path: &Path) -> io::Result<()> {
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::{SaveGuard, ensure_file};
    use crate::backup::BackupPolicy;
    use crate::error::StoreError;
    use crate::test_support::temp_dir;
    use thar_core::{CoreError, ReadLimits, todos_from_lines};

    #[test]
    fn saves_bytes_and_updates_the_baseline() {
        let directory = temp_dir("guard-save");
        let path = directory.join("todo.txt");
        std::fs::write(&path, b"old\n").expect("seed");
        let mut guard = SaveGuard::new(&path, ReadLimits::DEFAULT, BackupPolicy::Bak);

        let written = guard
            .save(todos_from_lines(["new"]).iter(), b"old\n")
            .expect("save");
        assert_eq!(written, b"new\n");
        assert!(crate::backup::backup_path(&path).exists());
        assert_eq!(std::fs::read(&path).expect("read"), b"new\n");

        // A second save is allowed when it passes the bytes the caller adopted.
        guard
            .save(todos_from_lines(["newer"]).iter(), &written)
            .expect("save again");
        assert_eq!(std::fs::read(&path).expect("read"), b"newer\n");
    }

    #[test]
    fn refuses_an_external_edit_and_leaves_it_untouched() {
        let directory = temp_dir("guard-changed");
        let path = directory.join("todo.txt");
        std::fs::write(&path, b"old\n").expect("seed");
        let mut guard = SaveGuard::new(&path, ReadLimits::DEFAULT, BackupPolicy::None);

        std::fs::write(&path, b"external\n").expect("external edit");
        let error = guard
            .save(todos_from_lines(["mine"]).iter(), b"old\n")
            .expect_err("refused");
        assert!(matches!(error, StoreError::ChangedOnDisk { .. }));
        assert_eq!(std::fs::read(&path).expect("read"), b"external\n");
    }

    #[test]
    fn refuses_a_deleted_file_after_the_first_read() {
        let directory = temp_dir("guard-deleted");
        let path = directory.join("todo.txt");
        std::fs::write(&path, b"old\n").expect("seed");
        let mut guard = SaveGuard::new(&path, ReadLimits::DEFAULT, BackupPolicy::None);
        std::fs::remove_file(&path).expect("delete");

        let error = guard
            .save(todos_from_lines(["mine"]).iter(), b"old\n")
            .expect_err("refused");
        assert!(matches!(error, StoreError::ChangedOnDisk { .. }));
        assert!(!path.exists());
    }

    #[test]
    fn refuses_a_save_over_the_byte_limit_and_leaves_the_file_untouched() {
        let directory = temp_dir("guard-bytes");
        let path = directory.join("todo.txt");
        std::fs::write(&path, b"old\n").expect("seed");
        // The serialized list ("new\n") is four bytes, one over the limit.
        let limits = ReadLimits {
            max_file_bytes: 3,
            ..ReadLimits::DEFAULT
        };
        let mut guard = SaveGuard::new(&path, limits, BackupPolicy::None);

        let error = guard
            .save(todos_from_lines(["new"]).iter(), b"old\n")
            .expect_err("refused");
        assert!(
            matches!(
                error,
                StoreError::Invalid(CoreError::FileTooLarge {
                    actual_bytes: 4,
                    max_bytes: 3,
                })
            ),
            "{error:?}"
        );
        assert_eq!(std::fs::read(&path).expect("read"), b"old\n");
    }

    #[test]
    fn refuses_a_save_over_the_line_limit_and_leaves_the_file_untouched() {
        let directory = temp_dir("guard-line");
        let path = directory.join("todo.txt");
        std::fs::write(&path, b"old\n").expect("seed");
        let limits = ReadLimits {
            max_line_chars: 3,
            ..ReadLimits::DEFAULT
        };
        let mut guard = SaveGuard::new(&path, limits, BackupPolicy::None);

        let error = guard
            .save(todos_from_lines(["long"]).iter(), b"old\n")
            .expect_err("refused");
        assert!(
            matches!(error, StoreError::Invalid(CoreError::LineTooLong { .. })),
            "{error:?}"
        );
        assert_eq!(std::fs::read(&path).expect("read"), b"old\n");
    }

    #[test]
    fn saves_more_than_the_default_line_limit_when_the_session_limit_allows_it() {
        let directory = temp_dir("guard-many");
        let path = directory.join("todo.txt");
        let lines: Vec<String> = (0..10_001).map(|index| format!("item {index}")).collect();
        let todos = todos_from_lines(&lines);
        let limits = ReadLimits {
            max_read_todos: 20_000,
            ..ReadLimits::DEFAULT
        };
        let mut guard = SaveGuard::new(&path, limits, BackupPolicy::None);

        let written = guard.save(todos.iter(), b"").expect("save");
        assert_eq!(
            String::from_utf8(written).expect("utf8").lines().count(),
            10_001
        );
        assert_eq!(
            std::fs::read_to_string(&path)
                .expect("read")
                .lines()
                .count(),
            10_001
        );
    }

    #[test]
    fn ensure_file_creates_once_and_keeps_content() {
        let directory = temp_dir("guard-ensure");
        let path = directory.join("todo.txt");
        ensure_file(&path).expect("create");
        std::fs::write(&path, b"keep\n").expect("write");
        ensure_file(&path).expect("existing");
        assert_eq!(std::fs::read(&path).expect("read"), b"keep\n");
    }

    #[test]
    fn ensure_file_accepts_an_existing_read_only_file() {
        let directory = temp_dir("guard-ensure-readonly");
        let path = directory.join("todo.txt");
        std::fs::write(&path, b"keep\n").expect("write");
        let mut permissions = std::fs::metadata(&path).expect("metadata").permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions).expect("make read-only");

        ensure_file(&path).expect("an existing read-only file already exists");
        assert_eq!(std::fs::read(&path).expect("read"), b"keep\n");
    }
}
