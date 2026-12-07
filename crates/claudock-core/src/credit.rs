use crate::profile::{Profile, ProfileStore, hex_lower};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use fs2::FileExt;
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::ops::{Add, Sub};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration as StdDuration, Instant};
use uuid::Uuid;

const SCALE: i128 = 1_000_000_000_000_000_000; // 10^18 (attodollars)
const CENTS_DIV: i128 = 10_000_000_000_000_000; // 10^16
const MAXIMUM_CREDIT_USD: i128 = 1_000_000 * SCALE;
const SHORTFALL_EPSILON: i128 = 1_000_000_000; // 0.000000001 USD = 10^9 attodollars

const LEDGER_FILE_NAME: &str = "api-credit.json";
const LEDGER_LOCK_NAME: &str = ".api-credit-lock";
const MAXIMUM_LEDGER_BYTES: usize = 32 * 1_048_576;
const LOCK_WAIT: StdDuration = StdDuration::from_secs(5);
const START_SLACK_MS: i64 = 1_000;
const UNCAPTURED_START_WINDOW_MS: i64 = 10_000;
const DURATION_SLACK_SECS: f64 = 2.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum APICreditError {
    InvalidAmount,
    SubscriptionProfile(String),
    EndpointProfile(String),
    LedgerUnreadable,
    LedgerUnavailable,
    LedgerBusy,
    LedgerFull,
    LedgerWriteFailed,
}

impl APICreditError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidAmount => "invalid_amount",
            Self::SubscriptionProfile(_) => "subscription_profile",
            Self::EndpointProfile(_) => "endpoint_profile",
            Self::LedgerUnreadable => "ledger_unreadable",
            Self::LedgerUnavailable => "ledger_unavailable",
            Self::LedgerBusy => "ledger_busy",
            Self::LedgerFull => "ledger_full",
            Self::LedgerWriteFailed => "ledger_write_failed",
        }
    }
}

impl fmt::Display for APICreditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidAmount => f.write_str(
                "Enter the credit in US dollars, such as 200 or 187.42: from 0 to 1,000,000, with at most two decimals.",
            ),
            Self::SubscriptionProfile(name) => write!(
                f,
                "'{name}' is a Claude subscription profile. Credit applies only to Console API-key profiles and Console-login profiles, added with 'claudock profile add NAME --api-key' or '--console'."
            ),
            Self::EndpointProfile(name) => write!(
                f,
                "'{name}' uses a third-party endpoint, billed per token by the provider. Credit applies only to Console API-key profiles and Console-login profiles."
            ),
            Self::LedgerUnreadable => f.write_str(
                "The Console credit ledger (api-credit.json in Claudock's Application Support folder) is unreadable. Set the credit again to start a new one; the unreadable file is kept beside it.",
            ),
            Self::LedgerUnavailable => {
                f.write_str("Claudock could not read the Console credit ledger just now. Try again.")
            }
            Self::LedgerBusy => f.write_str(
                "Another Claudock process is updating the Console credit ledger. Try again.",
            ),
            Self::LedgerFull => f.write_str(
                "The Console credit ledger is full. Set the credit again from the Console balance to start over.",
            ),
            Self::LedgerWriteFailed => {
                f.write_str("Claudock could not save the Console credit ledger.")
            }
        }
    }
}

impl std::error::Error for APICreditError {}

/// Exact base-10 fixed-point decimal (scale `10^-18`) eliminating binary floating-point drift.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Hash)]
pub struct CreditDecimal(i128);

impl CreditDecimal {
    pub const ZERO: Self = Self(0);
    pub const MAXIMUM: Self = Self(MAXIMUM_CREDIT_USD);

    pub fn from_f64_shortest(value: f64) -> Option<Self> {
        if !value.is_finite() {
            return None;
        }
        // Rust's Display for f64 formats the exact shortest decimal representation (no exponent).
        Self::parse_exact(&value.to_string())
    }

    pub fn parse_exact(text: &str) -> Option<Self> {
        let s = text.trim();
        if s.is_empty() {
            return None;
        }
        let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
            (true, r)
        } else if let Some(r) = s.strip_prefix('+') {
            (false, r)
        } else {
            (false, s)
        };
        let (mantissa_str, exp_shift): (&str, i32) = match rest.find(['e', 'E']) {
            Some(idx) => {
                let exp: i32 = rest[idx + 1..].parse().ok()?;
                (&rest[..idx], exp)
            }
            None => (rest, 0),
        };
        let (int_part, frac_part) = match mantissa_str.split_once('.') {
            Some((a, b)) => (a, b),
            None => (mantissa_str, ""),
        };
        if (int_part.is_empty() && frac_part.is_empty())
            || !int_part.bytes().all(|b| b.is_ascii_digit())
            || !frac_part.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }

        // Collect all digits without leading/trailing assumptions and apply decimal shift.
        let mut digits = String::with_capacity(int_part.len() + frac_part.len());
        digits.push_str(int_part);
        digits.push_str(frac_part);
        let scale_shift: i32 = 18 + exp_shift - (frac_part.len() as i32);

        let trimmed = digits.trim_start_matches('0');
        if trimmed.is_empty() {
            return Some(Self::ZERO);
        }

        let mut scaled: i128 = 0;
        if scale_shift >= 0 {
            for b in trimmed.bytes() {
                scaled = scaled.checked_mul(10)?.checked_add((b - b'0') as i128)?;
            }
            for _ in 0..scale_shift {
                scaled = scaled.checked_mul(10)?;
            }
        } else {
            let drop = (-scale_shift) as usize;
            if drop >= trimmed.len() {
                return Some(Self::ZERO);
            }
            let keep = &trimmed[..trimmed.len() - drop];
            for b in keep.bytes() {
                scaled = scaled.checked_mul(10)?.checked_add((b - b'0') as i128)?;
            }
        }
        Some(Self(if neg { scaled.checked_neg()? } else { scaled }))
    }

    pub fn to_f64(self) -> f64 {
        self.to_string().parse::<f64>().unwrap_or(0.0)
    }

    pub fn is_zero(self) -> bool {
        self.0 == 0
    }

    pub fn is_positive(self) -> bool {
        self.0 > 0
    }

    pub fn max_zero(self) -> Self {
        Self(self.0.max(0))
    }

    pub fn scaled_raw(self) -> i128 {
        self.0
    }

    /// Formats with 2 decimal places rounded half-up (away from zero for positives).
    pub fn format_fixed_2(self, grouping: bool) -> String {
        let neg = self.0 < 0;
        let abs = self.0.unsigned_abs();
        let div = CENTS_DIV as u128;
        let q = abs / div;
        let r = abs % div;
        let cents = q + u128::from(r >= div / 2);
        format_cents(cents, neg, grouping)
    }
}

impl Add for CreditDecimal {
    type Output = Self;
    fn add(self, rhs: Self) -> Self::Output {
        Self(self.0.saturating_add(rhs.0))
    }
}

impl Sub for CreditDecimal {
    type Output = Self;
    fn sub(self, rhs: Self) -> Self::Output {
        Self(self.0.saturating_sub(rhs.0))
    }
}

impl fmt::Display for CreditDecimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 < 0 {
            f.write_str("-")?;
        }
        let abs = self.0.unsigned_abs();
        let scale = SCALE as u128;
        let whole = abs / scale;
        let frac = abs % scale;
        if frac == 0 {
            write!(f, "{whole}")
        } else {
            let frac_str = format!("{frac:018}");
            let trimmed = frac_str.trim_end_matches('0');
            write!(f, "{whole}.{trimmed}")
        }
    }
}

impl fmt::Debug for CreditDecimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CreditDecimal({self})")
    }
}

fn format_cents(cents: u128, negative: bool, grouping: bool) -> String {
    let whole_val = cents / 100;
    let frac_val = cents % 100;
    let whole_raw = whole_val.to_string();
    let whole = if grouping && whole_raw.len() > 3 {
        let mut out = String::with_capacity(whole_raw.len() + whole_raw.len() / 3);
        for (idx, ch) in whole_raw.chars().enumerate() {
            let rem = whole_raw.len() - idx;
            if idx > 0 && rem.is_multiple_of(3) {
                out.push(',');
            }
            out.push(ch);
        }
        out
    } else {
        whole_raw
    };
    if negative && cents > 0 {
        format!("-{whole}.{frac_val:02}")
    } else {
        format!("{whole}.{frac_val:02}")
    }
}

pub struct APICreditAmount;

impl APICreditAmount {
    pub const MAXIMUM: CreditDecimal = CreditDecimal::MAXIMUM;

    /// Digits with up to 2 decimals, from 0 to 1,000,000. Signs, exponents, separators,
    /// currency symbols, and surrounding whitespace are refused.
    pub fn parse(text: &str) -> Result<CreditDecimal, APICreditError> {
        static AMOUNT_RE: OnceLock<Regex> = OnceLock::new();
        let re = AMOUNT_RE
            .get_or_init(|| Regex::new(r"^[0-9]+(?:\.[0-9]{1,2})?$").expect("valid regex"));
        if text.len() > 32 || !re.is_match(text) {
            return Err(APICreditError::InvalidAmount);
        }
        let value = CreditDecimal::parse_exact(text).ok_or(APICreditError::InvalidAmount)?;
        if value < CreditDecimal::ZERO || value > Self::MAXIMUM {
            return Err(APICreditError::InvalidAmount);
        }
        Ok(value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct APICreditStatus {
    pub balance: CreditDecimal,
    pub spent: CreditDecimal,
    pub as_of: DateTime<Utc>,
}

impl APICreditStatus {
    pub const PLAN: &'static str = "Console API";

    pub fn new(balance: CreditDecimal, spent: CreditDecimal, as_of: DateTime<Utc>) -> Self {
        Self {
            balance,
            spent,
            as_of,
        }
    }

    pub fn left(&self) -> CreditDecimal {
        (self.balance - self.spent).max_zero()
    }

    /// Exact hundredths of a percent (`used_percent * 100`), rounded half-up.
    fn used_percent_hundredths(&self) -> u128 {
        if !self.balance.is_positive() {
            return 10_000; // 100.00%
        }
        let spent = self.spent.max_zero().0 as u128;
        let bal = self.balance.0 as u128;
        let q0 = spent / bal;
        let r0 = spent % bal;
        let num = r0 * 10_000;
        let q1 = num / bal;
        let r1 = num % bal;
        let round_up = u128::from(r1 >= bal - r1);
        q0.saturating_mul(10_000)
            .saturating_add(q1)
            .saturating_add(round_up)
    }

    pub fn fraction(&self) -> f64 {
        if !self.balance.is_positive() {
            return 1.0;
        }
        let spent = self.spent.0 as f64;
        let bal = self.balance.0 as f64;
        (spent / bal).clamp(0.0, 1.0)
    }

    /// Below 10% of the balance or below $5 left.
    pub fn is_low(&self) -> bool {
        let remaining = self.balance - self.spent;
        let five_dollars = CreditDecimal(5 * SCALE);
        remaining < five_dollars || remaining.0.saturating_mul(10) < self.balance.0
    }

    pub fn left_text(&self) -> String {
        Self::dollars(self.left())
    }

    pub fn balance_text(&self) -> String {
        Self::dollars(self.balance)
    }

    pub fn used_percent_text(&self) -> String {
        format_cents(self.used_percent_hundredths(), false, false)
    }

    /// The WINDOW column of `claudock usage`.
    pub fn usage_window(&self) -> String {
        format!(
            "Credit · {} of {} left",
            self.left_text(),
            self.balance_text()
        )
    }

    pub fn dollars(value: CreditDecimal) -> String {
        format!("${}", value.format_fixed_2(true))
    }
}

fn serialize_millis_date<S>(date: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str(&date.to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn deserialize_rfc3339_date<'de, D>(deserializer: D) -> Result<DateTime<Utc>, D::Error>
where
    D: Deserializer<'de>,
{
    let text = String::deserialize(deserializer)?;
    DateTime::parse_from_rfc3339(&text)
        .map(|v| v.with_timezone(&Utc))
        .map_err(serde::de::Error::custom)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct APICreditRequest {
    pub id: String,
    #[serde(rename = "sessionID")]
    pub session_id: String,
    #[serde(
        serialize_with = "serialize_millis_date",
        deserialize_with = "deserialize_rfc3339_date"
    )]
    pub at: DateTime<Utc>,
    #[serde(rename = "costUSD")]
    pub cost_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct APICreditAdjustment {
    pub kind: String,
    #[serde(rename = "sessionID")]
    pub session_id: String,
    #[serde(
        rename = "sessionStart",
        serialize_with = "serialize_millis_date",
        deserialize_with = "deserialize_rfc3339_date"
    )]
    pub session_start: DateTime<Utc>,
    #[serde(rename = "amountUSD")]
    pub amount_usd: f64,
    #[serde(rename = "lastCostUSD")]
    pub last_cost_usd: f64,
    #[serde(rename = "capturedUSD")]
    pub captured_usd: f64,
    #[serde(
        rename = "recordedAt",
        serialize_with = "serialize_millis_date",
        deserialize_with = "deserialize_rfc3339_date"
    )]
    pub recorded_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Ledger {
    version: u32,
    profiles: BTreeMap<String, Account>,
}

impl Default for Ledger {
    fn default() -> Self {
        Self {
            version: 1,
            profiles: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Account {
    #[serde(rename = "balanceUSD")]
    balance_usd: f64,
    #[serde(
        rename = "asOf",
        serialize_with = "serialize_millis_date",
        deserialize_with = "deserialize_rfc3339_date"
    )]
    as_of: DateTime<Utc>,
    #[serde(default)]
    requests: Vec<APICreditRequest>,
    #[serde(default)]
    adjustments: Vec<APICreditAdjustment>,
}

pub struct APICreditStore;

impl APICreditStore {
    pub fn file(home: impl AsRef<Path>) -> PathBuf {
        ProfileStore::directory(home).join(LEDGER_FILE_NAME)
    }

    pub fn status(
        profile: &Profile,
        home: impl AsRef<Path>,
    ) -> Result<Option<APICreditStatus>, APICreditError> {
        Self::status_by_id(&profile.id(), home)
    }

    pub fn status_by_id(
        profile_id: &str,
        home: impl AsRef<Path>,
    ) -> Result<Option<APICreditStatus>, APICreditError> {
        with_ledger(home.as_ref(), false, false, false, |ledger, _| {
            Ok(ledger.profiles.get(profile_id).map(account_status))
        })
    }

    pub fn set_balance(
        amount: CreditDecimal,
        profile: &Profile,
        home: impl AsRef<Path>,
        now: DateTime<Utc>,
    ) -> Result<APICreditStatus, APICreditError> {
        if !profile.auth_kind.tracks_credit() {
            return Err(if profile.auth_kind.is_endpoint() {
                APICreditError::EndpointProfile(profile.name())
            } else {
                APICreditError::SubscriptionProfile(profile.name())
            });
        }
        Self::set_balance_by_id(amount, &profile.id(), home, now)
    }

    pub fn set_balance_by_id(
        amount: CreditDecimal,
        profile_id: &str,
        home: impl AsRef<Path>,
        now: DateTime<Utc>,
    ) -> Result<APICreditStatus, APICreditError> {
        if amount < CreditDecimal::ZERO || amount > APICreditAmount::MAXIMUM {
            return Err(APICreditError::InvalidAmount);
        }
        let ms = now.timestamp_millis();
        let as_of = DateTime::from_timestamp_millis(ms).unwrap_or(now);
        with_ledger(home.as_ref(), true, true, true, |ledger, changed| {
            let account = Account {
                balance_usd: amount.to_f64(),
                as_of,
                requests: Vec::new(),
                adjustments: Vec::new(),
            };
            let st = account_status(&account);
            ledger.profiles.insert(profile_id.to_owned(), account);
            *changed = true;
            Ok(st)
        })
    }

    /// Adds requests not seen before and not older than `asOf`; returns how many were added.
    pub fn record_requests(
        requests: &[APICreditRequest],
        profile_id: &str,
        home: impl AsRef<Path>,
    ) -> Result<usize, APICreditError> {
        if requests.is_empty() {
            return Ok(0);
        }
        with_ledger(home.as_ref(), true, false, false, |ledger, changed| {
            let Some(account) = ledger.profiles.get_mut(profile_id) else {
                return Ok(0);
            };
            let mut known: HashSet<String> =
                account.requests.iter().map(|r| r.id.clone()).collect();
            let mut added = 0usize;
            for req in requests {
                if req.at >= account.as_of
                    && req.cost_usd.is_finite()
                    && req.cost_usd >= 0.0
                    && known.insert(req.id.clone())
                {
                    account.requests.push(req.clone());
                    added += 1;
                }
            }
            if added > 0 {
                *changed = true;
            }
            Ok(added)
        })
    }

    /// Reconciles `.claude.json` session totals against captured requests for this launch.
    #[allow(clippy::too_many_arguments)]
    pub fn reconcile(
        profile_id: &str,
        home: impl AsRef<Path>,
        claude_state: &[u8],
        spawn: DateTime<Utc>,
        exit: DateTime<Utc>,
        captured_sessions: &HashSet<String>,
        now: DateTime<Utc>,
    ) -> Result<Option<APICreditAdjustment>, APICreditError> {
        let entries = parse_session_totals(claude_state);
        if entries.is_empty() {
            return Ok(None);
        }
        with_ledger(home.as_ref(), true, false, false, |ledger, changed| {
            let Some(account) = ledger.profiles.get_mut(profile_id) else {
                return Ok(None);
            };
            let launch_secs = (exit - spawn).num_milliseconds() as f64 / 1000.0;
            let start_min = spawn - Duration::milliseconds(START_SLACK_MS);
            let started: Vec<&SessionTotal> = entries
                .iter()
                .filter(|e| {
                    e.start >= start_min
                        && e.start <= exit
                        && e.start >= account.as_of
                        && e.duration_secs.unwrap_or(0.0) <= launch_secs + DURATION_SLACK_SECS
                })
                .collect();

            let chosen: Vec<&SessionTotal> = if captured_sessions.is_empty() {
                let near_max = spawn + Duration::milliseconds(UNCAPTURED_START_WINDOW_MS);
                let near: Vec<&SessionTotal> = started
                    .into_iter()
                    .filter(|e| e.start <= near_max)
                    .collect();
                if near.len() == 1 { near } else { Vec::new() }
            } else {
                started
                    .into_iter()
                    .filter(|e| captured_sessions.contains(&e.session))
                    .collect()
            };

            let mut result: Option<APICreditAdjustment> = None;
            for entry in chosen {
                let req_min = entry.start - Duration::milliseconds(START_SLACK_MS);
                let captured = account
                    .requests
                    .iter()
                    .filter(|r| r.session_id == entry.session && r.at >= req_min)
                    .fold(CreditDecimal::ZERO, |acc, r| {
                        acc + CreditDecimal::from_f64_shortest(r.cost_usd)
                            .unwrap_or(CreditDecimal::ZERO)
                    });
                let last_cost = CreditDecimal::from_f64_shortest(entry.last_cost)
                    .unwrap_or(CreditDecimal::ZERO);
                let missing = last_cost - captured;
                let before = account.adjustments.clone();
                account
                    .adjustments
                    .retain(|a| !(a.session_id == entry.session && a.session_start == entry.start));
                if missing.scaled_raw() > SHORTFALL_EPSILON {
                    let adj = APICreditAdjustment {
                        kind: "session-total".to_owned(),
                        session_id: entry.session.clone(),
                        session_start: entry.start,
                        amount_usd: missing.to_f64(),
                        last_cost_usd: entry.last_cost,
                        captured_usd: captured.to_f64(),
                        recorded_at: now,
                    };
                    account.adjustments.push(adj.clone());
                    result = Some(adj);
                }
                if account.adjustments != before {
                    *changed = true;
                }
            }
            Ok(result)
        })
    }
}

struct SessionTotal {
    session: String,
    start: DateTime<Utc>,
    last_cost: f64,
    duration_secs: Option<f64>,
}

fn parse_session_totals(data: &[u8]) -> Vec<SessionTotal> {
    let Ok(root) = serde_json::from_slice::<Value>(data) else {
        return Vec::new();
    };
    let Some(projects) = root.get("projects").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for val in projects.values() {
        let Some(entry) = val.as_object() else {
            continue;
        };
        let Some(session) = entry
            .get("lastSessionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(cost) = entry
            .get("lastCost")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0 && *v < 1_000_000.0)
        else {
            continue;
        };
        let Some(start_ms) = entry
            .get("lastStartTime")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
        else {
            continue;
        };
        let Some(start) = DateTime::from_timestamp_millis(start_ms.round() as i64) else {
            continue;
        };
        let duration_secs = entry
            .get("lastDuration")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| v / 1000.0);
        out.push(SessionTotal {
            session: session.to_owned(),
            start,
            last_cost: cost,
            duration_secs,
        });
    }
    out
}

fn account_status(account: &Account) -> APICreditStatus {
    let requests = account
        .requests
        .iter()
        .filter(|r| r.at >= account.as_of)
        .fold(CreditDecimal::ZERO, |acc, r| {
            acc + CreditDecimal::from_f64_shortest(r.cost_usd).unwrap_or(CreditDecimal::ZERO)
        });
    let adjustments = account
        .adjustments
        .iter()
        .filter(|a| a.session_start >= account.as_of)
        .fold(CreditDecimal::ZERO, |acc, a| {
            acc + CreditDecimal::from_f64_shortest(a.amount_usd).unwrap_or(CreditDecimal::ZERO)
        });
    let balance =
        CreditDecimal::from_f64_shortest(account.balance_usd).unwrap_or(CreditDecimal::ZERO);
    APICreditStatus::new(balance, requests + adjustments, account.as_of)
}

fn valid_account(account: &Account) -> bool {
    account.balance_usd.is_finite()
        && account.balance_usd >= 0.0
        && account.balance_usd <= 1_000_000.0
        && account
            .requests
            .iter()
            .all(|r| r.cost_usd.is_finite() && r.cost_usd >= 0.0)
        && account
            .adjustments
            .iter()
            .all(|a| a.amount_usd.is_finite() && a.amount_usd >= 0.0)
}

fn with_ledger<T, F>(
    home: &Path,
    exclusive: bool,
    create_if_missing: bool,
    replace_unreadable: bool,
    operation: F,
) -> Result<T, APICreditError>
where
    F: FnOnce(&mut Ledger, &mut bool) -> Result<T, APICreditError>,
{
    let base = ProfileStore::directory(home);
    let file = base.join(LEDGER_FILE_NAME);
    if !exclusive && !path_exists(&file) {
        let mut empty = Ledger::default();
        let mut unchanged = false;
        return operation(&mut empty, &mut unchanged);
    }
    ensure_ledger_base(&base, exclusive && create_if_missing)?;
    if !path_exists(&base) {
        let mut empty = Ledger::default();
        let mut unchanged = false;
        return operation(&mut empty, &mut unchanged);
    }

    let lock_path = base.join(LEDGER_LOCK_NAME);
    let lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&lock_path)
        .map_err(|_| APICreditError::LedgerWriteFailed)?;
    let _ = lock.set_permissions(fs::Permissions::from_mode(0o600));

    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        let res = if exclusive {
            FileExt::try_lock_exclusive(&lock)
        } else {
            FileExt::try_lock_shared(&lock)
        };
        match res {
            Ok(()) => break,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(APICreditError::LedgerBusy);
                }
                thread::sleep(StdDuration::from_millis(5));
            }
            Err(_) => return Err(APICreditError::LedgerBusy),
        }
    }

    let outcome = (|| -> Result<T, APICreditError> {
        let mut ledger = match read_ledger_file(&file) {
            Ok(Some(l)) => l,
            Ok(None) => Ledger::default(),
            Err(APICreditError::LedgerUnreadable) if replace_unreadable => {
                move_aside_unreadable(&file, &base);
                Ledger::default()
            }
            Err(err) => return Err(err),
        };
        let existed = path_exists(&file);
        let mut changed = false;
        let result = operation(&mut ledger, &mut changed)?;
        if !exclusive || !changed || (!existed && !create_if_missing) {
            return Ok(result);
        }
        for account in ledger.profiles.values_mut() {
            let as_of = account.as_of;
            account.requests.retain(|r| r.at >= as_of);
            account.adjustments.retain(|a| a.session_start >= as_of);
        }
        write_ledger_file(&ledger, &file, &base)?;
        Ok(result)
    })();

    let _ = FileExt::unlock(&lock);
    outcome
}

fn read_ledger_file(file: &Path) -> Result<Option<Ledger>, APICreditError> {
    let opened = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(file)
    {
        Ok(f) => f,
        Err(e) => {
            if e.kind() == std::io::ErrorKind::NotFound {
                return Ok(None);
            }
            if e.raw_os_error() == Some(libc::ELOOP) {
                return Err(APICreditError::LedgerUnreadable);
            }
            return Err(APICreditError::LedgerUnavailable);
        }
    };
    let meta = opened
        .metadata()
        .map_err(|_| APICreditError::LedgerUnavailable)?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.len() > MAXIMUM_LEDGER_BYTES as u64
    {
        return Err(APICreditError::LedgerUnreadable);
    }
    let mut data = Vec::with_capacity((meta.len() as usize).min(65_536));
    opened
        .take(MAXIMUM_LEDGER_BYTES as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|_| APICreditError::LedgerUnavailable)?;
    if data.len() > MAXIMUM_LEDGER_BYTES {
        return Err(APICreditError::LedgerUnreadable);
    }
    let ledger: Ledger =
        serde_json::from_slice(&data).map_err(|_| APICreditError::LedgerUnreadable)?;
    if ledger.version != 1 || !ledger.profiles.values().all(valid_account) {
        return Err(APICreditError::LedgerUnreadable);
    }
    Ok(Some(ledger))
}

fn write_ledger_file(ledger: &Ledger, file: &Path, base: &Path) -> Result<(), APICreditError> {
    // Convert via serde_json::Value so all object keys are sorted alphabetically.
    let val = serde_json::to_value(ledger).map_err(|_| APICreditError::LedgerWriteFailed)?;
    let mut data = serde_json::to_vec(&val).map_err(|_| APICreditError::LedgerWriteFailed)?;
    data.push(b'\n');
    if data.len() > MAXIMUM_LEDGER_BYTES {
        return Err(APICreditError::LedgerFull);
    }
    let tmp = base.join(format!(".api-credit-{}.tmp", Uuid::new_v4()));
    let mut out = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)
        .map_err(|_| APICreditError::LedgerWriteFailed)?;
    let write_res = (|| -> std::io::Result<()> {
        out.write_all(&data)?;
        out.set_permissions(fs::Permissions::from_mode(0o600))?;
        out.sync_all()?;
        Ok(())
    })();
    drop(out);
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
        return Err(APICreditError::LedgerWriteFailed);
    }
    if fs::rename(&tmp, file).is_err() {
        let _ = fs::remove_file(&tmp);
        return Err(APICreditError::LedgerWriteFailed);
    }
    if let Ok(dir_fd) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(base)
    {
        let _ = dir_fd.sync_all();
    }
    Ok(())
}

fn move_aside_unreadable(file: &Path, base: &Path) {
    let stamp = Utc::now().format("%Y%m%dT%H%M%S").to_string();
    let mut target = base.join(format!("api-credit.unreadable-{stamp}.json"));
    let mut attempt = 1usize;
    while path_exists(&target) {
        attempt += 1;
        target = base.join(format!("api-credit.unreadable-{stamp}-{attempt}.json"));
    }
    let _ = fs::rename(file, target);
}

fn ensure_ledger_base(base: &Path, create: bool) -> Result<(), APICreditError> {
    if !path_exists(base) {
        if !create {
            return Ok(());
        }
        if let Some(parent) = base.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Err(err) = fs::create_dir(base)
            && err.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(APICreditError::LedgerWriteFailed);
        }
        let _ = fs::set_permissions(base, fs::Permissions::from_mode(0o700));
    }
    let meta = fs::symlink_metadata(base).map_err(|_| APICreditError::LedgerUnreadable)?;
    if !meta.file_type().is_dir() || meta.uid() != unsafe { libc::geteuid() } {
        return Err(APICreditError::LedgerUnreadable);
    }
    Ok(())
}

fn path_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

// ---------------------------------------------------------------------------
// OTLP log export parser (`APICreditEvents` in `APICredit.swift`)
// ---------------------------------------------------------------------------

pub struct APICreditEvents;

impl APICreditEvents {
    pub fn requests_from_otlp_json(data: &[u8]) -> Vec<APICreditRequest> {
        let Ok(root) = serde_json::from_slice::<Value>(data) else {
            return Vec::new();
        };
        let Some(resources) = root.get("resourceLogs").and_then(Value::as_array) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for resource in resources {
            let Some(scopes) = resource.get("scopeLogs").and_then(Value::as_array) else {
                continue;
            };
            for scope in scopes {
                let Some(records) = scope.get("logRecords").and_then(Value::as_array) else {
                    continue;
                };
                for record in records {
                    if let Some(req) = parse_otlp_record(record) {
                        out.push(req);
                    }
                }
            }
        }
        out
    }
}

fn parse_otlp_record(record: &Value) -> Option<APICreditRequest> {
    let list = record.get("attributes")?.as_array()?;
    let mut attrs: BTreeMap<&str, &Value> = BTreeMap::new();
    for item in list {
        if let (Some(k), Some(v)) = (item.get("key").and_then(Value::as_str), item.get("value")) {
            attrs.insert(k, v);
        }
    }
    let body = record
        .get("body")
        .and_then(|b| b.get("stringValue"))
        .and_then(Value::as_str);
    let event_name = otlp_string(attrs.get("event.name").copied());
    if event_name != Some("api_request") && body != Some("claude_code.api_request") {
        return None;
    }
    let session = otlp_string(attrs.get("session.id").copied()).filter(|s| !s.is_empty())?;
    let cost_usd = otlp_cost(&attrs)?;
    let timestamp = otlp_string(attrs.get("event.timestamp").copied());
    let nanos = otlp_unix_nanos(record.get("timeUnixNano"))
        .or_else(|| otlp_unix_nanos(record.get("observedTimeUnixNano")));
    let at = timestamp
        .and_then(|s| {
            DateTime::parse_from_rfc3339(s)
                .ok()
                .map(|v| v.with_timezone(&Utc))
        })
        .or_else(|| {
            nanos.and_then(|ns| {
                DateTime::from_timestamp(ns / 1_000_000_000, (ns % 1_000_000_000) as u32)
            })
        })?;
    let seq = otlp_int(attrs.get("event.sequence").copied())
        .map(|v| v.to_string())
        .unwrap_or_default();
    let ts_part = timestamp
        .map(str::to_owned)
        .or_else(|| nanos.map(|v| v.to_string()))
        .unwrap_or_default();
    let req_id = otlp_string(attrs.get("request_id").copied()).unwrap_or("");
    let client_req_id = otlp_string(attrs.get("client_request_id").copied()).unwrap_or("");
    let joined =
        format!("{session}\u{001F}{seq}\u{001F}{ts_part}\u{001F}{req_id}\u{001F}{client_req_id}");
    let id = hex_lower(&Sha256::digest(joined.as_bytes()));
    Some(APICreditRequest {
        id,
        session_id: session.to_owned(),
        at,
        cost_usd,
        model: otlp_string(attrs.get("model").copied()).map(str::to_owned),
    })
}

fn otlp_string(val: Option<&Value>) -> Option<&str> {
    val?.get("stringValue")?.as_str()
}

fn otlp_int(val: Option<&Value>) -> Option<i64> {
    let raw = val?.get("intValue")?;
    if let Some(s) = raw.as_str() {
        return s.parse().ok();
    }
    if raw.is_boolean() {
        return None;
    }
    raw.as_i64().or_else(|| {
        let f = raw.as_f64()?;
        (f.is_finite() && f.fract() == 0.0 && f.abs() < 9e15).then_some(f as i64)
    })
}

fn otlp_number(val: &Value) -> Option<f64> {
    if let Some(raw) = val.get("doubleValue") {
        if raw.is_boolean() {
            return None;
        }
        return raw.as_f64();
    }
    otlp_int(Some(val)).map(|i| i as f64)
}

fn otlp_cost(attrs: &BTreeMap<&str, &Value>) -> Option<f64> {
    let val = if let Some(cost) = attrs.get("cost_usd") {
        otlp_number(cost)?
    } else {
        otlp_int(attrs.get("cost_usd_micros").copied()).map(|m| m as f64 / 1_000_000.0)?
    };
    (val.is_finite() && (0.0..1_000_000.0).contains(&val)).then_some(val)
}

fn otlp_unix_nanos(raw: Option<&Value>) -> Option<i64> {
    let raw = raw?;
    if raw.is_boolean() {
        return None;
    }
    let val = if let Some(s) = raw.as_str() {
        s.parse::<i64>().ok()?
    } else {
        raw.as_i64()?
    };
    (val > 0).then_some(val)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_decimal_arithmetic_and_half_up_rounding() {
        let a = CreditDecimal::from_f64_shortest(0.0123).unwrap();
        let b = CreditDecimal::from_f64_shortest(1.5).unwrap();
        let c = CreditDecimal::from_f64_shortest(0.25).unwrap();
        let sum = a + b + c;
        assert_eq!(sum, CreditDecimal::parse_exact("1.7623").unwrap());
        assert_eq!(sum.to_string(), "1.7623");

        // Half-up rounding checks.
        assert_eq!(
            CreditDecimal::parse_exact("0.005")
                .unwrap()
                .format_fixed_2(false),
            "0.01"
        );
        assert_eq!(
            CreditDecimal::parse_exact("0.0049999999")
                .unwrap()
                .format_fixed_2(false),
            "0.00"
        );
        assert_eq!(
            CreditDecimal::parse_exact("1234567.895")
                .unwrap()
                .format_fixed_2(true),
            "1,234,567.90"
        );

        // APICreditAmount bounds.
        assert_eq!(APICreditAmount::parse("0").unwrap().to_string(), "0");
        assert_eq!(
            APICreditAmount::parse("187.42").unwrap().to_string(),
            "187.42"
        );
        assert_eq!(
            APICreditAmount::parse("1000000").unwrap().to_string(),
            "1000000"
        );
        assert_eq!(
            APICreditAmount::parse("1000000.00").unwrap().to_string(),
            "1000000"
        );
        assert!(APICreditAmount::parse("1000000.01").is_err());
        assert!(APICreditAmount::parse("1.234").is_err());
        assert!(APICreditAmount::parse("-5").is_err());
        assert!(APICreditAmount::parse("$10").is_err());
        assert!(APICreditAmount::parse(" 10 ").is_err());
    }

    #[test]
    fn ledger_balance_requests_pruning_reconcile_and_unreadable_backup() {
        let dir = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4().to_string().to_uppercase();
        let t0 = DateTime::from_timestamp(1_800_000_000, 0).unwrap();

        assert!(
            APICreditStore::status_by_id(&id, dir.path())
                .unwrap()
                .is_none()
        );

        let bal = APICreditAmount::parse("200").unwrap();
        let st = APICreditStore::set_balance_by_id(bal, &id, dir.path(), t0).unwrap();
        assert_eq!(st.left_text(), "$200.00");
        assert_eq!(st.usage_window(), "Credit · $200.00 of $200.00 left");
        assert_eq!(st.used_percent_text(), "0.00");
        assert!(!st.is_low());

        // Deduplicated record + ignore before asOf.
        let reqs = vec![
            APICreditRequest {
                id: "old".to_owned(),
                session_id: "s1".to_owned(),
                at: t0 - Duration::seconds(1),
                cost_usd: 50.0,
                model: None,
            },
            APICreditRequest {
                id: "r1".to_owned(),
                session_id: "s1".to_owned(),
                at: t0 + Duration::seconds(5),
                cost_usd: 0.0123,
                model: Some("claude-sonnet-4-6".to_owned()),
            },
            APICreditRequest {
                id: "r2".to_owned(),
                session_id: "s1".to_owned(),
                at: t0 + Duration::seconds(6),
                cost_usd: 1.5,
                model: None,
            },
            APICreditRequest {
                id: "r3".to_owned(),
                session_id: "s1".to_owned(),
                at: t0 + Duration::seconds(7),
                cost_usd: 0.25,
                model: None,
            },
            // Duplicate of r2.
            APICreditRequest {
                id: "r2".to_owned(),
                session_id: "s1".to_owned(),
                at: t0 + Duration::seconds(6),
                cost_usd: 1.5,
                model: None,
            },
        ];
        assert_eq!(
            APICreditStore::record_requests(&reqs, &id, dir.path()).unwrap(),
            3
        );
        let st2 = APICreditStore::status_by_id(&id, dir.path())
            .unwrap()
            .unwrap();
        assert_eq!(st2.spent.to_string(), "1.7623");
        assert_eq!(st2.left_text(), "$198.24");

        // Reconcile shortfall from .claude.json.
        let state = serde_json::json!({
            "projects": {
                "/tmp/repo": {
                    "lastSessionId": "s1",
                    "lastCost": 2.0,
                    "lastStartTime": (t0 + Duration::seconds(4)).timestamp_millis(),
                    "lastDuration": 5000
                }
            }
        });
        let captured: HashSet<String> = ["s1".to_owned()].into_iter().collect();
        let adj = APICreditStore::reconcile(
            &id,
            dir.path(),
            &serde_json::to_vec(&state).unwrap(),
            t0 + Duration::seconds(3),
            t0 + Duration::seconds(10),
            &captured,
            t0 + Duration::seconds(11),
        )
        .unwrap()
        .unwrap();
        assert_eq!(adj.kind, "session-total");
        let st3 = APICreditStore::status_by_id(&id, dir.path())
            .unwrap()
            .unwrap();
        assert_eq!(st3.spent.to_string(), "2");
        assert_eq!(st3.left_text(), "$198.00");
        assert_eq!(st3.used_percent_text(), "1.00");

        // Corrupt ledger -> status fails with LedgerUnreadable; set_balance moves aside backup.
        let ledger_path = APICreditStore::file(dir.path());
        fs::write(&ledger_path, b"{corrupt").unwrap();
        assert_eq!(
            APICreditStore::status_by_id(&id, dir.path()),
            Err(APICreditError::LedgerUnreadable)
        );
        let st4 = APICreditStore::set_balance_by_id(
            APICreditAmount::parse("4.50").unwrap(),
            &id,
            dir.path(),
            t0 + Duration::seconds(60),
        )
        .unwrap();
        assert!(st4.is_low());
        let backups: Vec<_> = fs::read_dir(ledger_path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("api-credit.unreadable-")
            })
            .collect();
        assert_eq!(backups.len(), 1);
    }
}
