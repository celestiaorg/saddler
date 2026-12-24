use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde_json::json;

use super::*;
use crate::ClientInfo;
use crate::usage::testserver::serve;

const TWO_WINDOWS: &str = r#"{"five_hour":{"utilization":10},"seven_day":{"utilization":2}}"#;
const HOUR_MS: i64 = 3_600_000;

fn credentials(access: &str, expires_in: i64) -> String {
    let at = chrono::Utc::now().timestamp_millis() + expires_in;
    json!({"claudeAiOauth": {"accessToken": access, "refreshToken": "r", "expiresAt": at}})
        .to_string()
}

/// A probe on the credentials file in `dir`. Its `claude` writes `renewed`
/// there and logs each run to `runs`.
fn probe(dir: &Path, url: String, stored: &str, renewed: &str) -> ClaudeUsage {
    let file = dir.join(".credentials.json");
    std::fs::write(&file, stored).unwrap();
    std::fs::write(dir.join("renewed"), renewed).unwrap();
    let bin = dir.join("claude");
    std::fs::write(
        &bin,
        format!(
            "#!/bin/sh\ncd '{}'\necho \"$@\" >> runs\ncp renewed .credentials.json\n",
            dir.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let dir = dir.to_string_lossy().into_owned();
    ClaudeUsage {
        provider: Arc::new(ClaudeProvider::new(ClaudeConfig {
            bin: bin.to_string_lossy().into_owned(),
            env: [("CLAUDE_CONFIG_DIR", &dir), ("HOME", &dir)]
                .map(|(k, v)| (k.to_owned(), v.clone()))
                .into(),
            client: ClientInfo {
                name: "my-app".into(),
                title: "My App".into(),
                version: "1.2".into(),
            },
            ..Default::default()
        })),
        http: client(),
        url,
        keychain: false,
    }
}

fn runs(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("runs")).unwrap_or_default()
}

#[tokio::test]
async fn reads_a_current_login_as_the_app() {
    let (url, seen) = serve(|_| (200, TWO_WINDOWS)).await;
    let dir = tempfile::tempdir().unwrap();
    let p = probe(dir.path(), url, &credentials("tok", HOUR_MS), "");
    assert_eq!(p.fetch().await.unwrap().windows.len(), 2);
    let seen = seen.lock();
    for (k, v) in [
        ("authorization", "Bearer tok"),
        ("anthropic-beta", "oauth-2025-04-20"),
        ("user-agent", "my-app/1.2"),
    ] {
        assert_eq!(seen[0].header(k), v);
    }
    assert_eq!(runs(dir.path()), "");
}

#[tokio::test]
async fn names_the_account_of_the_config_dir() {
    let (url, _) = serve(|_| (200, TWO_WINDOWS)).await;
    let (dir, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let account = |email: &str| json!({"oauthAccount": {"emailAddress": email}}).to_string();
    std::fs::write(home.path().join(".claude.json"), account("home@x.io")).unwrap();
    let mut p = probe(dir.path(), url, &credentials("tok", HOUR_MS), "");
    let mut cfg = (*p.provider.cfg()).clone();
    let home = home.path().to_string_lossy().into_owned();
    cfg.env.insert("HOME".into(), home);
    p.provider = Arc::new(ClaudeProvider::new(cfg.clone()));
    assert_eq!(p.fetch().await.unwrap().email, None);
    std::fs::write(dir.path().join(".claude.json"), account("dir@x.io")).unwrap();
    assert_eq!(p.fetch().await.unwrap().email.as_deref(), Some("dir@x.io"));
    cfg.env.insert("CLAUDE_CONFIG_DIR".into(), String::new());
    assert_eq!(account_email(&cfg).as_deref(), Some("home@x.io"));
}

/// An expired, a refused and a refresh-only login are each renewed once.
#[tokio::test]
async fn a_stale_login_is_renewed_by_claude() {
    for (stored, want) in [
        (credentials("stale", -1), vec!["Bearer fresh"]),
        (
            credentials("stale", HOUR_MS),
            vec!["Bearer stale", "Bearer fresh"],
        ),
        (r#"{"refreshToken":"r"}"#.into(), vec!["Bearer fresh"]),
    ] {
        let (url, seen) = serve(|r| match r.header("authorization") {
            "Bearer fresh" => (200, TWO_WINDOWS),
            _ => (401, ""),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let p = probe(dir.path(), url, &stored, &credentials("fresh", HOUR_MS));
        assert_eq!(p.fetch().await.unwrap().windows.len(), 2, "{stored}");
        let seen = seen.lock();
        let auths: Vec<_> = seen.iter().map(|s| s.header("authorization")).collect();
        assert_eq!(auths, want, "{stored}");
        assert_eq!(runs(dir.path()), "auth status\n", "{stored}");
    }
}

#[tokio::test]
async fn a_login_that_vanishes_on_renewal_is_still_tried() {
    let (url, _) = serve(|_| (200, TWO_WINDOWS)).await;
    let dir = tempfile::tempdir().unwrap();
    let p = probe(dir.path(), url, &credentials("stale", -1), "{}");
    assert_eq!(p.fetch().await.unwrap().windows.len(), 2);
}

#[tokio::test]
async fn failures_keep_their_kind() {
    for (status, expires_in, kind, renewals) in [
        (401, -1, ErrorKind::Auth, 1),
        (401, HOUR_MS, ErrorKind::Auth, 1),
        (403, HOUR_MS, ErrorKind::Auth, 0),
        (429, HOUR_MS, ErrorKind::Transient, 0),
        (500, HOUR_MS, ErrorKind::Transient, 0),
        (200, HOUR_MS, ErrorKind::Failed, 0),
    ] {
        let (url, seen) = serve(move |_| (status, "{}")).await;
        let dir = tempfile::tempdir().unwrap();
        let login = credentials("stale", expires_in);
        let e = probe(dir.path(), url, &login, &login)
            .fetch()
            .await
            .unwrap_err();
        assert_eq!(e.kind, kind, "{status}");
        assert_eq!(runs(dir.path()).lines().count(), renewals, "{status}");
        assert_eq!(seen.lock().len(), 1, "{status}: retried the same token");
        assert!(!e.message.contains("stale"), "{e}");
    }
}

#[tokio::test]
async fn signed_out_sends_and_spawns_nothing() {
    let (url, seen) = serve(|_| (200, TWO_WINDOWS)).await;
    let dir = tempfile::tempdir().unwrap();
    let e = probe(dir.path(), url, "{}", "").fetch().await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Auth);
    assert!(seen.lock().is_empty() && runs(dir.path()).is_empty());
}

#[test]
fn logins_parse() {
    for (raw, access, refresh, expires_at) in [
        ("  sk-ant-oat01-abc \n", "sk-ant-oat01-abc", "", 0),
        (
            r#"{"claudeAiOauth":{"accessToken":"a","refreshToken":"r","expiresAt":1787565508430}}"#,
            "a",
            "r",
            1_787_565_508_430,
        ),
        (r#"{"access_token":"a"}"#, "a", "", 0),
        (
            r#"{"oauthAccount":{"accessToken":"o","expires_at":"2026-08-21T01:00:00Z"}}"#,
            "o",
            "",
            1_787_274_000_000,
        ),
        (r#"{"claude":{"refresh_token":"r"}}"#, "", "r", 0),
        (
            r#"{"token":"t","claudeAiOAuth":{"accessToken":"ignored"}}"#,
            "t",
            "",
            0,
        ),
        ("not-json", "", "", 0),
        ("{}", "", "", 0),
    ] {
        let l = parse_login(raw.as_bytes());
        assert_eq!(
            (l.access.as_str(), l.refresh.as_str(), l.expires_at),
            (access, refresh, expires_at),
            "{raw}"
        );
    }
}

#[test]
fn the_newer_login_wins() {
    for (keychain, file, want) in [
        (Some(("kc", 1000)), Some(("file", 2000)), Some("file")),
        (Some(("kc", 2000)), Some(("file", 1000)), Some("kc")),
        (Some(("kc", 0)), Some(("file", 0)), Some("kc")),
        (Some(("kc", 0)), Some(("file", 2000)), Some("file")),
        (None, Some(("file", 2000)), Some("file")),
        (Some(("kc", 1000)), None, Some("kc")),
        (None, None, None),
    ] {
        assert_eq!(newer_login(keychain, file, |l| l.1).map(|l| l.0), want);
    }
}

#[tokio::test]
async fn a_config_dir_without_a_login_does_not_use_homes() {
    let (url, seen) = serve(|_| (200, TWO_WINDOWS)).await;
    let (dir, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut p = probe(dir.path(), url, "", "");
    std::fs::create_dir(home.path().join(".claude")).unwrap();
    std::fs::write(
        home.path().join(".claude/.credentials.json"),
        credentials("other", HOUR_MS),
    )
    .unwrap();
    let mut cfg = (*p.provider.cfg()).clone();
    let home = home.path().to_string_lossy().into_owned();
    cfg.env.insert("HOME".into(), home);
    p.provider = Arc::new(ClaudeProvider::new(cfg));
    assert_eq!(p.fetch().await.unwrap_err().kind, ErrorKind::Auth);
    assert!(seen.lock().is_empty());
}

#[test]
fn a_config_dir_replaces_home() {
    let cfg = |config_dir: &str| ClaudeConfig {
        env: [("CLAUDE_CONFIG_DIR", config_dir), ("HOME", "/home/u")]
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .into(),
        ..Default::default()
    };
    let paths = |config_dir: &str| credential_paths(&cfg(config_dir));
    assert_eq!(
        paths("/cfg"),
        ["/cfg/.credentials.json", "/cfg/credentials.json"].map(PathBuf::from)
    );
    assert_eq!(paths("")[0], Path::new("/home/u/.claude/.credentials.json"));
    let item = "Claude Code-credentials";
    assert_eq!(cfg("").keychain_service(), item);
    assert_eq!(cfg("/cfg").keychain_service(), format!("{item}-2e96833a"));
}

fn windows(raw: &str) -> Vec<(String, String, f64)> {
    parse_usage(&serde_json::from_str(raw).unwrap())
        .unwrap()
        .windows
        .into_iter()
        .map(|w| (w.id, w.label, w.used_pct))
        .collect()
}

#[test]
fn usage_with_every_kind_of_window() {
    let raw = r#"{"subscription_type":"max","five_hour":{"utilization":78.5,"resets_at":"2026-08-21T01:00:00Z"},"seven_day":{"used_percentage":13,"resets_at":1775808000},"seven_day_opus":{"used_percent":4.2},"extra_usage":{"is_enabled":true,"used_credits":1234,"monthly_limit":5000},"limits":[{"kind":"weekly_scoped","percent":54,"resets_at":"2026-08-28T00:00:00Z","scope":{"model":{"display_name":"Fable"}}}]}"#;
    let q = parse_usage(&serde_json::from_str(raw).unwrap()).unwrap();
    assert_eq!(q.plan.as_deref(), Some("max"));
    let got: Vec<_> = q
        .windows
        .iter()
        .map(|w| {
            let detail = w.detail.as_deref();
            (
                w.id.as_str(),
                w.label.as_str(),
                w.used_pct,
                w.resets_at_ms,
                detail,
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            ("five_hour", "5-hour", 78.5, Some(1_787_274_000_000), None),
            ("seven_day", "7-day", 13.0, Some(1_775_808_000_000), None),
            ("seven_day_opus", "Opus (7-day)", 4.2, None, None),
            (
                "seven_day_fable",
                "Fable (7-day)",
                54.0,
                Some(1_787_875_200_000),
                None
            ),
            ("extra", "Extra", 24.68, None, Some("$12.34 of $50.00")),
        ]
    );
}

#[test]
fn usage_shapes() {
    let (five, seven) = (("five_hour", "5-hour"), ("seven_day", "7-day"));
    let fable = ("seven_day_fable", "Fable (7-day)");
    for (raw, want) in [
        // Among rows of one window, the active one counts.
        (
            r#"{"limits":[{"kind":"session","percent":0,"is_active":false},{"kind":"session","percent":18,"is_active":true},{"kind":"weekly_all","percent":22}]}"#,
            vec![(five, 18.0), (seven, 22.0)],
        ),
        // A window with only an inactive row still shows it.
        (
            r#"{"limits":[{"kind":"session","percent":30,"is_active":false},{"kind":"weekly_all","percent":40,"is_active":false},{"kind":"weekly_scoped","percent":90,"is_active":true,"scope":{"model":{"display_name":"Fable"}}}]}"#,
            vec![(five, 30.0), (seven, 40.0), (fable, 90.0)],
        ),
        (
            r#"{"five_hour":{"utilization":1},"limits":[{"kind":"weekly_scoped","percent":11,"scope":{"model":{"display_name":"Opus 4.5"}}},{"kind":"weekly_scoped","percent":22,"scope":{"model":{"display_name":"Claude Opus 4.5"}}},{"kind":"weekly_scoped","percent":10,"scope":{"model":{"display_name":"Opus 5"}}}]}"#,
            vec![
                (five, 1.0),
                (("seven_day_opus_4.5", "Opus 4.5 (7-day)"), 11.0),
                (("seven_day_opus_5", "Opus 5 (7-day)"), 10.0),
            ],
        ),
        (
            r#"{"five_hour":{"utilization":8},"rate_limits":{"model_scoped":[{"kind":"session","display_name":"Fable","utilization":91},{"display_name":"Fable","utilization":37}]}}"#,
            vec![(five, 8.0), (fable, 37.0)],
        ),
        (
            r#"{"five_hour":{"utilization":8},"model_scoped":[{"name":"claude-fable-5-1","utilization":40},{"name":"x","window":"monthly","utilization":5},{"name":"weird name","kind":"weekly","utilization":150}]}"#,
            vec![
                (five, 8.0),
                (("seven_day_fable_5_1", "Fable 5.1 (7-day)"), 40.0),
                (("seven_day_weird_name", "Weird Name (7-day)"), 100.0),
            ],
        ),
        (
            r#"{"fiveHour":{"percent":-5},"sevenDay":{"usedPercent":"12"},"extra":{"isEnabled":false,"utilization":3}}"#,
            vec![(five, 0.0), (seven, 12.0)],
        ),
        (
            r#"{"five_hour":{"utilization":null,"used_percent":3},"seven_day":{"resets_at":1},"extra_usage":{"usedCredits":550,"monthlyLimit":0}}"#,
            vec![(five, 3.0)],
        ),
    ] {
        let want: Vec<_> = want
            .into_iter()
            .map(|((id, label), pct)| (id.to_owned(), label.to_owned(), pct))
            .collect();
        assert_eq!(windows(raw), want, "{raw}");
    }
}
