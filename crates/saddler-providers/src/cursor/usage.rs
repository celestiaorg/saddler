//! Quota of the Cursor browser sign-in, from the dashboard API.

use std::collections::HashMap;
use std::sync::Arc;

use saddler_core::{ErrorKind, ProviderError};
use serde_json::{Value, json};

use crate::cursor::CursorProvider;
use crate::usage::read::{
    Answer, Obj, body, client, detached, field, number, object, percent, quota, send, share,
    string, unix_ms, unreadable,
};
use crate::usage::{ModelUsage, Quota, QuotaWindow, UsagePool, UsageProbe};

struct CursorUsage {
    provider: Arc<CursorProvider>,
    http: reqwest::Client,
    /// The dashboard service's root.
    base: String,
}

impl CursorProvider {
    /// Reads the included usage of the browser sign-in
    /// ([`CursorProvider::session`]), also while
    /// [`CursorConfig::api_key`](super::CursorConfig::api_key) is what turns
    /// bill: an API key alone cannot read it.
    pub fn usage_probe(self: &Arc<Self>) -> Arc<dyn UsageProbe> {
        Arc::new(CursorUsage {
            provider: self.clone(),
            http: client(),
            base: "https://api2.cursor.sh/aiserver.v1.DashboardService".into(),
        })
    }
}

impl CursorUsage {
    async fn call(&self, method: &str, access: &str, body: Value) -> Result<Answer, ProviderError> {
        let req = self
            .http
            .post(format!("{}/{method}", self.base))
            .bearer_auth(access)
            .header("Connect-Protocol-Version", "1")
            .header("Origin", "https://cursor.com")
            .json(&body);
        send(req).await
    }
}

#[async_trait::async_trait]
impl UsageProbe for CursorUsage {
    async fn fetch(&self) -> Result<Quota, ProviderError> {
        let provider = self.provider.clone();
        let session = detached(async move { provider.session().await })
            .await?
            .ok_or_else(|| ProviderError::new(ErrorKind::Auth, "no Cursor browser sign-in"))?;
        let access = session.access;
        let period = self
            .call("GetCurrentPeriodUsage", &access, json!({}))
            .await?;
        let p = parse_period(&body(period)?)?;
        let mut q = quota(None, vec![p.window])?;
        q.email = Some(session.email).filter(|e| !e.is_empty());
        let cycle = json!({"startDate": p.start, "endDate": p.end});
        // The quota stands without its per-model split.
        if let Ok(m) = self
            .call("GetAggregatedUsageEvents", &access, cycle)
            .await
            .and_then(body)
        {
            q.models = parse_models(&m, p.cursor_pct, p.other_pct);
        }
        Ok(q)
    }
}

/// The current billing cycle and how much of each pool is used.
struct Period {
    window: QuotaWindow,
    start: String,
    end: String,
    cursor_pct: f64,
    other_pct: f64,
}

fn parse_period(m: &Obj) -> Result<Period, ProviderError> {
    let plan = object(m, &["planUsage", "plan_usage"]).ok_or_else(|| unreadable("no planUsage"))?;
    let end = field(m, &["billingCycleEnd", "billing_cycle_end"]);
    let auto = percent(plan, &["autoPercentUsed", "auto_percent_used"]);
    let api = percent(plan, &["apiPercentUsed", "api_percent_used"]);
    let total = percent(plan, &["totalPercentUsed", "total_percent_used"]);
    // The fuller pool is what stops the user. `totalPercentUsed` blends the
    // two and undershoots Cursor's own headline; `limit` caps only the pool
    // of other models.
    let used_pct = match (auto, api) {
        (None, None) => total.or_else(|| {
            let limit = number(plan, &["limit"]);
            let spend = &[
                "totalSpend",
                "includedSpend",
                "total_spend",
                "included_spend",
            ];
            (limit > 0.0).then(|| share(number(plan, spend), limit))
        }),
        _ => Some(auto.unwrap_or(0.0).max(api.unwrap_or(0.0))),
    }
    .ok_or_else(|| unreadable("no usage percent"))?;
    Ok(Period {
        window: QuotaWindow {
            id: "billing".into(),
            label: "Included usage".into(),
            used_pct,
            resets_at_ms: end.and_then(unix_ms),
            detail: None,
        },
        start: string(m, &["billingCycleStart", "billing_cycle_start"]).unwrap_or_default(),
        end: string(m, &["billingCycleEnd", "billing_cycle_end"]).unwrap_or_default(),
        cursor_pct: auto.filter(|p| *p > 0.0).or(total).unwrap_or(0.0),
        other_pct: api.unwrap_or(0.0),
    })
}

/// One row per model, largest spend first; each pool's percentage is split
/// over its models by spend.
fn parse_models(m: &Obj, cursor_pct: f64, other_pct: f64) -> Vec<ModelUsage> {
    let rows = field(m, &["aggregations", "aggregation"]).and_then(Value::as_array);
    let mut by_name: HashMap<String, (ModelUsage, f64)> = HashMap::new();
    for row in rows.into_iter().flatten().filter_map(Value::as_object) {
        let Some(name) = string(row, &["modelIntent", "model", "name"]) else {
            continue;
        };
        let (usage, cents) = by_name.entry(name.clone()).or_insert_with(|| {
            let pool = pool(&name, row);
            let usage = ModelUsage {
                name,
                tokens: 0,
                used_pct: 0.0,
                pool,
            };
            (usage, 0.0)
        });
        usage.tokens += tokens(row);
        *cents += number(row, &["totalCents", "total_cents"]);
    }
    let mut rows: Vec<_> = by_name.into_values().collect();
    rows.sort_by(|(a, ac), (b, bc)| {
        bc.total_cmp(ac)
            .then(b.tokens.cmp(&a.tokens))
            .then(a.name.cmp(&b.name))
    });
    let spent = |pool| -> f64 {
        rows.iter()
            .filter(|(m, _)| m.pool == pool)
            .map(|(_, cents)| cents)
            .sum()
    };
    let (cursor_cents, other_cents) = (spent(UsagePool::Cursor), spent(UsagePool::Other));
    rows.into_iter()
        .map(|(mut usage, cents)| {
            let (sum, pct) = match usage.pool {
                UsagePool::Cursor => (cursor_cents, cursor_pct),
                UsagePool::Other => (other_cents, other_pct),
            };
            if sum > 0.0 {
                usage.used_pct = (cents / sum * pct).clamp(0.0, 100.0);
            }
            usage
        })
        .collect()
}

fn tokens(row: &Obj) -> i64 {
    let sum: f64 = [
        ["inputTokens", "input_tokens"],
        ["outputTokens", "output_tokens"],
        ["cacheReadTokens", "cache_read_tokens"],
        ["cacheWriteTokens", "cache_write_tokens"],
    ]
    .iter()
    .map(|keys| number(row, keys))
    .sum();
    if sum == 0.0 {
        return number(row, &["totalTokens", "total_tokens"]) as i64;
    }
    sum as i64
}

fn pool(name: &str, row: &Obj) -> UsagePool {
    match number(row, &["tier"]) as i64 {
        1 => return UsagePool::Other,
        2 => return UsagePool::Cursor,
        _ => {}
    }
    let n = name.to_lowercase();
    if n == "auto"
        || ["cursor-", "composer-", "grok-"]
            .iter()
            .any(|p| n.starts_with(p))
    {
        UsagePool::Cursor
    } else {
        UsagePool::Other
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cursor::login::write_session;
    use crate::cursor::{CursorConfig, CursorSession};
    use crate::usage::testserver::serve;

    fn obj(raw: &str) -> Obj {
        serde_json::from_str(raw).unwrap()
    }

    /// A probe of a sign-in whose key is minted and current.
    fn probe(dir: &tempfile::TempDir, base: String) -> CursorUsage {
        let auth_file = dir.path().join("cursor-auth.json");
        let session = CursorSession {
            access: "sess".into(),
            email: "me@x.io".into(),
            api_key: "crsr_x".into(),
            ..Default::default()
        };
        write_session(&auth_file, &session).unwrap();
        CursorUsage {
            provider: Arc::new(CursorProvider::new(CursorConfig {
                auth_file: Some(auth_file),
                ..Default::default()
            })),
            http: client(),
            base,
        }
    }

    const PERIOD: &str = r#"{"billingCycleStart":"2026-08-01T00:00:00Z","billingCycleEnd":"2026-09-01T00:00:00Z","planUsage":{"autoPercentUsed":40,"apiPercentUsed":0,"totalPercentUsed":21.9,"limit":2000,"totalSpend":800}}"#;

    #[tokio::test]
    async fn reads_the_period_and_its_models() {
        let (base, seen) = serve(|r| match r.path.as_str() {
            "/GetCurrentPeriodUsage" => (200, PERIOD),
            _ => (
                200,
                r#"{"aggregations":[{"modelIntent":"composer-2.5","inputTokens":100,"outputTokens":20,"totalCents":80,"tier":2}]}"#,
            ),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let q = probe(&dir, base).fetch().await.unwrap();
        assert_eq!(
            q,
            Quota {
                email: Some("me@x.io".into()),
                plan: None,
                windows: vec![QuotaWindow {
                    id: "billing".into(),
                    label: "Included usage".into(),
                    used_pct: 40.0,
                    resets_at_ms: Some(1_788_220_800_000),
                    detail: None,
                }],
                models: vec![ModelUsage {
                    name: "composer-2.5".into(),
                    tokens: 120,
                    used_pct: 40.0,
                    pool: UsagePool::Cursor,
                }],
            }
        );
        let seen = seen.lock();
        assert_eq!(seen[0].header("authorization"), "Bearer sess");
        assert_eq!(seen[1].path, "/GetAggregatedUsageEvents");
        assert_eq!(
            serde_json::from_str::<Value>(&seen[1].body).unwrap(),
            json!({"startDate": "2026-08-01T00:00:00Z", "endDate": "2026-09-01T00:00:00Z"})
        );
    }

    #[tokio::test]
    async fn failures_keep_their_kind() {
        let dir = tempfile::tempdir().unwrap();
        for (status, kind) in [
            (401, ErrorKind::Auth),
            (429, ErrorKind::Transient),
            (200, ErrorKind::Failed),
        ] {
            let (base, _) = serve(move |_| (status, "{}")).await;
            let e = probe(&dir, base).fetch().await.unwrap_err();
            assert_eq!(e.kind, kind, "{status}");
        }
        let (base, _) = serve(|r| match r.path.as_str() {
            "/GetCurrentPeriodUsage" => (200, PERIOD),
            _ => (500, ""),
        })
        .await;
        let q = probe(&dir, base).fetch().await.unwrap();
        assert!(q.windows.len() == 1 && q.models.is_empty());
    }

    #[tokio::test]
    async fn an_api_key_is_not_a_sign_in() {
        let p = Arc::new(CursorProvider::new(CursorConfig {
            api_key: "crsr_x".into(),
            ..Default::default()
        }));
        let e = p.usage_probe().fetch().await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Auth);
    }

    #[test]
    fn period_percentages() {
        for (raw, used, cursor, other) in [
            (PERIOD, 40.0, 40.0, 0.0),
            (
                r#"{"planUsage":{"apiPercentUsed":55,"autoPercentUsed":10}}"#,
                55.0,
                10.0,
                55.0,
            ),
            (
                r#"{"plan_usage":{"total_percent_used":12}}"#,
                12.0,
                12.0,
                0.0,
            ),
            (
                r#"{"planUsage":{"limit":400,"includedSpend":100}}"#,
                25.0,
                0.0,
                0.0,
            ),
        ] {
            let p = parse_period(&obj(raw)).unwrap();
            assert_eq!(
                (p.window.used_pct, p.cursor_pct, p.other_pct),
                (used, cursor, other),
                "{raw}"
            );
        }
        for raw in [r#"{"planUsage":{"totalSpend":1}}"#, "{}"] {
            assert!(parse_period(&obj(raw)).is_err(), "{raw}");
        }
    }

    #[test]
    fn models_split_their_pool() {
        use UsagePool::{Cursor, Other};
        for (raw, cursor_pct, other_pct, want) in [
            (
                r#"{"aggregations":[{"modelIntent":"claude-4.6-opus","inputTokens":5,"outputTokens":5,"totalCents":100,"tier":1},{"modelIntent":"cursor-grok-4.6","inputTokens":"80","outputTokens":"20","totalCents":750,"tier":2},{"modelIntent":"composer-2.5","inputTokens":10,"totalCents":250,"tier":2}]}"#,
                40.0,
                5.0,
                vec![
                    ("cursor-grok-4.6", 100, 30.0, Cursor),
                    ("composer-2.5", 10, 10.0, Cursor),
                    ("claude-4.6-opus", 10, 5.0, Other),
                ],
            ),
            (
                r#"{"aggregations":[{"modelIntent":"composer-2.5","inputTokens":10,"totalCents":100},{"modelIntent":"composer-2.5","inputTokens":5,"outputTokens":5,"totalCents":50}]}"#,
                20.0,
                0.0,
                vec![("composer-2.5", 20, 20.0, Cursor)],
            ),
            (
                r#"{"aggregation":[{"model":"auto","totalTokens":9},{"name":"gpt-5","cacheReadTokens":4,"cacheWriteTokens":1,"total_cents":"30"},{"name":"b","totalCents":30},{"name":"a","totalCents":30},{"modelIntent":""}]}"#,
                10.0,
                60.0,
                vec![
                    ("gpt-5", 5, 20.0, Other),
                    ("a", 0, 20.0, Other),
                    ("b", 0, 20.0, Other),
                    ("auto", 9, 0.0, Cursor),
                ],
            ),
            ("{}", 1.0, 1.0, vec![]),
        ] {
            let got = parse_models(&obj(raw), cursor_pct, other_pct);
            let got: Vec<_> = got
                .iter()
                .map(|m| (m.name.as_str(), m.tokens, m.used_pct, m.pool))
                .collect();
            assert_eq!(got, want, "{raw}");
        }
    }
}
