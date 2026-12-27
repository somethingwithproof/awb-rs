// SPDX-FileCopyrightText: 2026 Thomas Vincent <thomasvincent@gmail.com>
// SPDX-License-Identifier: MIT

use awb_domain::types::RevisionId;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum MwApiError {
    #[error("HTTP error: {status} {url}")]
    Http {
        status: u16,
        url: String,
        body: String,
    },

    #[error("maxlag exceeded: retry after {retry_after}s")]
    MaxLag { retry_after: u64 },

    #[error("Rate limited (429): retry after {retry_after}s")]
    RateLimited { retry_after: u64 },

    #[error("{cause}; the server asked for more than the {limit}s limit, not retrying")]
    RetryAfterTooLong { cause: Box<MwApiError>, limit: u64 },

    #[error("Service unavailable (503)")]
    ServiceUnavailable,

    #[error("Edit conflict: the same text has changed since revision {}", base_rev.0)]
    EditConflict { base_rev: RevisionId },

    #[error("An answer from the wiki was lost, so the edit may have been saved. Then: {0}")]
    EditUnconfirmed(Box<MwApiError>),

    #[error("Token expired, refresh needed")]
    BadToken,

    #[error("API error: {code} — {info}")]
    ApiError { code: String, info: String },

    #[error("Auth failed: {reason}")]
    AuthError { reason: String },

    #[error("Deserialization: {0}")]
    Deserialize(#[from] serde_json::Error),

    #[error("Network: {0}")]
    Network(#[from] reqwest::Error),

    #[error("Timeout after {0:?}")]
    Timeout(std::time::Duration),
}

impl MwApiError {
    /// The server asked for a pause that has not been waited out, so the caller
    /// must not go on to its next request.
    pub fn is_server_delay(&self) -> bool {
        match self {
            Self::MaxLag { .. } | Self::RateLimited { .. } | Self::RetryAfterTooLong { .. } => true,
            Self::EditUnconfirmed(cause) => cause.is_server_delay(),
            _ => false,
        }
    }

    /// No edit of this account can succeed for now, so the caller must stop.
    pub fn is_account_failure(&self) -> bool {
        match self {
            Self::ApiError { code, .. } => {
                code == "assertuserfailed" || code == "readonly" || code.contains("blocked")
            }
            Self::EditUnconfirmed(cause) => cause.is_account_failure(),
            _ => false,
        }
    }

    /// The wiki refuses to edit this page, which says nothing about other pages.
    pub fn is_page_failure(&self) -> bool {
        matches!(self, Self::ApiError { code, .. }
            if matches!(code.as_str(), "protectedpage" | "cascadeprotected" | "missingtitle"))
    }

    /// The wiki may have saved the edit although this error came back.
    pub fn is_edit_outcome_unknown(&self) -> bool {
        match self {
            Self::Http { .. }
            | Self::ServiceUnavailable
            | Self::Deserialize(_)
            | Self::Network(_)
            | Self::Timeout(_)
            | Self::EditUnconfirmed(_) => true,
            Self::ApiError { code, .. } => code.starts_with("internal_api_error"),
            _ => false,
        }
    }

    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::MaxLag { .. }
                | Self::RateLimited { .. }
                | Self::ServiceUnavailable
                | Self::BadToken
                | Self::Network(_)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_only_waits_the_server_asked_for_are_server_delays() {
        let rate_limited = MwApiError::RateLimited { retry_after: 2 };
        assert!(MwApiError::MaxLag { retry_after: 2 }.is_server_delay());
        assert!(rate_limited.is_server_delay());
        assert!(
            MwApiError::RetryAfterTooLong {
                cause: Box::new(rate_limited),
                limit: 300,
            }
            .is_server_delay()
        );
        assert!(!MwApiError::ServiceUnavailable.is_server_delay());
        assert!(!MwApiError::BadToken.is_server_delay());
    }

    #[test]
    fn test_account_failures() {
        for (code, expected) in [
            ("assertuserfailed", true),
            ("blocked", true),
            ("autoblocked", true),
            ("readonly", true),
            ("protectedpage", false),
            ("missingtitle", false),
        ] {
            let error = MwApiError::ApiError {
                code: code.to_string(),
                info: String::new(),
            };
            assert_eq!(error.is_account_failure(), expected, "{code}");
        }
    }
}
