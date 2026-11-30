//! Typed command-line errors and their process exit codes.
//!
//! Most of the crate keeps passing plain `String` errors around. A [`CliError`]
//! only adds the *kind* at the boundaries that know it (argument validation,
//! the API-key preflight, session and model lookups, the model stream), and a
//! `String` converts into [`ErrorKind::Other`] automatically, so `?` keeps
//! working everywhere.

use std::fmt;

/// Why a command failed; decides the process exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// Anything not covered below (exit 1).
    Other,
    /// Bad arguments or a value that cannot be used (exit 2).
    Usage,
    /// Missing or rejected API key, or the keyring/vault could not be unlocked
    /// (exit 3).
    Auth,
    /// Network, HTTP or provider error from a model API (exit 4).
    Provider,
    /// Unknown conversation, model, or preset (exit 5).
    NotFound,
    /// The user pressed Ctrl-C and ended a one-shot turn (exit 130).
    Cancelled,
}

impl ErrorKind {
    /// The process exit code for this kind.
    pub const fn exit_code(self) -> u8 {
        match self {
            Self::Other => 1,
            Self::Usage => 2,
            Self::Auth => 3,
            Self::Provider => 4,
            Self::NotFound => 5,
            Self::Cancelled => 130,
        }
    }
}

/// A failure with a kind. An empty message means "already reported".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliError {
    pub kind: ErrorKind,
    pub message: String,
}

impl CliError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn usage(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Usage, message)
    }

    pub fn auth(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Auth, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::NotFound, message)
    }

    /// A one-shot turn the user stopped with Ctrl-C. The "cancelled" notice was
    /// already printed, so the message is empty and nothing more is shown.
    pub fn cancelled_turn() -> Self {
        Self::new(ErrorKind::Cancelled, "")
    }

    /// `Unknown model: <slug>`.
    pub fn unknown_model(slug: &str) -> Self {
        Self::not_found(format!("Unknown model: {slug}"))
    }

    /// `Unknown preset: <id>`.
    pub fn unknown_preset(id: &str) -> Self {
        Self::not_found(format!("Unknown preset: {id}"))
    }

    pub const fn exit_code(&self) -> u8 {
        self.kind.exit_code()
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

impl From<String> for CliError {
    fn from(message: String) -> Self {
        Self::new(ErrorKind::Other, message)
    }
}

impl From<CliError> for String {
    fn from(error: CliError) -> Self {
        error.message
    }
}

/// Classify the text of an error the model stream reported.
///
/// The engine hands errors over as `ProviderError::to_string()`; the tests
/// below build every variant and assert its classification, so a reworded
/// message fails a test instead of silently becoming exit code 1.
pub fn classify_stream_error(message: &str) -> ErrorKind {
    let lower = message.to_ascii_lowercase();
    if lower.contains("api key is missing or empty")
        || lower.contains("api key contains invalid characters")
        || lower.contains("returned http 401")
        || lower.contains("returned http 403")
        || (lower.contains("reported an error:")
            && [
                "authentication",
                "invalid api key",
                "invalid x-api-key",
                "api key not valid",
                "unauthorized",
            ]
            .iter()
            .any(|needle| lower.contains(needle)))
    {
        return ErrorKind::Auth;
    }
    if lower == "request cancelled" {
        return ErrorKind::Cancelled;
    }
    if lower.contains("returned http ")
        || lower.contains(" request failed: ")
        || lower.contains(" stream failed: ")
        || lower.ends_with(" stopped responding")
        || lower.contains(" reported an error: ")
        || lower.starts_with("could not decode the ")
        || lower.starts_with("invalid endpoint: ")
        || lower.starts_with("could not initialize the http client")
    {
        return ErrorKind::Provider;
    }
    ErrorKind::Other
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]
    use super::*;
    use relay_core::Provider;
    use relay_providers::ProviderError;

    fn kind_of(error: ProviderError) -> ErrorKind {
        classify_stream_error(&error.to_string())
    }

    #[test]
    fn exit_codes_are_stable() {
        assert_eq!(ErrorKind::Other.exit_code(), 1);
        assert_eq!(ErrorKind::Usage.exit_code(), 2);
        assert_eq!(ErrorKind::Auth.exit_code(), 3);
        assert_eq!(ErrorKind::Provider.exit_code(), 4);
        assert_eq!(ErrorKind::NotFound.exit_code(), 5);
        assert_eq!(ErrorKind::Cancelled.exit_code(), 130);
    }

    #[test]
    fn provider_errors_are_classified() {
        let provider = Provider::Anthropic;
        let status = |status| ProviderError::Status {
            provider,
            status,
            message: "nope".into(),
        };
        assert_eq!(
            kind_of(ProviderError::MissingApiKey { provider }),
            ErrorKind::Auth
        );
        assert_eq!(
            kind_of(ProviderError::InvalidApiKey { provider }),
            ErrorKind::Auth
        );
        assert_eq!(kind_of(status(401)), ErrorKind::Auth);
        assert_eq!(kind_of(status(403)), ErrorKind::Auth);
        assert_eq!(kind_of(status(429)), ErrorKind::Provider);
        assert_eq!(kind_of(status(500)), ErrorKind::Provider);
        assert_eq!(
            kind_of(ProviderError::Transport {
                provider,
                message: "connection refused".into()
            }),
            ErrorKind::Provider
        );
        assert_eq!(
            kind_of(ProviderError::Stream {
                provider,
                message: "reset".into()
            }),
            ErrorKind::Provider
        );
        assert_eq!(
            kind_of(ProviderError::Timeout { provider }),
            ErrorKind::Provider
        );
        assert_eq!(
            kind_of(ProviderError::Remote {
                provider,
                message: "overloaded".into()
            }),
            ErrorKind::Provider
        );
        assert_eq!(
            kind_of(ProviderError::Remote {
                provider,
                message: "authentication_error: invalid x-api-key".into()
            }),
            ErrorKind::Auth
        );
        assert_eq!(
            kind_of(ProviderError::Decode {
                provider,
                message: "eof".into()
            }),
            ErrorKind::Provider
        );
        assert_eq!(
            kind_of(ProviderError::InvalidEndpoint("ftp://x".into())),
            ErrorKind::Provider
        );
        assert_eq!(
            kind_of(ProviderError::Client("tls".into())),
            ErrorKind::Provider
        );
        assert_eq!(kind_of(ProviderError::Cancelled), ErrorKind::Cancelled);
    }

    #[test]
    fn unrelated_messages_are_other() {
        assert_eq!(
            classify_stream_error("could not save the response: disk full"),
            ErrorKind::Other
        );
        assert_eq!(classify_stream_error(""), ErrorKind::Other);
    }

    #[test]
    fn strings_convert_to_other_and_back() {
        let error: CliError = "boom".to_owned().into();
        assert_eq!(error.kind, ErrorKind::Other);
        assert_eq!(String::from(error), "boom");
        assert_eq!(CliError::unknown_model("x").exit_code(), 5);
        assert_eq!(CliError::unknown_preset("x").exit_code(), 5);
        assert_eq!(CliError::usage("x").exit_code(), 2);
        assert_eq!(CliError::auth("x").exit_code(), 3);
        let cancelled = CliError::cancelled_turn();
        assert_eq!(cancelled.exit_code(), 130);
        assert!(cancelled.message.is_empty());
    }
}
