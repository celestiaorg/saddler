//! Read, Edit and Write, and the paths they may touch.

use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use base64::Engine as _;
use memchr::memmem;
use saddler_core::{ToolImage, ToolOutcome};
use serde::Deserialize;

use crate::{CodingTools, MAX_TEXT_BYTES, clip_line};

const MAX_READ_LINES: usize = 2000;
const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
/// Model APIs take images up to 5 MB once base64-encoded.
pub(crate) const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024 / 4 * 3;
const OUTSIDE: &str = "path is outside the project";

#[derive(Deserialize)]
pub(crate) struct ReadArgs {
    file_path: String,
    // Models send whole numbers as floats.
    offset: Option<f64>,
    limit: Option<f64>,
    #[cfg(feature = "pdf")]
    pages: Option<String>,
}

// A misspelled argument must not wipe a file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EditArgs {
    file_path: String,
    old_string: String,
    new_string: String,
    replace_all: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WriteArgs {
    file_path: String,
    content: String,
}

impl ReadArgs {
    #[cfg(feature = "pdf")]
    fn pdf(&self, data: Vec<u8>) -> Result<ToolOutcome, String> {
        crate::pdf::pages(data, self.pages.as_deref().unwrap_or_default())
    }

    #[cfg(not(feature = "pdf"))]
    fn pdf(&self, _: Vec<u8>) -> Result<ToolOutcome, String> {
        Err(format!(
            "{} is a PDF, which Read cannot show here",
            self.file_path
        ))
    }
}

/// The files the session has read or written, as it last saw them. Its lock
/// is held across a whole change, so parallel edits of a file all land.
#[derive(Default)]
pub(crate) struct Seen(HashMap<PathBuf, Stamp>);

type Stamp = (Option<SystemTime>, u64);

fn stamp(path: &Path) -> Option<Stamp> {
    let m = fs::metadata(path).ok()?;
    Some((m.modified().ok(), m.len()))
}

impl Seen {
    fn note(&mut self, path: &Path, as_of: Option<Stamp>) {
        if let Some(s) = as_of {
            self.0.insert(path.to_owned(), s);
        }
    }

    /// Whether the session may change `path`: it is new, or as last seen.
    fn check(&self, path: &Path) -> Result<(), String> {
        let Some(now) = stamp(path) else {
            return Ok(());
        };
        match self.0.get(path) {
            None => Err("the file has not been read yet: Read it before changing it".into()),
            Some(seen) if *seen != now => {
                Err("the file changed since it was read: Read it again before changing it".into())
            }
            Some(_) => Ok(()),
        }
    }
}

impl CodingTools {
    pub(crate) fn root(&self) -> Result<PathBuf, String> {
        self.root
            .canonicalize()
            .map_err(|e| format!("{}: {e}", self.root.display()))
    }

    /// The real path of `path` (relative to the root, or absolute), which must
    /// be inside the root. What is missing resolves through its nearest
    /// existing parent, so a symlink cannot lead a new file outside.
    pub(crate) fn resolve(&self, path: &str) -> Result<PathBuf, String> {
        let path = path.trim();
        if path.is_empty() {
            return Err("the path is empty".into());
        }
        let root = self.root()?;
        let mut there = root.join(path);
        let mut missing = Vec::new();
        let real = loop {
            match there.canonicalize() {
                Ok(real) => break real,
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(format!("{path}: {e}")),
                // A dangling link: writing to it would create its target.
                Err(_) if there.is_symlink() => return Err(OUTSIDE.into()),
                Err(_) => {}
            }
            // `None` for a `..` below something missing.
            let name = there.file_name().ok_or(OUTSIDE)?.to_owned();
            missing.push(name);
            there.pop();
        };
        let real = missing.iter().rev().fold(real, |p, name| p.join(name));
        if real.starts_with(&root) {
            Ok(real)
        } else {
            Err(OUTSIDE.into())
        }
    }

    pub(crate) fn read(&self, a: &ReadArgs) -> Result<ToolOutcome, String> {
        let path = self.resolve(&a.file_path)?;
        let as_of = stamp(&path);
        let data = read_file(&path, &a.file_path)?;
        let out = if let Some(mime) = image_mime(&data) {
            if data.len() > MAX_IMAGE_BYTES {
                return Err(format!(
                    "the image is {} bytes; Read shows images up to {MAX_IMAGE_BYTES}",
                    data.len()
                ));
            }
            ToolOutcome {
                text: format!("{} ({mime})", a.file_path),
                images: vec![image(mime, &data)],
                ..Default::default()
            }
        } else if data.starts_with(b"%PDF-") {
            a.pdf(data)?
        } else {
            ToolOutcome {
                text: numbered(a, &data)?,
                ..Default::default()
            }
        };
        self.seen.lock().note(&path, as_of);
        Ok(out)
    }

    /// Without `apply`, only checks that the edit can be made.
    pub(crate) fn edit(&self, a: &EditArgs, apply: bool) -> Result<String, String> {
        if a.old_string.is_empty() {
            return Err("old_string is empty: use Write to create a file".into());
        }
        if a.old_string == a.new_string {
            return Err("old_string and new_string are the same".into());
        }
        let path = self.resolve(&a.file_path)?;
        let mut seen = self.seen.lock();
        seen.check(&path)?;
        // Bytes, so a file that is not UTF-8 keeps the rest of its own.
        let old = read_file(&path, &a.file_path)?;
        let needle = a.old_string.as_bytes();
        let mut hits: Vec<usize> = memmem::find_iter(&old, needle).collect();
        match hits.len() {
            0 => return Err(format!("old_string was not found in {}", a.file_path)),
            1 => {}
            _ if a.replace_all == Some(true) => {}
            n => {
                return Err(format!(
                    "old_string matches {n} times: add context to it or set replace_all"
                ));
            }
        }
        if apply {
            let mut new = Vec::with_capacity(old.len());
            let mut at = 0;
            for hit in hits.drain(..) {
                new.extend_from_slice(&old[at..hit]);
                new.extend_from_slice(a.new_string.as_bytes());
                at = hit + needle.len();
            }
            new.extend_from_slice(&old[at..]);
            save(&path, &a.file_path, &new)?;
            seen.note(&path, stamp(&path));
        }
        Ok(format!("edited {}", a.file_path))
    }

    /// Without `apply`, only checks that the file may be written.
    pub(crate) fn write(&self, a: &WriteArgs, apply: bool) -> Result<String, String> {
        let path = self.resolve(&a.file_path)?;
        if path.is_dir() {
            return Err(format!("{} is a directory", a.file_path));
        }
        let mut seen = self.seen.lock();
        seen.check(&path)?;
        if apply {
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", a.file_path))?;
            }
            save(&path, &a.file_path, a.content.as_bytes())?;
            seen.note(&path, stamp(&path));
        }
        Ok(format!("wrote {}", a.file_path))
    }
}

fn save(path: &Path, shown: &str, data: &[u8]) -> Result<(), String> {
    fs::write(path, data).map_err(|e| format!("{shown}: {e}"))
}

fn read_file(path: &Path, shown: &str) -> Result<Vec<u8>, String> {
    let meta = fs::metadata(path).map_err(|e| format!("{shown}: {e}"))?;
    if meta.is_dir() {
        return Err(format!("{shown} is a directory: list it with Glob"));
    }
    // Reading a pipe or a device may never end.
    if !meta.is_file() {
        return Err(format!("{shown} is not a regular file"));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!(
            "{shown} is {} bytes, too large to read whole: search it with Grep",
            meta.len()
        ));
    }
    fs::read(path).map_err(|e| format!("{shown}: {e}"))
}

/// The lines the arguments ask for, numbered as `cat -n` does.
fn numbered(a: &ReadArgs, data: &[u8]) -> Result<String, String> {
    if data[..data.len().min(8192)].contains(&0) {
        return Err(format!("{} is a binary file", a.file_path));
    }
    if data.is_empty() {
        return Ok("<empty file>".into());
    }
    let body = data.strip_suffix(b"\n").unwrap_or(data);
    let total = body.iter().filter(|b| **b == b'\n').count() + 1;
    let first = a.offset.map_or(1, |n| (n as usize).max(1));
    let limit = a
        .limit
        .map(|n| n as usize)
        .filter(|n| *n > 0)
        .unwrap_or(MAX_READ_LINES);
    if first > total {
        return Err(format!(
            "offset {first} is past the end: {} has {total} lines",
            a.file_path
        ));
    }
    let mut out = String::new();
    let mut last = first - 1;
    let lines = body.split(|b| *b == b'\n').skip(first - 1).take(limit);
    for line in lines {
        if out.len() >= MAX_TEXT_BYTES {
            break;
        }
        last += 1;
        let line = clip_line(&String::from_utf8_lossy(line));
        out.push_str(&format!("{last}\t{line}\n"));
    }
    if last < total {
        out.push_str(&format!(
            "\n<lines {first}-{last} of {total}: pass offset {} to read on>\n",
            last + 1
        ));
    }
    Ok(out)
}

pub(crate) fn image(mime: &str, data: &[u8]) -> ToolImage {
    ToolImage {
        mime: mime.into(),
        data: base64::engine::general_purpose::STANDARD.encode(data),
    }
}

/// The type of an image model APIs take, by its first bytes: they refuse one
/// whose name says something else.
fn image_mime(data: &[u8]) -> Option<&'static str> {
    match data {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xff, 0xd8, 0xff, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Some("image/webp"),
        _ => None,
    }
}
