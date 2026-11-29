//! Error type for `mtui-config`.
//!
//! Loading is **lenient** by design (see [`crate::Config::load`]): a missing or
//! malformed file is logged, skipped and defaulted, never hard-failing startup.
//! [`ConfigError`] therefore surfaces only from the *internal* single-file read
//! helper, but stays a proper typed error so a caller wanting strict behaviour
//! (a future `--strict-config`) can opt in.

use std::path::PathBuf;

use thiserror::Error;

/// An error reading or parsing a single config file.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ConfigError {
    /// The config file could not be read from disk.
    #[error("failed to read config file {path}: {source}")]
    Io {
        /// The offending path.
        path: PathBuf,
        /// The underlying I/O error.
        source: std::io::Error,
    },

    /// The config file was not valid TOML (or violated the expected schema).
    #[error("failed to parse config file {path}: {source}")]
    Toml {
        /// The offending path.
        path: PathBuf,
        /// The underlying TOML deserialisation error.
        source: toml::de::Error,
    },

    /// The config file was not valid TOML (or violated the expected schema).
    /// Never quotes the file's text, which may hold a secret.
    #[error("failed to parse config file {path}{}: {reason}", position.map(|p| format!(" at {p}")).unwrap_or_default())]
    TomlAt {
        /// The offending path.
        path: PathBuf,
        /// Where the mistake is, when known.
        position: Option<Position>,
        /// Why the file was rejected.
        reason: String,
    },
}

/// A 1-based line and column (in characters) in a config file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    /// The line.
    pub line: usize,
    /// The column.
    pub column: usize,
}

impl std::fmt::Display for Position {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "line {}, column {}", self.line, self.column)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_error_message_names_path() {
        let err = ConfigError::Io {
            path: PathBuf::from("/nope.toml"),
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "boom"),
        };
        let msg = err.to_string();
        assert!(msg.contains("/nope.toml"), "got: {msg}");
        assert!(msg.contains("boom"), "got: {msg}");
    }

    #[test]
    fn toml_error_message_names_path() {
        let de_err = toml::from_str::<toml::Table>("= not valid").unwrap_err();
        let err = ConfigError::Toml {
            path: PathBuf::from("/bad.toml"),
            source: de_err,
        };
        assert!(err.to_string().contains("/bad.toml"));
    }

    #[test]
    fn toml_at_error_message_names_path_and_position_when_known() {
        let err = |position| ConfigError::TomlAt {
            path: PathBuf::from("/bad.toml"),
            position,
            reason: "boom".to_owned(),
        };
        assert_eq!(
            err(Some(Position { line: 2, column: 9 })).to_string(),
            "failed to parse config file /bad.toml at line 2, column 9: boom"
        );
        assert_eq!(
            err(None).to_string(),
            "failed to parse config file /bad.toml: boom"
        );
    }
}
