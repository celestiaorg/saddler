//! Finding the native `codex` CLI.
//!
//! Codex is driven over `codex app-server` JSON-RPC rather than `codex exec`
//! or an SDK: mid-turn `turn/steer`, server→client approvals and thread
//! resume map onto the provider contract. Isolation rules: one
//! provider-owned `CODEX_HOME` (never `~/.codex` for writes, never `.codex/`
//! in the cwd), and the per-turn MCP servers go in as `-c` overrides on argv
//! so nothing is written into the cwd.

use std::path::{Path, PathBuf};

use crate::codex::proc::abs;
use crate::discover::find_binary;

/// Resolves the native `codex` binary, in order: the configured path, `codex`
/// from [`find_binary`] (an npm install's JS shim resolves to the native
/// binary it ships), then common Homebrew cask locations on macOS.
pub fn locate(configured: &str) -> Result<String, String> {
    locate_with(configured, find_binary("codex"), &common_bin_candidates())
}

fn locate_with(
    configured: &str,
    on_path: Option<PathBuf>,
    common: &[PathBuf],
) -> Result<String, String> {
    let mut tried: Vec<String> = Vec::new();
    let add = |tried: &mut Vec<String>, p: &str| -> Option<String> {
        let p = p.trim();
        if p.is_empty() {
            return None;
        }
        if let Some(resolved) = resolve_candidate(Path::new(p)) {
            return Some(resolved);
        }
        tried.push(p.to_owned());
        None
    };
    if let Some(p) = add(&mut tried, configured) {
        return Ok(p);
    }
    if let Some(p) = on_path {
        if let Some(resolved) = resolve_candidate(&p).or_else(|| npm_native(&p)) {
            return Ok(resolved);
        }
        tried.push(format!("{} (unusable)", p.display()));
    }
    for cand in common {
        if let Some(p) = add(&mut tried, &cand.to_string_lossy()) {
            return Ok(p);
        }
    }
    let hint = if cfg!(target_os = "macos") {
        "install the Codex cask (`brew install --cask codex`)"
    } else {
        "install a native codex binary from https://github.com/openai/codex/releases"
    };
    Err(format!(
        "codex binary not found (looked in: {}): {hint}, then run `codex login`",
        tried.join(", ")
    ))
}

/// The absolute path when `p` is a native binary; `None` otherwise.
pub fn resolve_candidate(p: &Path) -> Option<String> {
    let abs = abs(p).ok()?;
    let meta = std::fs::metadata(&abs).ok()?;
    if meta.is_dir() || !looks_like_native_codex(&abs) {
        return None;
    }
    Some(abs.to_string_lossy().into_owned())
}

/// The native binary that an npm install's Node wrapper
/// (`@openai/codex/bin/codex.js`) runs, in its full package layout:
/// `node_modules/@openai/codex-<platform>/vendor/<target>/bin/codex`.
fn npm_native(shim: &Path) -> Option<String> {
    let package = std::fs::canonicalize(shim).ok()?;
    let platforms = package.parent()?.parent()?.join("node_modules/@openai");
    let vendors = std::fs::read_dir(platforms).ok()?.flatten();
    let targets = vendors.flat_map(|p| {
        std::fs::read_dir(p.path().join("vendor"))
            .into_iter()
            .flatten()
    });
    targets
        .flatten()
        .find_map(|t| resolve_candidate(&t.path().join("bin/codex")))
}

/// Rejects the Node wrapper at `node_modules/@openai/codex/bin/codex.js` (and
/// its PATH symlink), whose vendor binary is often missing: a real CLI is
/// Mach-O (thin or fat) or ELF, not a script.
fn looks_like_native_codex(path: &Path) -> bool {
    use std::io::Read;
    let mut hdr = [0u8; 4];
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    if f.read_exact(&mut hdr).is_err() {
        return false;
    }
    matches!(
        hdr,
        [0xCF, 0xFA, 0xED, 0xFE]
            | [0xCE, 0xFA, 0xED, 0xFE]
            | [0xCA, 0xFE, 0xBA, 0xBE]
            | [0x7F, b'E', b'L', b'F']
    )
}

fn common_bin_candidates() -> Vec<PathBuf> {
    if !cfg!(target_os = "macos") {
        return Vec::new();
    }
    let mut out = Vec::new();
    for root in ["/opt/homebrew/Caskroom/codex", "/usr/local/Caskroom/codex"] {
        let root = Path::new(root);
        out.push(root.join("latest/bin/codex"));
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        let mut names: Vec<_> = entries
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()) && e.file_name() != "latest")
            .map(|e| e.file_name())
            .collect();
        // os.ReadDir returns entries sorted by name.
        names.sort();
        for name in names {
            out.push(root.join(&name).join("codex-package/bin/codex"));
            out.push(root.join(&name).join("bin/codex"));
        }
    }
    out.push("/Applications/Codex.app/Contents/Resources/bin/codex".into());
    out
}

#[cfg(test)]
mod tests {

    use super::*;

    fn write_exec(path: &Path, body: &[u8]) {
        crate::codex::proc::write_test_script(path, body);
    }

    #[test]
    fn configured_path() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("codex");
        // Minimal Mach-O thin 64-bit magic.
        write_exec(&bin, &[0xCF, 0xFA, 0xED, 0xFE, 0, 0, 0, 0]);
        let got = locate_with(&bin.to_string_lossy(), None, &[]).unwrap();
        assert_eq!(got, abs(&bin).unwrap().to_string_lossy());
        let got = locate_with("", Some(bin.clone()), &[]).unwrap();
        assert_eq!(Path::new(&got).file_name().unwrap(), "codex");
    }

    #[test]
    fn rejects_node_shim() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("codex");
        write_exec(&bin, b"#!/usr/bin/env node\nconsole.log('shim')\n");
        assert_eq!(resolve_candidate(&bin), None);
        assert_eq!(resolve_candidate(dir.path()), None);
    }

    #[test]
    fn an_npm_install_runs_its_native_binary() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("lib/node_modules/@openai/codex");
        let shim = pkg.join("bin/codex.js");
        std::fs::create_dir_all(shim.parent().unwrap()).unwrap();
        write_exec(&shim, b"#!/usr/bin/env node\n");
        let native = pkg.join(
            "node_modules/@openai/codex-linux-arm64/vendor/aarch64-unknown-linux-musl/bin/codex",
        );
        std::fs::create_dir_all(native.parent().unwrap()).unwrap();
        write_exec(&native, b"\x7fELF");
        let link = dir.path().join("codex");
        std::os::unix::fs::symlink(&shim, &link).unwrap();
        let got = locate_with("", Some(link), &[]).unwrap();
        assert_eq!(
            Path::new(&got).canonicalize().unwrap(),
            native.canonicalize().unwrap()
        );
    }

    #[test]
    fn not_found_lists_what_was_tried() {
        let shim = tempfile::tempdir().unwrap();
        let on_path = shim.path().join("codex");
        write_exec(&on_path, b"#!/bin/sh\n");
        let err = locate_with(
            "/no/such/codex",
            Some(on_path.clone()),
            &[PathBuf::from("/nope/codex")],
        )
        .unwrap_err();
        assert!(
            err.contains(&format!("{} (unusable)", on_path.display())),
            "{err}"
        );
        assert!(
            err.starts_with("codex binary not found (looked in: /no/such/codex, "),
            "{err}"
        );
        assert!(err.contains("/nope/codex"), "{err}");
        assert!(err.ends_with(", then run `codex login`"), "{err}");
    }
}
