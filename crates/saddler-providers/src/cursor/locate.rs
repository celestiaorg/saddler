//! Where the bridge lives, its manifest, and the attribution patch roots.

use std::path::{Component, Path, PathBuf};

/// The bridge directory under [`crate::cursor::CursorConfig::install_dir`],
/// laid out like the vendored copy in Cursor's Python wheel so the same
/// launcher works:
///
/// ```text
/// <install_dir>/cursor-bridge/
///   bin/cursor-sdk-bridge   (sh launcher)
///   bin/node                (bundled runtime)
///   dist/…                  (the SDK JS)
///   manifest.json
/// ```
pub const BRIDGE_DIR_NAME: &str = "cursor-bridge";

/// The launcher inside a bridge install.
pub fn launcher_rel_path() -> PathBuf {
    Path::new("bin").join("cursor-sdk-bridge")
}

/// Cursor's documented override for the bridge binary (a launcher or a
/// standalone `cursor/sdk-bridge` release binary). Used as is, never patched.
pub const ENV_BRIDGE_BIN: &str = "CURSOR_SDK_BRIDGE_BIN";

/// The launcher: `bridge_path` (a launcher or bridge root) when set, then
/// `$CURSOR_SDK_BRIDGE_BIN`, else `<install_dir>/cursor-bridge`.
pub fn locate(install_dir: &Path, bridge_path: &Path) -> Result<PathBuf, String> {
    locate_with(
        install_dir,
        bridge_path,
        std::env::var_os(ENV_BRIDGE_BIN).map(PathBuf::from),
    )
}

fn locate_with(
    install_dir: &Path,
    bridge_path: &Path,
    env_bin: Option<PathBuf>,
) -> Result<PathBuf, String> {
    let env_bin = env_bin.filter(|p| !p.as_os_str().is_empty());
    let p = if !bridge_path.as_os_str().is_empty() {
        bridge_path.to_path_buf()
    } else if let Some(p) = env_bin {
        p
    } else {
        if install_dir.as_os_str().is_empty() {
            return Err(
                "cursor bridge not found: set CursorConfig::install_dir and install it".into(),
            );
        }
        install_dir.join(BRIDGE_DIR_NAME)
    };
    resolve_launcher(&p).ok_or_else(|| {
        format!(
            "cursor bridge not found at {}: install it with CursorProvider::install",
            p.display()
        )
    })
}

/// A launcher path or bridge root to its launcher.
pub fn resolve_launcher(p: &Path) -> Option<PathBuf> {
    if p.as_os_str().is_empty() {
        return None;
    }
    if is_executable_file(p) {
        return Some(p.to_path_buf());
    }
    let launcher = p.join(launcher_rel_path());
    is_executable_file(&launcher).then_some(launcher)
}

pub(crate) use crate::discover::executable as is_executable_file;

/// The install directory of a launcher or root, only when the launcher sits
/// at `<root>/bin/cursor-sdk-bridge` (the layout Install produces). A bare
/// test launcher outside `bin/` has no root.
pub fn bridge_root(bin_or_root: &Path) -> Option<PathBuf> {
    let resolved = resolve_launcher(bin_or_root)?;
    let dir = resolved.parent()?;
    if dir.file_name()? != "bin" {
        return None;
    }
    Some(clean(&dir.join("..")))
}

/// [`bridge_root`], only when that root is the `<install_dir>/cursor-bridge`
/// install.
pub fn owned_bridge_root(install_dir: &Path, bin_or_root: &Path) -> Option<PathBuf> {
    let root = bridge_root(bin_or_root)?;
    if install_dir.as_os_str().is_empty() {
        return None;
    }
    (root == clean(&install_dir.join(BRIDGE_DIR_NAME))).then_some(root)
}

/// The cursor-sdk version from an installed bridge's manifest.json. The
/// bridge's own GetVersion is the shell version (always "1.0.0"); the pin
/// users care about is sdkVersion.
pub fn sdk_version(bin_or_root: &Path) -> String {
    #[derive(serde::Deserialize, Default)]
    #[serde(default)]
    struct Manifest {
        #[serde(
            rename = "sdkVersion",
            deserialize_with = "crate::cursor::wire::null_default"
        )]
        sdk_version: String,
    }
    let Some(root) = bridge_root(bin_or_root) else {
        return String::new();
    };
    let Ok(data) = std::fs::read(root.join("manifest.json")) else {
        return String::new();
    };
    serde_json::from_slice::<Option<Manifest>>(&data)
        .ok()
        .flatten()
        .map(|m| m.sdk_version.trim().to_owned())
        .unwrap_or_default()
}

/// Lexical clean: `..` resolved against earlier elements, an
/// empty result is ".".
pub(crate) fn clean(p: &Path) -> PathBuf {
    let mut out: Vec<Component<'_>> = Vec::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match out.last() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir) => {}
                _ => out.push(c),
            },
            other => out.push(other),
        }
    }
    if out.is_empty() {
        return PathBuf::from(".");
    }
    out.iter().collect()
}

/// Joined to the working directory when relative, then cleaned.
pub(crate) fn abs(p: &Path) -> std::io::Result<PathBuf> {
    if p.is_absolute() {
        return Ok(clean(p));
    }
    Ok(clean(&std::env::current_dir()?.join(p)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_exec(p: &Path) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        crate::cursor::testserver::write_executable(p, "#!/bin/sh\n");
    }

    #[test]
    fn locate_install_or_override() {
        let data = tempfile::tempdir().unwrap();
        let ext_dir = tempfile::tempdir().unwrap();
        let external = ext_dir.path().join("cursor-sdk-bridge");
        write_exec(&external);
        let none = Path::new("");
        let locate = |d: &Path, b: &Path| locate_with(d, b, None);
        assert!(locate(data.path(), none).is_err());

        let owned = data
            .path()
            .join(BRIDGE_DIR_NAME)
            .join("bin")
            .join("cursor-sdk-bridge");
        write_exec(&owned);
        assert_eq!(locate(data.path(), none).unwrap(), owned);
        assert_eq!(locate(data.path(), &external).unwrap(), external);
        assert_eq!(locate(none, &external).unwrap(), external);
        assert_eq!(
            locate(none, &data.path().join(BRIDGE_DIR_NAME)).unwrap(),
            owned
        );
        assert!(locate(none, none).is_err());
        assert!(locate(data.path(), &ext_dir.path().join("missing")).is_err());

        let env = Some(external.clone());
        assert_eq!(
            locate_with(data.path(), none, env.clone()).unwrap(),
            external
        );
        assert_eq!(locate_with(data.path(), &owned, env).unwrap(), owned);
        assert_eq!(
            locate_with(data.path(), none, Some(PathBuf::new())).unwrap(),
            owned
        );
    }

    #[test]
    fn sdk_version_from_manifest() {
        let root = tempfile::tempdir().unwrap();
        let launcher = root.path().join("bin").join("cursor-sdk-bridge");
        write_exec(&launcher);
        std::fs::write(
            root.path().join("manifest.json"),
            "{\n\t\t\"bridgeVersion\": \"1.0.0\",\n\t\t\"sdkVersion\": \"1.0.27\"\n\t}",
        )
        .unwrap();
        assert_eq!(sdk_version(&launcher), "1.0.27");
        assert_eq!(sdk_version(root.path()), "1.0.27");
        assert_eq!(sdk_version(Path::new("")), "");
    }

    #[test]
    fn bridge_root_requires_bin_layout() {
        let dir = tempfile::tempdir().unwrap();
        let bare = dir.path().join("cursor-sdk-bridge");
        write_exec(&bare);
        assert_eq!(bridge_root(&bare), None);

        let root = dir.path().join("cursor-bridge");
        let launcher = root.join("bin").join("cursor-sdk-bridge");
        write_exec(&launcher);
        assert_eq!(bridge_root(&launcher), Some(root.clone()));
        assert_eq!(bridge_root(&root), Some(root));
    }

    #[test]
    fn owned_bridge_root_only_install_dir() {
        let data = tempfile::tempdir().unwrap();
        let owned = data.path().join(BRIDGE_DIR_NAME);
        let launcher = owned.join("bin").join("cursor-sdk-bridge");
        write_exec(&launcher);
        assert_eq!(owned_bridge_root(data.path(), &launcher), Some(owned));

        let other = tempfile::tempdir().unwrap();
        let ext = other
            .path()
            .join("cursor-bridge")
            .join("bin")
            .join("cursor-sdk-bridge");
        write_exec(&ext);
        assert_eq!(owned_bridge_root(data.path(), &ext), None);
    }

    #[test]
    fn clean_matches_go() {
        for (input, want) in [
            ("/a/b/../c", "/a/c"),
            ("/../x", "/x"),
            ("a/../../b", "../b"),
            ("", "."),
            ("./", "."),
            ("/a/./b/", "/a/b"),
        ] {
            assert_eq!(clean(Path::new(input)), PathBuf::from(want), "{input}");
        }
    }
}
