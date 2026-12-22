//! Status probes. Each spins up a throwaway bridge, independent of the pooled
//! ones, so a key can be validated before it is saved and a bad key never
//! wedges a running bridge.

use std::path::Path;
use std::time::Duration;

use saddler_core::{Problem, ProviderStatus};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::cursor::bridge::{Bridge, BridgeConfig};
use crate::cursor::client::Model;
use crate::cursor::install::PINNED_SDK_VERSION;
use crate::cursor::locate::{owned_bridge_root, sdk_version};

/// Bounds a probe: the first bridge start pays the Node cold start.
const CURSOR_PROBE_TIMEOUT: Duration = Duration::from_secs(120);

/// The status card.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CursorStatus {
    /// A bridge was found (see [`CursorConfig::bridge_path`](super::CursorConfig::bridge_path)).
    pub bridge_installed: bool,
    /// The bridge launcher in use.
    pub bridge_path: String,
    /// The installed cursor-sdk pin from manifest.json.
    pub bridge_version: String,
    /// The release [`crate::cursor::CursorProvider::install`] installs.
    pub pinned_version: String,
    /// The `install_dir` bridge is behind the pin: offer a reinstall.
    pub update_available: bool,
    /// The key works (the bridge accepted it).
    pub authenticated: bool,
    /// A short identity for toasts (email or API key name).
    pub account: String,
    /// The Cursor dashboard name of the key in use.
    #[serde(rename = "apiKeyName")]
    pub api_key_name: String,
    /// The account email.
    pub email: String,
    /// The account display name.
    pub name: String,
    /// How many models the key may use.
    pub model_count: i64,
    /// Why the bridge or key failed, for display.
    pub error: String,
    /// The key was minted from a browser sign-in.
    pub browser_login: bool,
    /// How to sign in, when there is no key.
    pub login_hint: String,
    /// What kind of problem `error` is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<Problem>,
}

impl From<CursorStatus> for ProviderStatus {
    fn from(s: CursorStatus) -> Self {
        Self {
            installed: s.bridge_installed,
            path: s.bridge_path,
            version: s.bridge_version,
            authenticated: s.authenticated,
            provider: "Cursor API".into(),
            login_method: if s.browser_login {
                "Cursor account".into()
            } else if s.api_key_name.is_empty() {
                String::new()
            } else {
                format!("API key {}", s.api_key_name)
            },
            email: s.email,
            account: s.account,
            model_count: s.model_count,
            error: s.error,
            login_hint: s.login_hint,
            problem: s.problem,
            ..Default::default()
        }
    }
}

pub(crate) const KEY_REJECTED: &str = "that API key was rejected by Cursor";

/// One throwaway bridge round trip.
#[derive(Debug, Clone, Default)]
pub(crate) struct Probe {
    pub bridge_version: String,
    pub account: String,
    pub api_key_name: String,
    pub email: String,
    pub name: String,
    pub model_count: i64,
    pub models: Vec<Model>,
}

/// The pin, and whether the `install_dir` bridge is behind it. Bridges
/// outside the install dir never offer an update.
pub(crate) fn apply_cursor_pin(out: &mut CursorStatus, install_dir: &Path, bin: &Path) {
    out.pinned_version = PINNED_SDK_VERSION.to_owned();
    if owned_bridge_root(install_dir, bin).is_none() {
        out.update_available = false;
        return;
    }
    out.update_available =
        !out.bridge_version.is_empty() && out.bridge_version != out.pinned_version;
}

pub(crate) fn apply_cursor_probe(out: &mut CursorStatus, p: &Probe) {
    out.bridge_version = p.bridge_version.clone();
    out.authenticated = true;
    out.account = p.account.clone();
    out.api_key_name = p.api_key_name.clone();
    out.email = p.email.clone();
    out.name = p.name.clone();
    out.model_count = p.model_count;
}

/// Starts a temporary bridge (no log dir, so it never reaps the pooled
/// ones) and exercises the credentialed path.
pub(crate) async fn probe_cursor(cfg: BridgeConfig) -> Result<Probe, String> {
    let cancel = CancellationToken::new();
    match tokio::time::timeout(CURSOR_PROBE_TIMEOUT, probe_inner(cfg, &cancel)).await {
        Ok(r) => r,
        Err(_) => {
            cancel.cancel();
            Err("context deadline exceeded".into())
        }
    }
}

async fn probe_inner(cfg: BridgeConfig, cancel: &CancellationToken) -> Result<Probe, String> {
    let (bin, api_key) = (cfg.bin.clone(), cfg.api_key.clone());
    let b = Bridge::start(cfg, cancel)
        .await
        .map_err(|e| format!("could not start the Cursor bridge: {e}"))?;
    let res = probe_bridge(&b, &bin, &api_key, cancel).await;
    b.close().await;
    res
}

async fn probe_bridge(
    b: &Bridge,
    bin: &Path,
    api_key: &str,
    cancel: &CancellationToken,
) -> Result<Probe, String> {
    let Some(cl) = b.connect_client() else {
        return Err("bridge handshake failed: bridge not started".into());
    };
    cl.get_version(cancel)
        .await
        .map_err(|e| format!("bridge handshake failed: {e}"))?;
    // ListModels is the cheapest credentialed call: the key check.
    let models = cl.list_models(cancel, api_key).await.map_err(|e| {
        if e.connect().is_some_and(|c| c.unauthenticated()) {
            KEY_REJECTED.to_owned()
        } else {
            e.to_string()
        }
    })?;
    // The manifest pin, not GetVersion's shell version.
    let mut out = Probe {
        bridge_version: sdk_version(bin),
        model_count: models.len() as i64,
        models,
        ..Default::default()
    };
    // Identity is a nice-to-have: a key that lists models is valid.
    if let Ok(me) = cl.me(cancel, api_key).await {
        out.api_key_name = me.api_key_name.clone();
        out.email = me.user_email.clone();
        out.name = me.display_name();
        out.account = me.summary();
    }
    Ok(out)
}

/// The models a key may use through a throwaway bridge.
pub(crate) async fn list_models(cfg: BridgeConfig) -> Result<Vec<Model>, String> {
    let cancel = CancellationToken::new();
    let api_key = cfg.api_key.clone();
    let run = async {
        let b = Bridge::start(cfg, &cancel)
            .await
            .map_err(|e| e.to_string())?;
        let res = match b.connect_client() {
            Some(cl) => cl
                .list_models(&cancel, &api_key)
                .await
                .map_err(|e| e.to_string()),
            None => Err("bridge not started".into()),
        };
        b.close().await;
        res
    };
    match tokio::time::timeout(CURSOR_PROBE_TIMEOUT, run).await {
        Ok(r) => r,
        Err(_) => {
            cancel.cancel();
            Err("context deadline exceeded".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_exec(p: &Path) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        crate::cursor::testserver::write_executable(p, "#!/bin/sh\n");
    }

    #[test]
    fn apply_pin() {
        let data = tempfile::tempdir().unwrap();
        let owned = data.path().join("cursor-bridge/bin/cursor-sdk-bridge");
        write_exec(&owned);

        let mut out = CursorStatus {
            bridge_version: "1.0.27".into(),
            ..Default::default()
        };
        apply_cursor_pin(&mut out, data.path(), &owned);
        assert_eq!(out.pinned_version, PINNED_SDK_VERSION);
        assert!(out.update_available);

        let mut out = CursorStatus {
            bridge_version: PINNED_SDK_VERSION.into(),
            ..Default::default()
        };
        apply_cursor_pin(&mut out, data.path(), &owned);
        assert!(!out.update_available);

        let mut out = CursorStatus::default();
        apply_cursor_pin(&mut out, data.path(), &owned);
        assert!(!out.update_available);

        let other = tempfile::tempdir().unwrap();
        let external = other.path().join("cursor-bridge/bin/cursor-sdk-bridge");
        write_exec(&external);
        let mut out = CursorStatus {
            bridge_version: "1.0.27".into(),
            ..Default::default()
        };
        apply_cursor_pin(&mut out, data.path(), &external);
        assert!(!out.update_available);
        assert_eq!(out.pinned_version, PINNED_SDK_VERSION);
    }

    #[test]
    fn status_json_matches_go_tags() {
        let s = CursorStatus {
            bridge_installed: true,
            api_key_name: "k".into(),
            model_count: 3,
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_string(&s).unwrap(),
            r#"{"bridgeInstalled":true,"bridgePath":"","bridgeVersion":"","pinnedVersion":"","updateAvailable":false,"authenticated":false,"account":"","apiKeyName":"k","email":"","name":"","modelCount":3,"error":"","browserLogin":false,"loginHint":""}"#
        );
        let p = ProviderStatus::from(s);
        assert!(p.installed && p.model_count == 3);
        assert_eq!(p.login_method, "API key k");
    }
}
