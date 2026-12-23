use super::{scope, CachedUsage, ManagedUsageReport, UsageProvider};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::OnceCell;

const TTL: Duration = Duration::from_secs(60);
type Refresh = OnceCell<Result<ManagedUsageReport, String>>;

/// One account per backend in this session. Only callers own in-flight reads:
/// dropping the last waiter releases the flight, even on timeout or cancellation.
#[derive(Clone, Default)]
pub struct Reports(Arc<Mutex<HashMap<UsageProvider, Account>>>);

#[derive(Default)]
struct Account {
    login: Option<String>,
    last: Option<CachedUsage>,
    error: Option<String>,
    checked: Option<Instant>,
    read: Weak<Refresh>,
    redemption: Weak<()>,
}

#[derive(serde::Serialize)]
pub struct UsageStatus {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<ManagedUsageReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub refreshing: bool,
    pub redeeming: bool,
    pub fresh: bool,
    pub due: bool,
}

impl Account {
    fn status(&self, now_ms: u64) -> UsageStatus {
        let refreshing = self.read.upgrade().is_some_and(|r| !r.initialized());
        let redeeming = self.redemption.upgrade().is_some();
        let recent = self.checked.is_some_and(|at| at.elapsed() < TTL);
        let report = self.last.as_ref().map(|entry| entry.report.clone());
        let expires = report
            .as_ref()
            .and_then(|r| r.reset_credits.as_ref())
            .and_then(|c| c.inventory.as_ref())
            .into_iter()
            .flatten()
            .filter_map(|credit| credit.expires_at_ms)
            .min();
        let expired = expires.is_some_and(|at| at <= now_ms as i64);
        // A provider can keep returning expired inventory. Don't poll it in a loop.
        let newly_expired = expired
            && self
                .last
                .as_ref()
                .is_some_and(|entry| expires.is_some_and(|at| at > entry.fetched_at_ms as i64));
        UsageStatus {
            fresh: report.is_some()
                && !expired
                && recent
                && self.error.is_none()
                && !refreshing
                && !redeeming,
            due: !refreshing && !redeeming && (!recent || (newly_expired && self.error.is_none())),
            report,
            error: self.error.clone(),
            refreshing,
            redeeming,
        }
    }
}

fn now_ms() -> u64 {
    protocol::clock::unix_time_ms(&protocol::clock::RealClock)
}

impl Reports {
    fn account<T>(
        &self,
        provider: UsageProvider,
        login: Option<String>,
        f: impl FnOnce(&mut Account) -> T,
    ) -> T {
        let mut accounts = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let account = accounts.entry(provider).or_default();
        if account.login != login {
            *account = Account {
                login,
                ..Default::default()
            };
        }
        f(account)
    }

    /// Unlike a read, redeeming a credit changes the user's account.
    pub fn redeeming(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|a| a.redemption.upgrade().is_some())
    }

    pub fn status(&self, provider: UsageProvider) -> UsageStatus {
        self.account(provider, scope(provider), |a| a.status(now_ms()))
    }

    /// External reads require a known login, even for providers that support
    /// a local usage probe without managed credentials.
    pub fn cached(&self, provider: UsageProvider) -> Option<CachedUsage> {
        let login = scope(provider)?;
        self.account(provider, Some(login), |a| a.last.clone())
    }

    pub async fn refresh(&self, provider: UsageProvider) -> Result<ManagedUsageReport, String> {
        self.read(provider, || scope(provider), super::fetch(provider))
            .await
    }

    async fn read(
        &self,
        provider: UsageProvider,
        login: impl Fn() -> Option<String>,
        fetch: impl Future<Output = Result<ManagedUsageReport, String>>,
    ) -> Result<ManagedUsageReport, String> {
        let key = login();
        let read = self.account(provider, key.clone(), |a| {
            if a.redemption.upgrade().is_some() {
                return Err("usage reset in progress".to_string());
            }
            Ok(a.read.upgrade().unwrap_or_else(|| {
                let read = Arc::new(Refresh::new());
                a.read = Arc::downgrade(&read);
                read
            }))
        })?;
        let result = read
            .get_or_init(|| async {
                let result = fetch.await;
                if login() != key {
                    return Err("usage account changed during refresh".into());
                }
                let mut accounts = self.0.lock().unwrap_or_else(|e| e.into_inner());
                let a = accounts
                    .get_mut(&provider)
                    .filter(|a| a.read.ptr_eq(&Arc::downgrade(&read)))
                    .ok_or("usage account changed during refresh")?;
                a.checked = Some(Instant::now());
                a.error = result.as_ref().err().cloned();
                if let Ok(report) = &result {
                    a.last = Some(CachedUsage {
                        fetched_at_ms: now_ms(),
                        report: report.clone(),
                    });
                }
                result
            })
            .await;
        if login() != key {
            return Err("usage account changed during refresh".into());
        }
        result.clone()
    }

    pub async fn redeem(
        &self,
        provider: UsageProvider,
        expected: &str,
        credit_id: Option<&str>,
        request_id: &str,
    ) -> Result<String, String> {
        let login = scope(provider);
        if login.as_deref() != Some(expected) {
            return Err("usage account changed".into());
        }
        let guard = Arc::new(());
        self.account(provider, login, |a| {
            if a.redemption.upgrade().is_some() || a.read.upgrade().is_some() {
                return Err("usage operation in progress".to_string());
            }
            // Even an uncertain result invalidates the old credit balance.
            *a = Account {
                login: a.login.take(),
                redemption: Arc::downgrade(&guard),
                ..Default::default()
            };
            Ok(())
        })?;
        super::redeem(provider, expected, credit_id, request_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const PROVIDER: UsageProvider = UsageProvider::Codex;
    fn login() -> Option<String> {
        Some("first".into())
    }

    #[tokio::test]
    async fn concurrent_callers_share_refresh_and_failures_retain_a_stale_report() {
        let reports = Reports::default();
        let view = reports.clone();
        let (one, two) = tokio::join!(biased;
            reports.read(PROVIDER, login, async {
                tokio::task::yield_now().await;
                Ok(ManagedUsageReport::default())
            }),
            view.read(PROVIDER, login, async { panic!("duplicate fetch") })
        );
        assert_eq!(one.unwrap(), two.unwrap());
        assert!(view.account(PROVIDER, login(), |a| a.status(now_ms()).fresh));
        let failed = reports
            .read(PROVIDER, login, async { Err("offline".into()) })
            .await;
        assert_eq!(failed.unwrap_err(), "offline");
        let status = view.account(PROVIDER, login(), |a| a.status(now_ms()));
        assert!(status.report.is_some() && !status.fresh && !status.due);
        assert_eq!(status.error.as_deref(), Some("offline"));
        assert!(view.account(PROVIDER, Some("other".into()), |a| a.last.is_none()));
    }

    #[tokio::test]
    async fn abandoned_or_superseded_reads_cannot_publish() {
        let reports = Reports::default();
        tokio::select! {
            biased;
            _ = reports.read(PROVIDER, login, std::future::pending()) => unreachable!(),
            _ = std::future::ready(()) => {}
        }
        assert!(reports.account(PROVIDER, login(), |a| a.status(now_ms()).due));
        let result = reports
            .read(PROVIDER, login, async {
                reports.account(PROVIDER, Some("other".into()), |_| ());
                Ok(ManagedUsageReport::default())
            })
            .await;
        assert!(result.is_err());
        assert!(reports.account(PROVIDER, Some("other".into()), |a| a.last.is_none()));
    }

    #[test]
    fn expired_credits_trigger_one_early_refresh() {
        let mut account = Account {
            checked: Some(Instant::now()),
            last: Some(CachedUsage {
                fetched_at_ms: 100,
                report: ManagedUsageReport {
                    reset_credits: Some(smelt_llm::usage::UsageResetCredits {
                        count: 1,
                        inventory: Some(vec![smelt_llm::usage::UsageResetCredit {
                            expires_at_ms: Some(200),
                        }]),
                        options: vec![],
                    }),
                    ..Default::default()
                },
            }),
            ..Default::default()
        };
        assert!(account.status(199).fresh);
        assert!(account.status(200).due);
        account.last.as_mut().unwrap().fetched_at_ms = 201;
        let stale = account.status(202);
        assert!(!stale.fresh && !stale.due);
    }
}
