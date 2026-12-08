//! Extra MCP servers an app lets its users configure.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub const MCP_TRANSPORT_HTTP: &str = "http";
pub const MCP_TRANSPORT_STDIO: &str = "stdio";

/// One extra MCP server the user added.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServer {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    /// http | stdio.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub transport: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub url: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub command: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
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
