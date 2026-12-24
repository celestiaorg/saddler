//! Subscription quota, read with each provider's own login (feature
//! `usage`).
//!
//! `usage_probe()` on the Claude, Codex and Cursor providers, and
//! `compatible::chatgpt_usage_probe`, return a [`UsageProbe`]. One
//! [`UsageProbe::fetch`] is one reading: polling, caching and wording are the
//! app's.

#[cfg(any(
    feature = "claude",
    feature = "codex",
    feature = "cursor",
    feature = "compatible"
))]
pub(crate) mod read;
#[cfg(all(
    test,
    any(
        feature = "claude",
        feature = "codex",
        feature = "cursor",
        feature = "compatible"
    )
))]
pub(crate) mod testserver;
#[cfg(any(feature = "codex", feature = "compatible"))]
pub(crate) mod wham;

use saddler_core::ProviderError;
use serde::{Deserialize, Serialize};

/// Reads one login's subscription quota.
#[async_trait::async_trait]
pub trait UsageProbe: Send + Sync {
    /// The quota right now.
    ///
    /// # Errors
    ///
    /// [`Auth`](saddler_core::ErrorKind::Auth) when there is no login or it
    /// was refused, [`Transient`](saddler_core::ErrorKind::Transient) when
    /// the service cannot be reached, is rate limiting or is down,
    /// [`Unavailable`](saddler_core::ErrorKind::Unavailable) when the login
    /// is an API key, which has no plan quota, and
    /// [`Failed`](saddler_core::ErrorKind::Failed) for an unreadable answer.
    async fn fetch(&self) -> Result<Quota, ProviderError>;
}

/// A subscription's quota. Never holds tokens.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Quota {
    /// The account the quota belongs to, when the service or the login names
    /// it.
    pub email: Option<String>,
    /// The plan, when the service names it (`Plus`, `max`).
    pub plan: Option<String>,
    /// The plan's limits; never empty in a fetched quota.
    pub windows: Vec<QuotaWindow>,
    /// Cursor's included usage by model, largest spend first; empty for the
    /// other providers.
    pub models: Vec<ModelUsage>,
}

/// One limit and how much of it is used.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct QuotaWindow {
    /// A stable id: `five_hour`, `seven_day`, `seven_day_<model>` (Claude's
    /// per-model limits), `billing` (the monthly or billing-cycle limit) or
    /// `extra` (pay-as-you-go credits).
    pub id: String,
    /// A short English name (`5-hour`, `Opus (7-day)`).
    pub label: String,
    /// How much is used, 0 to 100.
    pub used_pct: f64,
    /// When the window resets (unix ms).
    pub resets_at_ms: Option<i64>,
    /// The amounts behind the percentage (`$12.34 of $50.00`,
    /// `297 of 1,000 credits`), or the credit balance.
    pub detail: Option<String>,
}

/// One model's part of Cursor's included usage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelUsage {
    /// The model id.
    pub name: String,
    /// Tokens this billing cycle, cached ones included.
    pub tokens: i64,
    /// The model's part of its pool, 0 to 100.
    pub used_pct: f64,
    /// The pool the model draws from.
    pub pool: UsagePool,
}

/// Cursor's two included-usage pools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UsagePool {
    /// Cursor's own models (Composer, Auto).
    Cursor,
    /// Every other model.
    Other,
}
