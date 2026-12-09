//! Extra MCP servers an app lets its users configure. Saddler only stores
//! and validates them; map the enabled ones onto
//! [`saddler_core::McpAttach`] for [`saddler_core::TurnRequest::mcp_servers`].

use std::collections::BTreeMap;

use saddler_core::McpAttach;
use serde::{Deserialize, Serialize};

/// [`McpServer::transport`] for a streamable-HTTP server.
pub const MCP_TRANSPORT_HTTP: &str = "http";
/// [`McpServer::transport`] for a stdio server.
pub const MCP_TRANSPORT_STDIO: &str = "stdio";

/// One extra MCP server the user added.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServer {
    /// The MCP config key ([`valid_mcp_id`]); tools reach the model as
    /// `mcp__<id>__<tool>`.
    pub id: String,
    /// The display name.
    pub name: String,
    /// Attach it to turns.
    pub enabled: bool,
    /// [`MCP_TRANSPORT_HTTP`] | [`MCP_TRANSPORT_STDIO`].
    #[serde(skip_serializing_if = "String::is_empty")]
    pub transport: String,
    /// The HTTP endpoint (http transport).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub url: String,
    /// Headers sent with every HTTP request (auth tokens; never log them).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// The executable (stdio transport).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub command: String,
    /// Arguments for `command`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Environment for `command` (never log it).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

impl McpServer {
    /// The turn attachment for this server (`TurnRequest.mcp_servers`);
    /// `None` when it is disabled or has neither a URL nor a command.
    pub fn attach(&self) -> Option<McpAttach> {
        let (url, command) = (self.url.trim(), self.command.trim());
        if !self.enabled || (url.is_empty() && command.is_empty()) {
            return None;
        }
        Some(McpAttach {
            name: self.id.trim().to_owned(),
            url: url.to_owned(),
            headers: self.headers.clone(),
            command: command.to_owned(),
            args: self.args.clone(),
            env: self.env.clone(),
        })
    }
}

/// Reports whether `id` can be an MCP config key (`mcp__<id>__*`): lowercase
/// kebab `^[a-z][a-z0-9-]{0,40}$`, and not `host_name`, the app's own host
/// server.
pub fn valid_mcp_id(id: &str, host_name: &str) -> bool {
    let id = id.trim();
    let b = id.as_bytes();
    id != host_name.trim()
        && !b.is_empty()
        && b.len() <= 41
        && b[0].is_ascii_lowercase()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_ids() {
        for bad in ["app", " app ", "", "Linear", "1abc", "a_b", &"a".repeat(42)] {
            assert!(!valid_mcp_id(bad, "app"), "{bad:?}");
        }
        for good in ["linear", "acme-jira", " acme ", &"a".repeat(41)] {
            assert!(valid_mcp_id(good, "app"), "{good:?}");
        }
    }

    #[test]
    fn attach_maps_enabled_servers() {
        let http = McpServer {
            id: " acme ".into(),
            enabled: true,
            url: "https://x/mcp".into(),
            ..Default::default()
        };
        let a = http.attach().unwrap();
        assert_eq!((a.name.as_str(), a.url.as_str()), ("acme", "https://x/mcp"));
        assert!(
            McpServer {
                enabled: false,
                ..http.clone()
            }
            .attach()
            .is_none()
        );
        assert!(
            McpServer {
                id: "empty".into(),
                enabled: true,
                ..Default::default()
            }
            .attach()
            .is_none()
        );
    }

    #[test]
    fn round_trips_without_empty_fields() {
        let s = McpServer {
            id: "acme".into(),
            name: "Acme".into(),
            enabled: true,
            transport: MCP_TRANSPORT_HTTP.into(),
            url: "https://x/mcp".into(),
            ..Default::default()
        };
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(
            json,
            r#"{"id":"acme","name":"Acme","enabled":true,"transport":"http","url":"https://x/mcp"}"#
        );
        assert_eq!(serde_json::from_str::<McpServer>(&json).unwrap(), s);
    }
}
