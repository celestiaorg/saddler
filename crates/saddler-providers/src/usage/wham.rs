//! ChatGPT's `wham/usage`: the rate limits, credits and monthly spend limit
//! behind both a Codex and a direct ChatGPT login.

use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue, USER_AGENT};
use saddler_core::ProviderError;
use serde_json::Value;

use crate::ClientInfo;
use crate::jwt;
use crate::plan::format_plan;
use crate::usage::read::{
    Answer, Obj, body, client, flag, number, object, quota, resets_at, send, share, string,
    used_pct, user_agent,
};
use crate::usage::{Quota, QuotaWindow};

/// The header naming the ChatGPT workspace to read.
pub(crate) const ACCOUNT: &str = "chatgpt-account-id";

const USAGE_PATH: &str = "/wham/usage";

pub(crate) struct Wham {
    pub(crate) http: reqwest::Client,
    /// The backend root.
    pub(crate) base: String,
}

impl Default for Wham {
    fn default() -> Self {
        Self {
            http: client(),
            base: "https://chatgpt.com/backend-api".into(),
        }
    }
}

pub(crate) fn header_value(v: String) -> Result<HeaderValue, ProviderError> {
    HeaderValue::try_from(v).map_err(|e| ProviderError::failed(e.to_string()))
}

/// The headers that name the app; the login's go on top.
pub(crate) fn client_headers(c: &ClientInfo) -> Result<HeaderMap, ProviderError> {
    let mut h = HeaderMap::new();
    h.insert("originator", header_value(c.name.clone())?);
    h.insert(USER_AGENT, header_value(user_agent(c))?);
    Ok(h)
}

impl Wham {
    async fn get(&self, path: &str, headers: &HeaderMap) -> Result<Answer, ProviderError> {
        let url = format!("{}{path}", self.base);
        send(self.http.get(url).headers(headers.clone())).await
    }

    pub(crate) async fn usage(&self, headers: &HeaderMap) -> Result<Answer, ProviderError> {
        self.get(USAGE_PATH, headers).await
    }

    /// The quota in a [`Wham::usage`] answer. A workspace that caps spend
    /// without saying how much is used gets that from a second request; the
    /// quota stands without it.
    pub(crate) async fn quota(
        &self,
        mut headers: HeaderMap,
        usage: Answer,
    ) -> Result<Quota, ProviderError> {
        let m = body(usage)?;
        let mut q = parse_usage(&m)?;
        q.email =
            string(&m, &["email", "user_email", "userEmail"]).or_else(|| token_email(&headers));
        if q.windows.iter().any(|w| w.id == "billing")
            || object(&m, &["spend_control", "spendControl"]).is_none()
        {
            return Ok(q);
        }
        if !headers.contains_key(ACCOUNT)
            && let Some(id) = string(&m, &["account_id", "accountId"])
        {
            headers.insert(ACCOUNT, header_value(id)?);
        }
        if let Some(id) = headers.get(ACCOUNT).and_then(|v| v.to_str().ok()) {
            let path = format!("/accounts/{id}/spend-controls/current-user/monthly-usage");
            let monthly = self.get(&path, &headers).await.and_then(body);
            q.windows
                .extend(monthly.ok().as_ref().and_then(parse_monthly));
        }
        Ok(q)
    }
}

/// The email in the claims of the bearer token.
fn token_email(headers: &HeaderMap) -> Option<String> {
    let auth = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let Value::Object(claims) = jwt::claims(auth.strip_prefix("Bearer ")?)? else {
        return None;
    };
    object(&claims, &["https://api.openai.com/profile"])
        .and_then(|profile| string(profile, &["email"]))
        .or_else(|| string(&claims, &["email"]))
}

fn parse_usage(m: &Obj) -> Result<Quota, ProviderError> {
    let limits = object(m, &["rate_limit"]).unwrap_or(m);
    let mut windows = Vec::new();
    windows.extend(rate_limit(limits, "primary_window", FIVE_HOUR));
    windows.extend(rate_limit(limits, "secondary_window", SEVEN_DAY));
    let individual = &["individual_limit", "individualLimit"];
    windows.extend(
        object(m, individual)
            .or_else(|| object(object(m, &["spend_control", "spendControl"])?, individual))
            .or_else(|| object(limits, individual))
            .and_then(individual_limit),
    );
    if let Some(credits) = object(m, &["credits"])
        && flag(credits, &["has_credits"]) == Some(true)
        && flag(credits, &["unlimited"]) != Some(true)
        && let Some(balance) = string(credits, &["balance"])
    {
        windows.push(QuotaWindow {
            id: "extra".into(),
            label: "Credits".into(),
            detail: Some(balance),
            ..Default::default()
        });
    }
    let plan = string(m, &["plan_type", "planType"]).map(|p| format_plan(&p));
    quota(plan, windows)
}

const FIVE_HOUR: (&str, &str) = ("five_hour", "5-hour");
const SEVEN_DAY: (&str, &str) = ("seven_day", "7-day");

/// The window under `key`, named by its length, else `(id, label)`.
fn rate_limit(limits: &Obj, key: &str, unnamed: (&str, &str)) -> Option<QuotaWindow> {
    let block = object(limits, &[key])?;
    let seconds = number(block, &["limit_window_seconds", "limitWindowSeconds"]);
    let (id, label) = match seconds as i64 {
        18_000 => FIVE_HOUR,
        604_800 => SEVEN_DAY,
        _ => unnamed,
    };
    Some(QuotaWindow {
        id: id.into(),
        label: label.into(),
        used_pct: used_pct(block)?,
        resets_at_ms: resets_at(block),
        detail: None,
    })
}

fn individual_limit(limit: &Obj) -> Option<QuotaWindow> {
    let cap = number(limit, &["limit"]);
    monthly(limit, number(limit, &["used"]), cap, used_pct(limit))
}

fn parse_monthly(m: &Obj) -> Option<QuotaWindow> {
    let limit = object(m, &["effective_monthly_limit", "effectiveMonthlyLimit"])?;
    let used = number(m, &["current_month_usage", "currentMonthUsage"]);
    monthly(limit, used, number(limit, &["limit"]), None)
}

/// The monthly spend window; `None` when `limit` is not enforced or neither
/// a cap nor a percentage is known.
fn monthly(limit: &Obj, used: f64, cap: f64, pct: Option<f64>) -> Option<QuotaWindow> {
    let mode = string(limit, &["enforcement_mode", "enforcementMode"]).unwrap_or_default();
    if matches!(
        mode.to_lowercase().as_str(),
        "none" | "off" | "disabled" | "no_limit" | "nolimit" | "unlimited"
    ) {
        return None;
    }
    let capped = cap > 0.0;
    Some(QuotaWindow {
        id: "billing".into(),
        label: "Monthly".into(),
        used_pct: pct.or_else(|| capped.then(|| share(used, cap)))?,
        resets_at_ms: resets_at(limit),
        detail: capped.then(|| format!("{} of {} credits", thousands(used), thousands(cap))),
    })
}

/// Rounded, thousands separated by commas.
fn thousands(n: f64) -> String {
    let digits = (n.max(0.0).round() as i64).to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use serde_json::json;

    use super::*;

    fn obj(raw: &str) -> Obj {
        serde_json::from_str(raw).unwrap()
    }

    fn row(w: &QuotaWindow) -> (&str, &str, f64, Option<i64>, Option<&str>) {
        let detail = w.detail.as_deref();
        (&w.id, &w.label, w.used_pct, w.resets_at_ms, detail)
    }

    #[test]
    fn usage_windows() {
        for (raw, plan, want) in [
            (
                r#"{"plan_type":"pro","rate_limit":{"primary_window":{"used_percent":33,"reset_at":1778670307},"secondary_window":{"used_percent":12,"reset_at":1779275107}},"credits":{"has_credits":true,"unlimited":false,"balance":"45.25"}}"#,
                Some("Pro"),
                vec![
                    ("five_hour", "5-hour", 33.0, Some(1_778_670_307_000), None),
                    ("seven_day", "7-day", 12.0, Some(1_779_275_107_000), None),
                    ("extra", "Credits", 0.0, None, Some("45.25")),
                ],
            ),
            (
                r#"{"plan_type":"business","rate_limit":{"primary_window":{"used_percent":1,"limit_window_seconds":604800}}}"#,
                Some("Business"),
                vec![("seven_day", "7-day", 1.0, None, None)],
            ),
            (
                r#"{"plan_type":"team","rate_limit":{"primary_window":{"used_percent":100}},"credits":{"has_credits":true,"balance":null},"spend_control":{"individual_limit":{"limit":"500","used":"500","used_percent":100,"reset_at":1788220800}}}"#,
                Some("Team"),
                vec![
                    ("five_hour", "5-hour", 100.0, None, None),
                    (
                        "billing",
                        "Monthly",
                        100.0,
                        Some(1_788_220_800_000),
                        Some("500 of 500 credits"),
                    ),
                ],
            ),
            (
                r#"{"planType":"edu_plus","primary_window":{"utilization":9},"individualLimit":{"limit":2000,"used":150,"resetsAt":"2026-09-01T00:00:00Z"},"credits":{"has_credits":"true","unlimited":0,"balance":" 3 "}}"#,
                Some("Edu Plus"),
                vec![
                    ("five_hour", "5-hour", 9.0, None, None),
                    (
                        "billing",
                        "Monthly",
                        7.5,
                        Some(1_788_220_800_000),
                        Some("150 of 2,000 credits"),
                    ),
                    ("extra", "Credits", 0.0, None, Some("3")),
                ],
            ),
            (
                r#"{"rate_limit":{"individual_limit":{"used_percent":12.5}}}"#,
                None,
                vec![("billing", "Monthly", 12.5, None, None)],
            ),
        ] {
            let q = parse_usage(&obj(raw)).unwrap();
            assert_eq!(q.plan.as_deref(), plan, "{raw}");
            assert_eq!(q.windows.iter().map(row).collect::<Vec<_>>(), want, "{raw}");
        }
        for raw in [
            r#"{"rate_limit":{"individual_limit":{"enforcement_mode":"OFF","limit":5,"used":1}}}"#,
            r#"{"rate_limit":{"individual_limit":{"limit":0,"used":3}}}"#,
            "{}",
        ] {
            assert!(parse_usage(&obj(raw)).is_err(), "{raw}");
        }
    }

    #[tokio::test]
    async fn the_answer_names_the_account_before_the_token() {
        let bearer = |claims: serde_json::Value| {
            format!("Bearer h.{}.s", URL_SAFE_NO_PAD.encode(claims.to_string()))
        };
        let profile = bearer(json!({"https://api.openai.com/profile": {"email": "at@x.io"}}));
        for (auth, email, want) in [
            (profile.clone(), json!("me@x.io"), Some("me@x.io")),
            (profile, json!(null), Some("at@x.io")),
            (
                bearer(json!({"email": "top@x.io"})),
                json!(" "),
                Some("top@x.io"),
            ),
            ("Bearer opaque".into(), json!(null), None),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(AUTHORIZATION, auth.parse().unwrap());
            let usage = json!({"email": email, "primary_window": {"used_percent": 5}});
            let q = Wham::default()
                .quota(headers, (200, usage.to_string().into()))
                .await
                .unwrap();
            assert_eq!(q.email.as_deref(), want, "{usage}");
        }
    }

    #[test]
    fn monthly_usage() {
        let w = parse_monthly(&obj(
            r#"{"currentMonthUsage":"1500","effectiveMonthlyLimit":{"limit":"1000","enforcementMode":"soft"}}"#,
        ))
        .unwrap();
        assert_eq!(
            row(&w),
            (
                "billing",
                "Monthly",
                100.0,
                None,
                Some("1,500 of 1,000 credits")
            )
        );
        for m in [
            json!({"effective_monthly_limit": {"limit": 0}}),
            json!({"current_month_usage": 10, "effective_monthly_limit": {"limit": 1000, "enforcement_mode": "none"}}),
            json!({}),
        ] {
            assert_eq!(parse_monthly(m.as_object().unwrap()), None, "{m}");
        }
    }

    #[test]
    fn credit_amounts() {
        for (n, want) in [
            (0.0, "0"),
            (999.5, "1,000"),
            (297.4, "297"),
            (150_000.0, "150,000"),
            (1_234_567.5, "1,234,568"),
            (-500.0, "0"),
        ] {
            assert_eq!(thousands(n), want);
        }
    }
}
