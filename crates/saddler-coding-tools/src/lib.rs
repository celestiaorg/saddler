//! Read, Edit, Write, Glob, Grep and Bash for a harness that has no tools of
//! its own (`compatible`), as a [`ToolHost`].
//!
//! The file tools stay inside one directory. Edit and Write refuse a file the
//! session has not read, or that changed since. Edit, Write and Bash run only
//! as the [`PermissionMode`] and the app's [`PermissionAsker`] allow; Bash is
//! not sandboxed, so what it may touch is the asker's to judge.
//!
//! Keep one [`CodingTools`] per session, and give each turn a clone with that
//! turn's permissions:
//!
//! ```
//! use std::sync::Arc;
//!
//! use saddler_coding_tools::CodingTools;
//! use saddler_core::{PermissionAsker, PermissionMode, TurnContext, TurnRequest};
//!
//! fn attach(
//!     session: &CodingTools,
//!     asker: Arc<dyn PermissionAsker>,
//!     req: &TurnRequest,
//!     cx: &mut TurnContext,
//! ) {
//!     let tools = session
//!         .clone()
//!         .with_permissions(req.permission_mode, Some(asker))
//!         .with_env_scrub(req.env_scrub.clone());
//!     cx.tools = Some(Arc::new(tools));
//! }
//!
//! let session = CodingTools::new("/path/to/project");
//! # let _ = (session, attach);
//! ```

mod bash;
mod files;
#[cfg(feature = "pdf")]
mod pdf;
mod search;

use std::path::PathBuf;
use std::sync::Arc;

use parking_lot::Mutex;
use saddler_core::permission::summary;
use saddler_core::{
    PermissionAsker, PermissionMode, PermissionRequest, ToolCallMeta, ToolHost, ToolOutcome,
    ToolSpec,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use files::Seen;

/// Shows a file: text with line numbers, images, and PDFs with the `pdf`
/// feature.
pub const READ: &str = "Read";
/// Replaces an exact string in a file.
pub const EDIT: &str = "Edit";
/// Creates or overwrites a file.
pub const WRITE: &str = "Write";
/// Finds files by name.
pub const GLOB: &str = "Glob";
/// Searches file contents.
pub const GREP: &str = "Grep";
/// Runs a shell command.
pub const BASH: &str = "Bash";

/// Every tool of [`CodingTools`].
pub const TOOLS: [&str; 6] = [READ, EDIT, WRITE, GLOB, GREP, BASH];
/// The tools that change nothing, for the allowlist of a read-only turn.
pub const READ_ONLY_TOOLS: [&str; 3] = [READ, GLOB, GREP];

/// Longer lines are cut.
const MAX_LINE_CHARS: usize = 2000;
/// One result holds about this much text.
const MAX_TEXT_BYTES: usize = 200_000;
const CANCELED: &str = "canceled";

/// The coding tools for one session, rooted in one directory. Clones share
/// what the session has read.
#[derive(Clone)]
pub struct CodingTools {
    root: PathBuf,
    mode: PermissionMode,
    asker: Option<Arc<dyn PermissionAsker>>,
    env_scrub: Vec<String>,
    seen: Arc<Mutex<Seen>>,
}

impl CodingTools {
    /// Tools for the directory `root`. Edit, Write and Bash are refused until
    /// [`CodingTools::with_permissions`] says otherwise.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            mode: PermissionMode::Deny,
            asker: None,
            env_scrub: Vec::new(),
            seen: Arc::default(),
        }
    }

    /// Who decides about Edit, Write and Bash: nobody (`Bypass`), `asker` for
    /// each call (`Ask`; without one they are refused), or a flat refusal
    /// (`Deny`). Read, Glob and Grep always run.
    ///
    /// [`PermissionDecision::remember`](saddler_core::PermissionDecision::remember)
    /// is ignored: an asker that allows a kind of call for good answers it
    /// without asking the human.
    #[must_use]
    pub fn with_permissions(
        mut self,
        mode: PermissionMode,
        asker: Option<Arc<dyn PermissionAsker>>,
    ) -> Self {
        self.mode = mode;
        self.asker = asker;
        self
    }

    /// Environment variables Bash commands must not inherit (secrets), like
    /// [`TurnRequest::env_scrub`](saddler_core::TurnRequest::env_scrub).
    #[must_use]
    pub fn with_env_scrub(mut self, vars: Vec<String>) -> Self {
        self.env_scrub = vars;
        self
    }

    async fn run(&self, name: &str, args: &str, meta: ToolCallMeta) -> Result<ToolOutcome, String> {
        // Stops a search whose caller went away without cancelling.
        let cancel = meta.cancel.child_token();
        let _stop = cancel.clone().drop_guard();
        let tools = self.clone();
        let text = match name {
            READ => {
                let a = parse(name, args)?;
                return blocking(move || tools.read(&a)).await;
            }
            GLOB => {
                let a = parse(name, args)?;
                blocking(move || tools.glob(&a, &cancel)).await?
            }
            GREP => {
                let a = parse(name, args)?;
                blocking(move || tools.grep(&a, &cancel)).await?
            }
            EDIT => {
                let a: Arc<files::EditArgs> = Arc::new(parse(name, args)?);
                let (t, b) = (self.clone(), Arc::clone(&a));
                blocking(move || t.edit(&b, false)).await?;
                self.permit(name, args, &meta).await?;
                blocking(move || tools.edit(&a, true)).await?
            }
            WRITE => {
                let a: Arc<files::WriteArgs> = Arc::new(parse(name, args)?);
                let (t, b) = (self.clone(), Arc::clone(&a));
                blocking(move || t.write(&b, false)).await?;
                self.permit(name, args, &meta).await?;
                blocking(move || tools.write(&a, true)).await?
            }
            BASH => {
                let a: bash::Args = parse(name, args)?;
                if a.command.trim().is_empty() {
                    return Err("command is required".into());
                }
                self.permit(name, args, &meta).await?;
                bash::run(&self.root, &self.env_scrub, &a, &cancel).await?
            }
            _ => return Err(format!("unknown tool: {name}")),
        };
        Ok(ToolOutcome {
            text,
            ..Default::default()
        })
    }

    async fn permit(&self, tool: &str, args: &str, meta: &ToolCallMeta) -> Result<(), String> {
        let asker = match (self.mode, &self.asker) {
            (PermissionMode::Bypass, _) => return Ok(()),
            (PermissionMode::Ask, Some(asker)) => asker,
            _ => return Err(format!("permission denied: {tool} is not allowed here")),
        };
        let req = PermissionRequest {
            id: meta.call_id.clone(),
            tool: tool.into(),
            input: args.into(),
            summary: summary(tool, args),
        };
        let answer = tokio::select! {
            biased;
            () = meta.cancel.cancelled() => return Err(CANCELED.into()),
            answer = asker.ask(req) => answer.map_err(|e| e.to_string())?,
        };
        match answer.reason.trim() {
            _ if answer.allow => Ok(()),
            "" => Err("permission denied".into()),
            reason => Err(format!("permission denied: {reason}")),
        }
    }
}

#[async_trait::async_trait]
impl ToolHost for CodingTools {
    fn tools(&self, allowed: Option<&[String]>) -> Vec<ToolSpec> {
        // An entry may carry the MCP server's prefix.
        let listed = |name: &str| {
            allowed.is_none_or(|a| a.iter().any(|a| a.rsplit("__").next() == Some(name)))
        };
        let mut all = specs();
        all.retain(|s| listed(&s.name));
        all
    }

    async fn call(&self, name: &str, args: &str, meta: ToolCallMeta) -> ToolOutcome {
        let args = if args.trim().is_empty() { "{}" } else { args };
        self.run(name, args, meta)
            .await
            .unwrap_or_else(|text| ToolOutcome {
                text,
                is_error: true,
                ..Default::default()
            })
    }
}

fn parse<T: DeserializeOwned>(tool: &str, args: &str) -> Result<T, String> {
    serde_json::from_str(args).map_err(|e| format!("invalid {tool} arguments: {e}"))
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|_| Err("the tool crashed on this input".into()))
}

/// `line`, cut after [`MAX_LINE_CHARS`].
fn clip_line(line: &str) -> String {
    match line.char_indices().nth(MAX_LINE_CHARS) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line.to_owned(),
    }
}

fn specs() -> Vec<ToolSpec> {
    let spec = |name: &str, description: &str, required: &[&str], properties: Value| ToolSpec {
        name: name.into(),
        description: description.into(),
        schema: json!({"type": "object", "properties": properties, "required": required}),
        read_only: matches!(name, READ | GLOB | GREP),
        ..Default::default()
    };
    let path = json!({"type": "string", "description": "Relative to the project root, or absolute inside it"});
    let mut read = json!({
        "file_path": path,
        "offset": {"type": "integer", "description": "First line to show, from 1"},
        "limit": {"type": "integer", "description": "Lines to show (default 2000)"},
    });
    let mut read_about = "Read a file in the project. Text comes with line numbers, as `cat -n` prints it. Shows PNG, JPEG, GIF and WebP images.".to_owned();
    if cfg!(feature = "pdf") {
        read["pages"] =
            json!({"type": "string", "description": "PDF pages, \"3\" or \"1-5\", at most 20"});
        read_about.push_str(" Shows PDFs; one over 10 pages needs `pages`.");
    }
    vec![
        spec(READ, &read_about, &["file_path"], read),
        spec(
            EDIT,
            "Replace an exact string in a file you have read. Fails if old_string is not unique, unless replace_all is true.",
            &["file_path", "old_string", "new_string"],
            json!({
                "file_path": path,
                "old_string": {"type": "string", "description": "The text to replace, without the line numbers Read adds"},
                "new_string": {"type": "string"},
                "replace_all": {"type": "boolean"},
            }),
        ),
        spec(
            WRITE,
            "Create a file, or overwrite one you have read. Creates missing directories. Prefer Edit for changes to a file.",
            &["file_path", "content"],
            json!({"file_path": path, "content": {"type": "string"}}),
        ),
        spec(
            GLOB,
            "Find files by glob pattern. Respects .gitignore and includes hidden files. Prefer this over find.",
            &["pattern"],
            json!({
                "pattern": {"type": "string", "description": "Relative to path. *.rs matches at any depth, src/*.rs only in src"},
                "path": {"type": "string", "description": "Directory to look in (default: the project root)"},
            }),
        ),
        spec(
            GREP,
            "Search file contents with a regex. Case sensitive unless -i. Respects .gitignore and includes hidden files. Prefer this over grep and rg.",
            &["pattern"],
            json!({
                "pattern": {"type": "string", "description": "Regex (ripgrep syntax)"},
                "path": {"type": "string", "description": "File or directory to search (default: the project root)"},
                "glob": {"type": "string", "description": "Only files matching this glob, relative to path, e.g. *.go or **/*.{ts,tsx}"},
                "type": {"type": "string", "description": "Only this ripgrep file type, e.g. go, ts, py"},
                "output_mode": {
                    "type": "string",
                    "enum": ["content", "files_with_matches", "count"],
                    "description": "content (default): matching lines; files_with_matches: paths only; count: matching lines per file",
                },
                "-i": {"type": "boolean", "description": "Case insensitive"},
                "-A": {"type": "number", "description": "Lines of context after each match (content mode)"},
                "-B": {"type": "number", "description": "Lines of context before each match (content mode)"},
                "-C": {"type": "number", "description": "Lines of context around each match (content mode)"},
                "multiline": {"type": "boolean", "description": "Let patterns span lines; . matches newlines"},
            }),
        ),
        spec(
            BASH,
            "Run a bash command in the project root. Every call is a new shell: cd and variables do not carry over, and nothing can prompt for input. The middle of long output is cut.",
            &["command"],
            json!({
                "command": {"type": "string"},
                "timeout": {"type": "number", "description": "Seconds (default 120, at most 600)"},
            }),
        ),
    ]
}
