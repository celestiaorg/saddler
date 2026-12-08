//! Helpers shared by the integration suites.

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

/// Writes an executable script through a short-lived `/bin/sh`, so no thread
/// of the test process holds it open for writing when another thread spawns
/// it (`ETXTBSY`).
pub fn write_executable(path: &Path, contents: impl AsRef<[u8]>) {
    let mut child = Command::new("/bin/sh")
        .args(["-c", r#"cat > "$1" && chmod 755 "$1""#, "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(contents.as_ref())
        .unwrap();
    assert!(child.wait().unwrap().success(), "write {}", path.display());
}

/// Live smoke tests run only with `SADDLER_LIVE=1` and the binary installed.
pub fn live(bin: &str) -> bool {
    std::env::var("SADDLER_LIVE").is_ok_and(|v| v == "1")
        && saddler_providers::discover::find_binary(bin).is_some()
}

/// A strict schema both Claude and OpenAI accept, answered `{"answer":5}`
/// for "2+3".
pub fn sum_schema() -> saddler_core::OutputSchema {
    saddler_core::OutputSchema {
        name: "sum".into(),
        schema: serde_json::json!({
            "type": "object",
            "properties": {"answer": {"type": "integer"}},
            "required": ["answer"],
            "additionalProperties": false,
        }),
    }
}
