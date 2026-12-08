//! Finding harness CLIs. GUI apps on macOS start with a minimal `PATH`, so
//! the usual per-user install dirs are checked after it.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Per-user install dirs under `$HOME`, checked after `PATH`.
const HOME_BIN_DIRS: &[&str] = &[
    ".local/bin",
    ".opencode/bin",
    ".grok/bin",
    ".claude/local",
    ".bun/bin",
    ".npm-global/bin",
    ".volta/bin",
    "bin",
];

/// System dirs checked last.
const SYSTEM_BIN_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin"];

/// The first executable regular file named `bin` on `PATH`, then in the usual
/// install dirs. A `bin` containing `/` is checked as is.
pub fn find_binary(bin: &str) -> Option<PathBuf> {
    if bin.contains('/') {
        return executable(Path::new(bin)).then(|| bin.into());
    }
    let home = std::env::home_dir().unwrap_or_default();
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|d| {
            if d.as_os_str().is_empty() {
                ".".into()
            } else {
                d
            }
        })
        .chain(HOME_BIN_DIRS.iter().map(|d| home.join(d)))
        .chain(SYSTEM_BIN_DIRS.iter().map(PathBuf::from))
        .map(|d| d.join(bin))
        .find(|p| executable(p))
}

pub(crate) fn executable(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_on_path_and_by_slash() {
        let sh = find_binary("sh").expect("sh on PATH");
        assert!(sh.ends_with("sh"));
        assert_eq!(find_binary(&sh.to_string_lossy()), Some(sh));
        assert_eq!(find_binary("saddler-no-such-binary-xyz"), None);
        assert_eq!(find_binary("/no/such/bin"), None);
    }
}
