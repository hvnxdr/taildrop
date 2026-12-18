//! Semantic CLI errors and exit codes.

use std::fmt;

use anyhow::Error;

/// Semantic classification of a CLI failure, mapped to a stable process exit code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitCodeKind {
    #[allow(dead_code)]
    Success,
    General,
    Usage,
    Unreachable,
    Rejected,
    Timeout,
    Unavailable,
}

impl ExitCodeKind {
    pub fn exit_code(self) -> i32 {
        match self {
            ExitCodeKind::Success => 0,
            ExitCodeKind::General => 1,
            ExitCodeKind::Usage => 2,
            ExitCodeKind::Unreachable => 3,
            ExitCodeKind::Rejected => 4,
            ExitCodeKind::Timeout => 5,
            ExitCodeKind::Unavailable => 6,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            ExitCodeKind::Success => "ok",
            ExitCodeKind::General => "error",
            ExitCodeKind::Usage => "usage_error",
            ExitCodeKind::Unreachable => "peer_unreachable",
            ExitCodeKind::Rejected => "offer_rejected",
            ExitCodeKind::Timeout => "timeout",
            ExitCodeKind::Unavailable => "unavailable",
        }
    }
}

/// An error surfaced to the user with a semantic exit code and an optional hint.
#[derive(Debug)]
pub struct CliError {
    kind: ExitCodeKind,
    message: String,
    hint: Option<String>,
}

impl CliError {
    fn new(kind: ExitCodeKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            hint: None,
        }
    }

    pub fn general(err: impl std::fmt::Display) -> Self {
        Self::new(ExitCodeKind::General, format!("{err:#}"))
    }

    pub fn usage(msg: impl Into<String>) -> Self {
        Self::new(ExitCodeKind::Usage, msg)
    }

    pub fn unreachable(msg: impl Into<String>) -> Self {
        Self::new(ExitCodeKind::Unreachable, msg)
    }

    pub fn rejected(msg: impl Into<String>) -> Self {
        Self::new(ExitCodeKind::Rejected, msg)
    }

    pub fn timeout(msg: impl Into<String>) -> Self {
        Self::new(ExitCodeKind::Timeout, msg)
    }

    #[allow(dead_code)]
    pub fn unavailable(msg: impl Into<String>) -> Self {
        Self::new(ExitCodeKind::Unavailable, msg)
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn exit_code(&self) -> i32 {
        self.kind.exit_code()
    }

    pub fn code(&self) -> &'static str {
        self.kind.code()
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn hint(&self) -> Option<&str> {
        self.hint.as_deref()
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)?;
        if let Some(hint) = &self.hint {
            write!(f, " (hint: {hint})")?;
        }
        Ok(())
    }
}

impl std::error::Error for CliError {}

impl From<Error> for CliError {
    fn from(err: Error) -> Self {
        CliError::general(err)
    }
}

impl From<std::io::Error> for CliError {
    fn from(err: std::io::Error) -> Self {
        CliError::general(Error::new(err))
    }
}

pub type CliResult<T = ()> = Result<T, CliError>;
