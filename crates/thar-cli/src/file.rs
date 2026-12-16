//! File loading with the app's existing limits.
//!
//! A missing path is created exclusively and read once more, matching
//! `readTodosFromFile` in `logic/todo-file-helpers.ts`. The write path lives in
//! `thar-store` and `thar-cli`.
//!
//! The byte limit is enforced on the capped read and again against the decoded
//! text. Line count, line length and control characters are enforced by
//! [`thar_core::parse_file`] with the same typed errors the Ink app maps to
//! `TodoFileValidationError`. Decoding is lossy, so invalid UTF-8 becomes
//! `U+FFFD`, exactly like `String::from_utf8_lossy` on the Node side.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use thar_core::{CoreError, ReadLimits, Todo, parse_file, validate_file_bytes};

/// Environment variable names, matching `logic/limits.ts`.
const MAX_FILE_BYTES: &str = "THAR_MAX_FILE_BYTES";
const MAX_READ_TODOS: &str = "THAR_MAX_READ_TODOS";
const MAX_LINE_CHARS: &str = "THAR_MAX_LINE_CHARS";

/// Largest integer the TypeScript parser accepts (`Number.MAX_SAFE_INTEGER`).
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// Why a file could not be loaded.
#[derive(Debug)]
pub enum LoadError {
    /// The file is too large, has too many lines, or contains a rejected
    /// character.
    Validation(CoreError),
    /// An environment override was not a positive integer.
    InvalidLimit(&'static str),
    /// The path could not be read.
    Io(io::Error),
    /// A missing file could not be created.
    Create(io::Error),
}

impl core::fmt::Display for LoadError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Validation(error) => write!(formatter, "{error}"),
            Self::InvalidLimit(name) => write!(
                formatter,
                "Invalid {name}: expected a positive integer. \
                 Fix the environment variable or unset it to use the default."
            ),
            Self::Io(_) => write!(formatter, "Cannot read the todo file"),
            Self::Create(_) => write!(formatter, "Cannot create the todo file"),
        }
    }
}

impl std::error::Error for LoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Validation(error) => error.source(),
            Self::InvalidLimit(_) => None,
            Self::Io(error) | Self::Create(error) => Some(error),
        }
    }
}

impl From<CoreError> for LoadError {
    fn from(error: CoreError) -> Self {
        Self::Validation(error)
    }
}

/// Format an error with its source chain separated by `: `.
pub(crate) fn error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

/// A loaded file and the exact bytes it came from.
#[derive(Debug)]
pub struct LoadedFile {
    /// Parsed todos in load order.
    pub todos: Vec<Todo>,
    /// The exact bytes that were parsed; the initial accepted bytes for
    /// [`crate::sync::FileSync`] (see [`crate::sync::FileSync::new`]).
    pub bytes: Vec<u8>,
}

/// Read and parse `path` with explicit limits.
///
/// A missing file is created exclusively with [`thar_store::ensure_file`] and
/// read once more, matching `readTodosFromFile` in
/// `logic/todo-file-helpers.ts`.
///
/// # Errors
///
/// Returns [`LoadError`] for a real read failure, a failed create, or a file
/// that violates the read limits.
pub fn load_with_limits(path: &Path, limits: &ReadLimits) -> Result<LoadedFile, LoadError> {
    let bytes = match read_bytes(path, limits) {
        Ok(bytes) => bytes,
        Err(LoadError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            thar_store::ensure_file(path).map_err(LoadError::Create)?;
            read_bytes(path, limits)?
        }
        Err(error) => return Err(error),
    };
    Ok(LoadedFile {
        todos: parse_bytes(&bytes, limits)?,
        bytes,
    })
}

/// Read the bytes of `path`, enforcing the byte limit, without decoding.
///
/// The reload path uses this so it can hold the exact bytes it parsed;
/// [`load_with_limits`] is this plus creation on `NotFound` and
/// [`parse_bytes`]. A missing file stays an error here: unlike the initial
/// load, a delete after startup must not silently become an empty list.
///
/// # Errors
///
/// Returns [`LoadError::Io`] for a read failure and [`LoadError::Validation`]
/// when the file is larger than `limits.max_file_bytes`.
pub(crate) fn read_bytes(path: &Path, limits: &ReadLimits) -> Result<Vec<u8>, LoadError> {
    let mut file = File::open(path).map_err(LoadError::Io)?;

    // Read one byte past the limit instead of trusting `metadata().len()`: a
    // FIFO or a growing file reports a small (or zero) length, and a stat ->
    // read race must not turn into an unbounded allocation. `take` caps the
    // buffer even when the file keeps growing underneath us.
    let limit = limits.max_file_bytes;
    let mut bytes = Vec::new();
    file.by_ref()
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(LoadError::Io)?;

    if bytes.len() as u64 > limit {
        // Report the real size when the file's metadata can still tell it;
        // otherwise the capped length is the only bound available.
        let actual = file
            .metadata()
            .map(|metadata| metadata.len())
            .unwrap_or(bytes.len() as u64)
            .max(bytes.len() as u64);
        return Err(CoreError::FileTooLarge {
            actual_bytes: actual,
            max_bytes: limit,
        }
        .into());
    }

    Ok(bytes)
}

/// Decode and parse bytes read from a todo file.
///
/// Decoding is lossy, so invalid UTF-8 becomes `U+FFFD`, exactly like
/// `String::from_utf8_lossy` on the Node side. The byte limit is checked again
/// against the decoded text, because a lossy decode can grow past the on-disk
/// byte count and `Buffer.byteLength(data, "utf8")` in the TypeScript reader
/// measures the decoded text.
///
/// # Errors
///
/// Returns [`LoadError::Validation`] for a byte/line/character limit violation.
pub(crate) fn parse_bytes(bytes: &[u8], limits: &ReadLimits) -> Result<Vec<Todo>, LoadError> {
    let text = String::from_utf8_lossy(bytes);
    validate_file_bytes(text.len() as u64, limits)?;
    Ok(parse_file(&text, limits)?)
}

/// Resolve the read limits from the process environment.
///
/// The names and defaults match `logic/limits.ts`. An invalid override is
/// fatal, exactly like the TypeScript `InvalidLimitError`; the caller maps
/// [`LoadError::InvalidLimit`] to exit code 2 rather than silently falling
/// back to a default the user did not ask for.
///
/// # Errors
///
/// Returns [`LoadError::InvalidLimit`] for the first override that is not a
/// positive safe integer.
pub fn get_read_limits() -> Result<ReadLimits, LoadError> {
    read_limits_from(|name| {
        std::env::var_os(name).map(|value| value.to_string_lossy().into_owned())
    })
}

/// Resolve the read limits from an arbitrary variable lookup.
///
/// `lookup` returns the raw value for a name, or `None` when it is unset.
/// Tests use this to pin the parser without mutating the process environment.
///
/// # Errors
///
/// Returns [`LoadError::InvalidLimit`] for the first override that is not a
/// positive safe integer.
pub fn read_limits_from<F>(lookup: F) -> Result<ReadLimits, LoadError>
where
    F: Fn(&str) -> Option<String>,
{
    let max_file_bytes = parse_limit(&lookup, MAX_FILE_BYTES, ReadLimits::DEFAULT.max_file_bytes)?;
    let max_read_todos = parse_limit(
        &lookup,
        MAX_READ_TODOS,
        ReadLimits::DEFAULT.max_read_todos as u64,
    )?;
    let max_line_chars = parse_limit(
        &lookup,
        MAX_LINE_CHARS,
        ReadLimits::DEFAULT.max_line_chars as u64,
    )?;

    Ok(ReadLimits {
        max_file_bytes,
        max_read_todos: usize::try_from(max_read_todos)
            .map_err(|_| LoadError::InvalidLimit(MAX_READ_TODOS))?,
        max_line_chars: usize::try_from(max_line_chars)
            .map_err(|_| LoadError::InvalidLimit(MAX_LINE_CHARS))?,
    })
}

fn parse_limit<F>(lookup: &F, name: &'static str, fallback: u64) -> Result<u64, LoadError>
where
    F: Fn(&str) -> Option<String>,
{
    let Some(raw) = lookup(name) else {
        return Ok(fallback);
    };

    // Deliberately avoid echoing the raw value: it is environment input and
    // may itself contain control characters.
    if !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(LoadError::InvalidLimit(name));
    }

    let value = raw
        .parse::<u64>()
        .map_err(|_| LoadError::InvalidLimit(name))?;

    if value == 0 || value > MAX_SAFE_INTEGER {
        return Err(LoadError::InvalidLimit(name));
    }

    Ok(value)
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::io;

    use thar_core::CoreError;

    use super::LoadError;

    #[test]
    fn source_exposes_wrapped_errors() {
        let validation = LoadError::Validation(CoreError::TooManyLines {
            line_count: 2,
            max_read_todos: 1,
        });
        assert!(validation.source().is_none());
        assert_eq!(
            validation.to_string(),
            CoreError::TooManyLines {
                line_count: 2,
                max_read_todos: 1,
            }
            .to_string()
        );

        let io_error = LoadError::Io(io::Error::other("read failed"));
        assert_eq!(io_error.to_string(), "Cannot read the todo file");
        assert_eq!(
            io_error.source().expect("io source").to_string(),
            "read failed"
        );

        let create_error = LoadError::Create(io::Error::other("create failed"));
        assert_eq!(create_error.to_string(), "Cannot create the todo file");
        assert_eq!(
            create_error.source().expect("create source").to_string(),
            "create failed"
        );

        assert!(
            LoadError::InvalidLimit("THAR_MAX_FILE_BYTES")
                .source()
                .is_none()
        );
    }
}
