//! Quota of the Claude Code login on this machine.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use saddler_core::{ErrorKind, ProviderError};
use serde_json::Value;

use crate::claude::status::{CMD_TIMEOUT, output};
use crate::claude::{ClaudeConfig, ClaudeProvider, LOGIN_HINT, newer_login};
use crate::usage::read::{
    Answer, Obj, body, client, detached, field, flag, number, object, quota, resets_at, send,
    share, string, unix_ms, used_pct, user_agent,
};
use crate::usage::{Quota, QuotaWindow, UsageProbe};

/// A token this close to its expiry is renewed before the request.
const LEEWAY_MS: i64 = 2 * 60 * 1000;

struct ClaudeUsage {
    provider: Arc<ClaudeProvider>,
    http: reqwest::Client,
    url: String,
    /// Whether to look in the macOS Keychain.
    keychain: bool,
}

impl ClaudeProvider {
    /// Reads the quota of the Claude Code login: the macOS Keychain item or
    /// the credentials file, whichever is newer. An expired login is renewed
    /// by running `claude auth status`; saddler never spends the refresh
    /// token itself. macOS may ask the user to allow the Keychain read.
    pub fn usage_probe(self: &Arc<Self>) -> Arc<dyn UsageProbe> {
        Arc::new(ClaudeUsage {
            provider: self.clone(),
            http: client(),
            url: "https://api.anthropic.com/api/oauth/usage".into(),
            keychain: cfg!(target_os = "macos"),
        })
    }
}

impl ClaudeUsage {
    async fn login(&self) -> Login {
        let keychain = if self.keychain {
            keychain_login(&self.provider.cfg()).await
        } else {
            Login::default()
        };
        let file = credential_paths(&self.provider.cfg())
            .iter()
            .filter_map(|p| std::fs::read(p).ok())
            .map(|raw| parse_login(&raw))
            .find(Login::exists);
        let keychain = Some(keychain).filter(Login::exists);
        newer_login(keychain, file, |l| l.expires_at).unwrap_or_default()
    }

    /// Has Claude Code renew its login. Spending the single-use refresh token
    /// here would race it and could sign the machine out.
    async fn renew(&self) -> Result<(), ProviderError> {
        let cfg = self.provider.cfg();
        detached(async move {
            let bin = cfg.resolved_bin();
            let _ =
                tokio::time::timeout(CMD_TIMEOUT, output(&cfg, &bin, &["auth", "status"])).await;
        })
        .await
    }

    async fn usage(&self, access: &str) -> Result<Answer, ProviderError> {
        let req = self
            .http
            .get(&self.url)
            .bearer_auth(access)
            .header("anthropic-beta", "oauth-2025-04-20")
            .header("User-Agent", user_agent(&self.provider.cfg().client));
        send(req).await
    }
}

#[async_trait::async_trait]
impl UsageProbe for ClaudeUsage {
    async fn fetch(&self) -> Result<Quota, ProviderError> {
        let mut login = self.login().await;
        let expired = login.expired(chrono::Utc::now().timestamp_millis());
        if expired {
            self.renew().await?;
            let next = self.login().await;
            if !next.access.is_empty() {
                login = next;
            }
        }
        if login.access.is_empty() {
            return Err(ProviderError::new(
                ErrorKind::Auth,
                format!("no Claude Code login: run `{LOGIN_HINT}`"),
            ));
        }
        let mut answer = self.usage(&login.access).await?;
        if answer.0 == 401 && !expired {
            self.renew().await?;
            let next = self.login().await.access;
            if !next.is_empty() && next != login.access {
                answer = self.usage(&next).await?;
            }
        }
        let mut q = parse_usage(&body(answer)?)?;
        q.email = account_email(&self.provider.cfg());
        Ok(q)
    }
}

/// The account Claude Code last signed in, from its `.claude.json`: the login
/// itself does not name one.
fn account_email(cfg: &ClaudeConfig) -> Option<String> {
    let dir = cfg.var("CLAUDE_CONFIG_DIR").or_else(|| cfg.var("HOME"))?;
    let raw = std::fs::read(PathBuf::from(dir).join(".claude.json")).ok()?;
    let m: Obj = serde_json::from_slice(&raw).ok()?;
    string(object(&m, &["oauthAccount"])?, &["emailAddress"])
}

/// Claude Code's stored OAuth tokens.
#[derive(Default)]
struct Login {
    access: String,
    refresh: String,
    /// Unix ms; 0 when unknown.
    expires_at: i64,
}

impl Login {
    fn exists(&self) -> bool {
        !self.access.is_empty() || !self.refresh.is_empty()
    }

    fn expired(&self, now_ms: i64) -> bool {
        if self.access.is_empty() {
            return !self.refresh.is_empty();
        }
        self.expires_at > 0 && now_ms + LEEWAY_MS >= self.expires_at
    }
}

async fn keychain_login(cfg: &ClaudeConfig) -> Login {
    let mut cmd = tokio::process::Command::new("security");
    cmd.args(["find-generic-password", "-s", &cfg.keychain_service(), "-w"])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(CMD_TIMEOUT, cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => parse_login(&out.stdout),
        _ => Login::default(),
    }
}

/// Where Claude Code keeps its login without a Keychain, as the `claude` that
/// `cfg` spawns sees it. A custom config dir may be another account's, so
/// `$HOME` is no fallback for it.
fn credential_paths(cfg: &ClaudeConfig) -> Vec<PathBuf> {
    if let Some(dir) = cfg.var("CLAUDE_CONFIG_DIR").map(PathBuf::from) {
        return vec![dir.join(".credentials.json"), dir.join("credentials.json")];
    }
    let Some(home) = cfg.var("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    vec![
        home.join(".claude/.credentials.json"),
        home.join(".claude/credentials.json"),
        home.join(".claude.json"),
    ]
}

/// A bare token, or the credentials JSON.
fn parse_login(raw: &[u8]) -> Login {
    let text = String::from_utf8_lossy(raw);
    let text = text.trim();
    if text.starts_with("sk-ant-") {
        return Login {
            access: text.to_owned(),
            ..Default::default()
        };
    }
    let Ok(m) = serde_json::from_str::<Obj>(text) else {
        return Login::default();
    };
    let nested = [
        "claudeAiOauth",
        "claudeAiOAuth",
        "oauth",
        "oauthAccount",
        "claude",
    ];
    std::iter::once(&m)
        .chain(nested.iter().filter_map(|k| object(&m, &[k])))
        .map(|m| Login {
            access: string(m, &["accessToken", "access_token", "token"]).unwrap_or_default(),
            refresh: string(m, &["refreshToken", "refresh_token"]).unwrap_or_default(),
            expires_at: field(m, &["expiresAt", "expires_at"])
                .and_then(unix_ms)
                .unwrap_or(0),
        })
        .find(Login::exists)
        .unwrap_or_default()
}

fn parse_usage(m: &Obj) -> Result<Quota, ProviderError> {
    let mut w = Windows::default();
    for (keys, id, label) in [
        (
            ["five_hour", "fiveHour", "session"].as_slice(),
            "five_hour",
            "5-hour",
        ),
        (&["seven_day", "sevenDay", "weekly"], "seven_day", "7-day"),
    ] {
        w.add(object(m, keys), id, label);
    }
    for (keys, model) in [
        (["seven_day_opus", "sevenDayOpus"], "opus"),
        (["seven_day_sonnet", "sevenDaySonnet"], "sonnet"),
        (["seven_day_fable", "sevenDayFable"], "fable"),
    ] {
        w.add_model(object(m, &keys), model);
    }
    for row in rows(m, &["limits"]) {
        match string(row, &["kind"]).as_deref() {
            Some("session") => w.add(Some(row), "five_hour", "5-hour"),
            Some("weekly_all" | "weekly") => w.add(Some(row), "seven_day", "7-day"),
            Some("weekly_scoped") => w.add_model(Some(row), &model_name(row)),
            _ => {}
        }
    }
    let scoped = &["model_scoped", "modelScoped"];
    let limits = object(m, &["rate_limits", "rateLimits"]);
    for row in rows(m, scoped)
        .chain(limits.into_iter().flat_map(|l| rows(l, scoped)))
        .filter(|row| weekly(row))
    {
        w.add_model(Some(row), &model_name(row));
    }
    let mut windows = w.windows;
    windows.extend(object(m, &["extra", "extra_usage", "extraUsage"]).and_then(extra));
    quota(string(m, &["subscription_type"]), windows)
}

fn rows<'a>(m: &'a Obj, keys: &[&str]) -> impl Iterator<Item = &'a Obj> + use<'a> {
    field(m, keys)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
}

/// The windows found so far, one per id.
#[derive(Default)]
struct Windows {
    windows: Vec<QuotaWindow>,
    /// Ids whose row was marked inactive.
    inactive: HashSet<String>,
}

impl Windows {
    /// Adds the limit in `row`. The first row of an id wins, except that an
    /// active one replaces an inactive one. `is_active` marks the binding cap,
    /// so an inactive row alone is still the window's real usage.
    fn add(&mut self, row: Option<&Obj>, id: &str, label: &str) {
        let Some((row, used_pct)) = row.and_then(|r| Some((r, used_pct(r)?))) else {
            return;
        };
        let active = flag(row, &["is_active", "isActive"]).unwrap_or(true);
        let w = QuotaWindow {
            id: id.into(),
            label: label.into(),
            used_pct,
            resets_at_ms: resets_at(row),
            detail: None,
        };
        if let Some(have) = self.windows.iter_mut().find(|w| w.id == id) {
            if active && self.inactive.remove(id) {
                *have = w;
            }
            return;
        }
        self.windows.push(w);
        if !active {
            self.inactive.insert(id.into());
        }
    }

    /// Adds a weekly limit on one model, by display name or model id.
    fn add_model(&mut self, row: Option<&Obj>, name: &str) {
        let slug = name.trim().to_lowercase().replace([' ', '-'], "_");
        let slug = slug.strip_prefix("claude_").unwrap_or(&slug);
        if !slug.is_empty() {
            let label = format!("{} (7-day)", model_label(slug));
            self.add(row, &format!("seven_day_{slug}"), &label);
        }
    }
}

/// `fable_5_1` as `Fable 5.1`.
fn model_label(slug: &str) -> String {
    let mut out = String::new();
    for word in slug.split('_').filter(|w| !w.is_empty()) {
        let version = word.bytes().all(|b| b.is_ascii_digit());
        if version && out.ends_with(|c: char| c.is_ascii_digit()) {
            out.push('.');
        } else if !out.is_empty() {
            out.push(' ');
        }
        let mut chars = word.chars();
        out.extend(chars.next().map(|c| c.to_ascii_uppercase()));
        out.push_str(chars.as_str());
    }
    out
}

fn model_name(row: &Obj) -> String {
    let keys = &["display_name", "displayName", "name"];
    object(row, &["scope"])
        .and_then(|s| object(s, &["model"]))
        .and_then(|m| string(m, keys))
        .or_else(|| string(row, keys))
        .unwrap_or_default()
}

/// Whether a per-model row is a weekly limit; one that does not say is.
fn weekly(row: &Obj) -> bool {
    string(row, &["kind", "period", "window"]).is_none_or(|kind| {
        let kind = kind.to_lowercase();
        kind == "7d" || kind == "7-day" || kind.contains("week") || kind.contains("seven")
    })
}

/// Pay-as-you-go credits, in cents; `None` when off or unused.
fn extra(block: &Obj) -> Option<QuotaWindow> {
    if flag(block, &["is_enabled", "isEnabled"]) == Some(false) {
        return None;
    }
    let used = number(block, &["used_credits", "usedCredits"]);
    let limit = number(block, &["monthly_limit", "monthlyLimit"]);
    let capped = limit > 0.0;
    let w = QuotaWindow {
        id: "extra".into(),
        label: "Extra".into(),
        used_pct: if capped {
            share(used, limit)
        } else {
            used_pct(block).unwrap_or(0.0)
        },
        resets_at_ms: resets_at(block),
        detail: capped.then(|| format!("${:.2} of ${:.2}", used / 100.0, limit / 100.0)),
    };
    (capped || w.used_pct > 0.0 || w.resets_at_ms.is_some()).then_some(w)
}

#[cfg(test)]
mod tests;
