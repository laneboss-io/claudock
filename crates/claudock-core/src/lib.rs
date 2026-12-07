//! Shared, platform-neutral Claudock kernel.
//!
//! The public types in this crate mirror the on-disk JSON schemas, Keychain
//! service naming, locking protocols, and error semantics used by the macOS
//! Swift application and cross-platform CLI.

pub mod analytics;
pub mod credentials;
pub mod credit;
pub mod credit_launch;
pub mod endpoint_launch;
pub mod launch;
pub mod oauth;
pub mod policy;
pub mod profile;
pub mod secrets;
pub mod shell;
pub mod swap;
pub mod usage;

pub use analytics::{
    AnalyticsSnapshot, CachedRecord, CalendarTimeZone, DailyTokens, ProfileTokens,
    SHARED_PROFILE_COMMAND, SessionAnalytics, SessionAnalyticsCache, SessionRecord, TokenTotals,
};
pub use credentials::{
    CredentialSource, CredentialStore, Credentials, StoredCredentials, SubscriptionPlan,
};
pub use credit::{
    APICreditAdjustment, APICreditAmount, APICreditError, APICreditEvents, APICreditRequest,
    APICreditStatus, APICreditStore, CreditDecimal,
};
pub use credit_launch::{
    APICreditCapture, APICreditLaunch, APICreditLaunchError, APICreditReceiver,
};
pub use endpoint_launch::{
    ClaudeCommandLine, ClaudeOption, EndpointLaunch, EndpointLaunchError, EndpointSession,
    EndpointSessionError, EndpointSessionOutcome, SessionRequest, SettingsOverride, StrictJSON,
    is_telemetry_key,
};
pub use launch::{CLEARED_ENVIRONMENT, LaunchCommand};
pub use oauth::{
    ClaudeCredentialLock, CredentialRefresher, OAuthRefresh, OAuthRefreshResult,
    RefreshAttemptStore, RefreshDependencies,
};
pub use policy::{
    CLAUDE_EXECUTABLE_KEY, ClaudeExecutable, InferenceTokenPolicy, InferenceTokenPolicyError,
    LaunchCredential, PREFERENCES_DOMAIN, REQUIRE_INFERENCE_TOKEN_KEY,
};
pub use profile::{
    CANONICAL_DIRECTORIES, EndpointConfiguration, EndpointError, ManagementError,
    PreparedWorkspace, Profile, ProfileAuthKind, ProfileDiscovery, ProfileManager, ProfileStore,
    SharedProfileWorkspace, SharedWorkspaceSyncOptions, SharedWorkspaceSyncReport,
    SubscriptionConfiguration, VertexConfiguration, is_excluded_from_workspace_sharing,
};
pub use secrets::{
    APIKeyError, APIKeyStore, ConsoleAPIKey, ConsoleLogin, ConsoleLoginError, EndpointAPIKey,
    EndpointKeyError, EndpointKeyStore, MintAccountIdentity, MintToken, MintTokenError,
    MintTokenFlow, MintTokenProvenance, MintTokenStatus, MintTokenStore, ProfileKeychainItem,
    ProfileKeychainItemKind, ProfileKeychainItems, ProfileKeychainLookup, is_control_or_format,
};
pub use shell::{ShellIntegration, ShellIntegrationError};
pub use swap::{SwapError, SwapOptions, SwapPlan, parse_swap_args, plan_swap, plan_swap_with};
pub use usage::{
    AccountAvailability, UsageCache, UsageCacheContents, UsageCacheEntry, UsageClient,
    UsageDisplayWindows, UsageFetcher, UsageHeadroom, UsageReading, UsageResult, UsageRow,
    UsageSnapshot, UsageWindow,
};

use std::fmt;

/// Kernel version used in HTTP User-Agent headers and CLI version output.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Single-quote a value for POSIX / zsh shells, matching `LaunchCommand.quote` in Swift.
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Errors intentionally avoid embedding secret values or HTTP response bodies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MonitorError {
    NoCredentials,
    KeychainLocked,
    Expired,
    Unauthorized,
    RateLimited(Option<chrono::DateTime<chrono::Utc>>),
    Network,
    InvalidResponse,
    Server(u16),
    Unsupported(String),
    LoginRequired,
    PermissionDenied,
    RefreshBusy,
    CredentialChanged,
    CredentialWriteFailed,
    RefreshFailed,
    RefreshUncertain,
    UsageBusy,
    Io(String),
}

impl MonitorError {
    /// Stable machine-readable error code for FFI and JSON envelopes.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoCredentials => "no_credentials",
            Self::KeychainLocked => "keychain_locked",
            Self::Expired => "expired",
            Self::Unauthorized => "unauthorized",
            Self::RateLimited(_) => "rate_limited",
            Self::Network => "network",
            Self::InvalidResponse => "invalid_response",
            Self::Server(_) => "server",
            Self::Unsupported(_) => "unsupported",
            Self::LoginRequired => "login_required",
            Self::PermissionDenied => "permission_denied",
            Self::RefreshBusy => "refresh_busy",
            Self::CredentialChanged => "credential_changed",
            Self::CredentialWriteFailed => "credential_write_failed",
            Self::RefreshFailed => "refresh_failed",
            Self::RefreshUncertain => "refresh_uncertain",
            Self::UsageBusy => "usage_busy",
            Self::Io(_) => "io",
        }
    }
}

impl fmt::Display for MonitorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoCredentials => f.write_str("Sign in to this Claude profile to see usage."),
            Self::KeychainLocked => {
                f.write_str("Keychain access unavailable. Unlock your Mac and refresh.")
            }
            Self::Expired => f.write_str(
                "Access token expired. Open Claudock or this Claude profile to renew it.",
            ),
            Self::Unauthorized => f.write_str(
                "Claude rejected the renewed access token. Open this profile to check its login.",
            ),
            Self::RateLimited(_) => {
                f.write_str("Claude is limiting requests. Refresh will retry after a cooldown.")
            }
            Self::Network => f.write_str("Cannot reach Claude. Keeping the last reading."),
            Self::InvalidResponse => {
                f.write_str("Claude returned an unrecognized usage response.")
            }
            Self::Server(code) => write!(f, "Claude usage is unavailable (HTTP {code})."),
            Self::Unsupported(note) => f.write_str(note),
            Self::LoginRequired => {
                f.write_str("This login cannot be renewed. Re-login in Manage profiles.")
            }
            Self::PermissionDenied => f.write_str(
                "This credential cannot read usage. Check the account's access in Claude Code.",
            ),
            Self::RefreshBusy => f.write_str(
                "Credential update is busy. Try again or open this profile in Claude Code.",
            ),
            Self::CredentialChanged => {
                f.write_str("Credentials changed during renewal. Refresh to read the current login.")
            }
            Self::CredentialWriteFailed => f.write_str(
                "Could not update saved credentials. Unlock Keychain or open this profile in Claude Code.",
            ),
            Self::RefreshFailed => f.write_str(
                "Could not renew the access token. Claudock will retry after a cooldown.",
            ),
            Self::RefreshUncertain => f.write_str(
                "The last renewal could not be confirmed. Open this profile in Claude Code or re-login.",
            ),
            Self::UsageBusy => {
                f.write_str("Another Claudock process is reading usage. Try again in a moment.")
            }
            Self::Io(note) => f.write_str(note),
        }
    }
}

impl std::error::Error for MonitorError {}

impl From<std::io::Error> for MonitorError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value.to_string())
    }
}

impl From<serde_json::Error> for MonitorError {
    fn from(value: serde_json::Error) -> Self {
        Self::Io(value.to_string())
    }
}
