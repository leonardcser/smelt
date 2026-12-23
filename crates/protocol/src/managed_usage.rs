//! Usage limits as managed providers report them, in a provider-neutral shape.
//! Times are Unix milliseconds.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManagedUsageRow {
    pub label: String,
    pub used: i64,
    pub limit: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_at_ms: Option<i64>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManagedUsageReport {
    pub summary: Option<ManagedUsageRow>,
    pub limits: Vec<ManagedUsageRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credits: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_credits: Option<UsageResetCredits>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsageResetCredits {
    pub count: u64,
    pub inventory: Option<Vec<UsageResetCredit>>,
    /// The kinds of reset to choose from, when each clears different limits.
    /// Empty when every credit clears the same windows.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<UsageResetOption>,
}

/// One kind of reset and the credit that redeeming it spends.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsageResetOption {
    pub id: String,
    /// Names the reset and its family, such as "5h usage reset" or "Fable reset".
    pub label: String,
    /// What the reset refills, in a few words.
    pub refills: String,
    /// What redeeming it does, one short sentence per line.
    pub description: String,
    pub count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsageResetCredit {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CachedUsage {
    pub fetched_at_ms: u64,
    pub report: ManagedUsageReport,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PricingSource {
    #[serde(rename = "config override")]
    Config,
    #[serde(rename = "models.dev")]
    Catalog,
    #[serde(rename = "none")]
    None,
}

impl PricingSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Config => "config override",
            Self::Catalog => "models.dev",
            Self::None => "none",
        }
    }
}

/// USD per million tokens, preserving unknown rates before cost accounting.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Rates {
    pub source: PricingSource,
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}
