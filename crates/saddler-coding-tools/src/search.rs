//! Glob and Grep, on ripgrep's own libraries.

use std::path::{Path, PathBuf};

use grep_printer::{StandardBuilder, SummaryBuilder, SummaryKind};
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{BinaryDetection, SearcherBuilder};
use ignore::WalkBuilder;
use ignore::overrides::OverrideBuilder;
use ignore::types::TypesBuilder;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::{CANCELED, CodingTools, MAX_LINE_CHARS, MAX_TEXT_BYTES};

const MAX_GLOB_FILES: usize = 1000;
const MAX_GREP_LINES: usize = 200;

#[derive(Deserialize)]
pub(crate) struct GlobArgs {
    pattern: String,
    path: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct GrepArgs {
    pattern: String,
    path: Option<String>,
    glob: Option<String>,
    r#type: Option<String>,
    output_mode: Option<String>,
    #[serde(rename = "-i")]
    ignore_case: Option<bool>,
    #[serde(rename = "-A")]
    after: Option<f64>,
    #[serde(rename = "-B")]
    before: Option<f64>,
    #[serde(rename = "-C")]
    around: Option<f64>,
    multiline: Option<bool>,
}

/// What a walk covers.
struct Scope {
    root: PathBuf,
    start: PathBuf,
    glob: String,
    r#type: String,
}

impl Scope {
    fn new(tools: &CodingTools, path: Option<&str>, glob: &str) -> Result<Self, String> {
        let root = tools.root()?;
        let start = match path.unwrap_or_default().trim() {
            "" => root.clone(),
            path => {
                let start = tools.resolve(path)?;
                if !start.exists() {
                    return Err(format!("{path} does not exist"));
                }
                start
            }
        };
        Ok(Self {
            root,
            start,
            glob: glob.trim().into(),
            r#type: String::new(),
        })
    }

    /// Gives `each` every file, with its path from the root, in name order
    /// until it returns false.
    // simplify: one thread. Walk in parallel and sort the results if searches
    // of very large trees turn out slow.
    fn walk(
        &self,
        cancel: &CancellationToken,
        mut each: impl FnMut(&Path, &Path) -> Result<bool, String>,
    ) -> Result<(), String> {
        let dir = match self.start.parent() {
            Some(parent) if self.start.is_file() => parent,
            _ => &self.start,
        };
        let mut globs = OverrideBuilder::new(dir);
        if !self.glob.is_empty() {
            globs.add(&self.glob).map_err(|e| e.to_string())?;
        }
        let globs = globs.build().map_err(|e| e.to_string())?;
        let mut walk = WalkBuilder::new(&self.start);
        if !self.r#type.is_empty() {
            let mut types = TypesBuilder::new();
            types.add_defaults().select(&self.r#type);
            walk.types(types.build().map_err(|e| e.to_string())?);
        }
        // Filters here rather than as the walk's overrides, which would bring
        // ignored files back.
        walk.hidden(false)
            .sort_by_file_name(Ord::cmp)
            .filter_entry(move |e| {
                let is_dir = e.file_type().is_some_and(|t| t.is_dir());
                e.file_name() != ".git" && !globs.matched(e.path(), is_dir).is_ignore()
            });
        for entry in walk.build().flatten() {
            if cancel.is_cancelled() {
                return Err(CANCELED.into());
            }
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let path = entry.path();
            if !each(path, path.strip_prefix(&self.root).unwrap_or(path))? {
                break;
            }
        }
        Ok(())
    }
}

impl CodingTools {
    pub(crate) fn glob(&self, a: &GlobArgs, cancel: &CancellationToken) -> Result<String, String> {
        if a.pattern.trim().is_empty() {
            return Err("pattern is empty".into());
        }
        let mut found = Vec::new();
        Scope::new(self, a.path.as_deref(), &a.pattern)?.walk(cancel, |_, shown| {
            found.push(shown.display().to_string());
            Ok(found.len() <= MAX_GLOB_FILES)
        })?;
        Ok(listing(found, MAX_GLOB_FILES, "No files matched."))
    }

    pub(crate) fn grep(&self, a: &GrepArgs, cancel: &CancellationToken) -> Result<String, String> {
        if a.pattern.is_empty() {
            return Err("pattern is empty".into());
        }
        let mut scope = Scope::new(
            self,
            a.path.as_deref(),
            a.glob.as_deref().unwrap_or_default(),
        )?;
        scope.r#type = a.r#type.as_deref().unwrap_or_default().trim().into();
        let multiline = a.multiline == Some(true);
        let matcher = RegexMatcherBuilder::new()
            .multi_line(true)
            .dot_matches_new_line(multiline)
            .line_terminator((!multiline).then_some(b'\n'))
            .case_insensitive(a.ignore_case == Some(true))
            .build(&a.pattern)
            .map_err(|e| e.to_string())?;
        let mut searcher = SearcherBuilder::new();
        searcher
            .multi_line(multiline)
            .line_number(true)
            .binary_detection(BinaryDetection::quit(0));
        let kind = match a.output_mode.as_deref().unwrap_or_default() {
            "" | "content" => None,
            "files_with_matches" => Some(SummaryKind::PathWithMatch),
            "count" => Some(SummaryKind::Count),
            _ => return Err("output_mode must be content, files_with_matches or count".into()),
        };
        let lines = |n: Option<f64>| n.or(a.around).unwrap_or_default() as usize;
        let (before, after) = (lines(a.before), lines(a.after));
        if kind.is_none() {
            searcher
                .before_context(before)
                .after_context(after)
                .max_matches(Some(MAX_GREP_LINES as u64 + 1));
        }
        let mut searcher = searcher.build();
        let mut out = Vec::new();
        scope.walk(cancel, |path, shown| {
            // A file that cannot be read has no matches.
            let mut found = Vec::new();
            let _ = match kind {
                Some(kind) => {
                    let mut p = SummaryBuilder::new().kind(kind).build_no_color(&mut found);
                    searcher.search_path(&matcher, path, p.sink_with_path(&matcher, shown))
                }
                None => {
                    let mut p = StandardBuilder::new()
                        .heading(false)
                        .max_columns(Some(MAX_LINE_CHARS as u64))
                        .max_columns_preview(true)
                        .build_no_color(&mut found);
                    searcher.search_path(&matcher, path, p.sink_with_path(&matcher, shown))
                }
            };
            if !found.is_empty() && !out.is_empty() && kind.is_none() && before + after > 0 {
                out.push("--".into());
            }
            out.extend(String::from_utf8_lossy(&found).lines().map(str::to_owned));
            Ok(out.len() <= MAX_GREP_LINES)
        })?;
        Ok(listing(out, MAX_GREP_LINES, "No matches."))
    }
}

/// At most `max` lines and [`MAX_TEXT_BYTES`], and a note when that cut some.
fn listing(mut lines: Vec<String>, max: usize, none: &str) -> String {
    if lines.is_empty() {
        return none.into();
    }
    let all = lines.len();
    let mut bytes = 0;
    let fit = lines
        .iter()
        .take(max)
        .take_while(|l| {
            bytes += l.len() + 1;
            bytes <= MAX_TEXT_BYTES
        })
        .count();
    lines.truncate(fit);
    if fit < all {
        lines.push(format!(
            "\n<only the first {fit} lines: narrow the search for the rest>"
        ));
    }
    lines.join("\n")
}
