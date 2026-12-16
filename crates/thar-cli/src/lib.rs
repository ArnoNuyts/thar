//! `thar-cli`: the `thar-rs` TUI binary.
//!
//! The binary opens a todo file and saves edits by default. The write path
//! creates a missing file, keeps one `<file>.bak` before the first save,
//! refuses to overwrite an external edit, and replaces the file atomically
//! through [`thar_store`]. [`file::load_with_limits`] reads and parses,
//! [`terminal`] owns the terminal, and [`sync`] watches the file for external
//! edits and owns the reload and save-blocked recovery policy (see the sync
//! design notes under `docs/rust-port/`).
//!
//! The CLI surface mirrors `logic/cli.ts` for the flags the port supports:
//! `-f/--file`, `-h/--help`, `-v/--version`, `--no-backup`,
//! `--no-update-check`, and `--`. `update` is recognized and rejected with a
//! bounded message: self-update is a distribution concern, not a feature of
//! this binary. An invalid `THAR_MAX_*` override is fatal with exit code 2,
//! matching the TypeScript `InvalidLimitError`; it never silently falls back to
//! a default.

mod cli;
mod clipboard;
pub mod file;
pub mod sync;
mod terminal;
#[cfg(any(windows, test))]
mod win_input;

use std::ffi::OsString;
use std::process::ExitCode;

use cli::{CliCommand, format_usage, parse_cli_args};
use file::{LoadedFile, error_chain, get_read_limits, load_with_limits};
use terminal::{run_tui, today_local};

/// Version printed by `thar-rs --version`.
///
/// Release builds set `THAR_BUILD_VERSION` to the npm release version so a
/// downloaded binary reports the same version as its tag. Local builds and the
/// Rust workspace keep using the crate version.
pub const VERSION: &str = match option_env!("THAR_BUILD_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

/// Entry point used by `main.rs` and the unit tests.
///
/// Arguments are the OS strings after the program name, so a non-UTF-8 todo
/// file name reaches the loader unchanged.
#[must_use]
pub fn run(args: &[OsString]) -> ExitCode {
    let command = match parse_cli_args(args) {
        Ok(command) => command,
        Err(error) => {
            eprintln!("thar-rs: {error}");
            eprintln!();
            eprintln!("{}", format_usage(VERSION));
            return ExitCode::from(2);
        }
    };

    match command {
        CliCommand::Help => {
            println!("{}", format_usage(VERSION));
            ExitCode::SUCCESS
        }
        CliCommand::Version => {
            println!("{VERSION}");
            ExitCode::SUCCESS
        }
        CliCommand::Update => {
            eprintln!("thar-rs: self-update is not supported by this build.");
            ExitCode::from(2)
        }
        CliCommand::Run { file, backup } => run_editor(file, backup),
    }
}

/// Open one todo file in the TUI.
///
/// `backup` is the policy for the session's saves.
fn run_editor(file: std::path::PathBuf, backup: thar_store::BackupPolicy) -> ExitCode {
    // Resolve the environment limits before touching the filesystem: an invalid
    // `THAR_MAX_*` override is a usage error and must not create a todo file.
    let limits = match get_read_limits() {
        Ok(limits) => limits,
        Err(error) => {
            eprintln!("thar-rs: {}", error_chain(&error));
            return ExitCode::from(2);
        }
    };

    let LoadedFile { todos, bytes } = match load_with_limits(&file, &limits) {
        Ok(loaded) => loaded,
        Err(error) => {
            // Every remaining load failure is exit 1; the environment check
            // above already handled the InvalidLimit usage error.
            eprintln!("thar-rs: {}", error_chain(&error));
            return ExitCode::from(1);
        }
    };
    let sync = crate::sync::FileSync::new(
        file.clone(),
        limits,
        bytes,
        backup,
        std::time::Instant::now(),
    );

    let today = today_local();
    let mut app = thar_tui::App::new(file, todos, today);
    match run_tui(&mut app, sync) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("thar-rs: {error}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::io;

    use thar_core::CoreError;

    use crate::file::{LoadError, error_chain};

    #[test]
    fn load_error_chain_prints_each_cause_once() {
        let io_error = LoadError::Io(io::Error::other("read failed"));
        assert_eq!(
            error_chain(&io_error),
            "Cannot read the todo file: read failed"
        );

        let validation = LoadError::Validation(CoreError::TooManyLines {
            line_count: 2,
            max_read_todos: 1,
        });
        assert_eq!(error_chain(&validation), validation.to_string());
        assert!(validation.source().is_none());
    }
}
