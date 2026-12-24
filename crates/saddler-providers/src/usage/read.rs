//! The usage requests and loose readers over their JSON: field names and
//! number encodings vary by build and plan.

use std::time::Duration;

use saddler_core::{ErrorKind, ProviderError};
use serde_json::{Map, Value};

use crate::usage::{Quota, QuotaWindow};

pub(crate) type Obj = Map<String, Value>;

/// A response's status and body.
pub(crate) type Answer = (u16, Vec<u8>);

const TIMEOUT: Duration = Duration::from_secs(15);

pub(crate) fn client() -> reqwest::Client {
    crate::http::client(|b| b.timeout(TIMEOUT))
}

#[cfg(any(feature = "claude", feature = "codex", feature = "compatible"))]
pub(crate) fn user_agent(c: &crate::ClientInfo) -> String {
    format!("{}/{}", c.name, c.version)
}

pub(crate) async fn send(req: reqwest::RequestBuilder) -> Result<Answer, ProviderError> {
    let failed = |e: reqwest::Error| {
        let kind = if e.is_builder() {
            ErrorKind::Failed
        } else {
            ErrorKind::Transient
        };
        ProviderError::new(kind, e.to_string())
    };
    let resp = req
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(failed)?;
    let status = resp.status().as_u16();
    Ok((status, resp.bytes().await.map_err(failed)?.to_vec()))
}

/// The body of a 2xx answer as an object, else the error its status means.
pub(crate) fn body((status, raw): Answer) -> Result<Obj, ProviderError> {
    if !(200..300).contains(&status) {
        let kind = match status {
            401 | 403 => ErrorKind::Auth,
            429 | 500.. => ErrorKind::Transient,
            _ => ErrorKind::Failed,
        };
        let text = String::from_utf8_lossy(&raw);
        let text: String = text.trim().chars().take(180).collect();
        return Err(ProviderError::new(kind, format!("HTTP {status}: {text}")));
    }
    serde_json::from_slice(&raw).map_err(|e| unreadable(&e.to_string()))
}

pub(crate) fn unreadable(why: &str) -> ProviderError {
    ProviderError::failed(format!("unreadable usage response: {why}"))
}

/// A quota of `windows`; none is an unreadable answer, not an unused plan.
pub(crate) fn quota(
    plan: Option<String>,
    windows: Vec<QuotaWindow>,
) -> Result<Quota, ProviderError> {
    if windows.is_empty() {
        return Err(unreadable("no usage windows"));
    }
    Ok(Quota {
        email: None,
        plan,
        windows,
        models: Vec::new(),
    })
}

/// Runs a login refresh to its end even when the caller drops the probe:
/// refresh tokens are single-use, so one spent but not saved is a lost login.
pub(crate) async fn detached<T: Send + 'static>(
    refresh: impl Future<Output = T> + Send + 'static,
) -> Result<T, ProviderError> {
    tokio::spawn(refresh)
        .await
        .map_err(|e| ProviderError::failed(e.to_string()))
}

/// The first of `keys` that is present and not `null`.
pub(crate) fn field<'a>(m: &'a Obj, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|k| m.get(*k).filter(|v| !v.is_null()))
}

pub(crate) fn object<'a>(m: &'a Obj, keys: &[&str]) -> Option<&'a Obj> {
    keys.iter().find_map(|k| m.get(*k)?.as_object())
}

/// The first of `keys` that is a non-blank string, trimmed.
pub(crate) fn string(m: &Obj, keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|k| m.get(*k)?.as_str())
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_owned)
}

fn as_number(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok().filter(|n: &f64| n.is_finite()),
        _ => None,
    }
    .unwrap_or(0.0)
}

pub(crate) fn number(m: &Obj, keys: &[&str]) -> f64 {
    field(m, keys).map_or(0.0, as_number)
}

#[cfg(any(feature = "claude", feature = "codex", feature = "compatible"))]
pub(crate) fn flag(m: &Obj, keys: &[&str]) -> Option<bool> {
    field(m, keys).map(|v| match v {
        Value::Bool(b) => *b,
        Value::String(s) => s.eq_ignore_ascii_case("true"),
        v => as_number(v) != 0.0,
    })
}

/// A percentage clamped to 0..=100.
pub(crate) fn percent(m: &Obj, keys: &[&str]) -> Option<f64> {
    field(m, keys).map(|v| as_number(v).clamp(0.0, 100.0))
}

#[cfg(any(feature = "claude", feature = "codex", feature = "compatible"))]
pub(crate) fn used_pct(m: &Obj) -> Option<f64> {
    percent(
        m,
        &[
            "used_percentage",
            "used_percent",
            "utilization",
            "usedPercent",
            "percent",
        ],
    )
}

pub(crate) fn share(used: f64, limit: f64) -> f64 {
    (used / limit * 100.0).clamp(0.0, 100.0)
}

#[cfg(any(feature = "claude", feature = "codex", feature = "compatible"))]
pub(crate) fn resets_at(m: &Obj) -> Option<i64> {
    field(m, &["resets_at", "resetsAt", "reset_at", "resetAt"]).and_then(unix_ms)
}

/// Unix seconds, unix milliseconds or RFC 3339.
pub(crate) fn unix_ms(v: &Value) -> Option<i64> {
    if let Some(t) = v
        .as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s.trim()).ok())
    {
        return Some(t.timestamp_millis());
    }
    let n = as_number(v);
    let ms = if n > 1e12 { n as i64 } else { n as i64 * 1000 };
    (ms > 0).then_some(ms)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn reset_times() {
        for (v, want) in [
            (json!("2026-08-21T01:00:00Z"), Some(1_787_274_000_000)),
            (
                json!("2026-08-21T01:00:00.5+02:00"),
                Some(1_787_266_800_500),
            ),
            (json!(1_775_808_000), Some(1_775_808_000_000)),
            (json!(1_775_808_000_123_i64), Some(1_775_808_000_123)),
            (json!("1775808000"), Some(1_775_808_000_000)),
            (json!(""), None),
            (json!(null), None),
            (json!(-4), None),
            (json!("garbage"), None),
            (json!(0.5), None),
            (json!(true), None),
        ] {
            assert_eq!(unix_ms(&v), want, "{v}");
        }
    }

    #[test]
    fn statuses_map_to_kinds() {
        for (status, kind) in [
            (401, ErrorKind::Auth),
            (403, ErrorKind::Auth),
            (429, ErrorKind::Transient),
            (503, ErrorKind::Transient),
            (404, ErrorKind::Failed),
        ] {
            let e = body((status, b" boom \n".to_vec())).unwrap_err();
            assert_eq!(
                (e.kind, e.message),
                (kind, format!("HTTP {status}: boom")),
                "{status}"
            );
        }
        for raw in ["nope", "[]", "null"] {
            let e = body((200, raw.into())).unwrap_err();
            assert_eq!(e.kind, ErrorKind::Failed, "{raw}");
        }
    }

    #[tokio::test]
    async fn an_unreachable_service_is_transient() {
        let e = send(client().get("http://127.0.0.1:1")).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Transient);
        let e = send(client().get("http://127.0.0.1:1").bearer_auth("se\ncret"))
            .await
            .unwrap_err();
        assert_eq!(e.kind, ErrorKind::Failed);
        assert!(!e.message.contains("cret"), "{e}");
    }
}
