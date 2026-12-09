//! An interactive chat with any provider, stored in SQLite and resumed
//! across runs. `saddler_session::Sessions` runs the turns, so the chat can
//! switch providers, fork and rewind without losing the conversation.
//!
//! ```text
//! cargo run -p chat                  # Claude Code
//! cargo run -p chat -- codex         # or opencode | antigravity | grok | cursor
//! ```
//!
//! Commands: `/history` (numbered messages), `/switch <provider>`,
//! `/fork <n>` (continue in a new session that branches after message `n`),
//! `/rewind <n>` (drop everything after message `n`), `/new`, `/quit`.
//! Ctrl-C cancels the running turn;
//! Ctrl-C at the prompt twice exits. The database (and Cursor's bridge and
//! sign-in) live in `$CHAT_DIR`, default `<tmp>/saddler-chat`. Cursor uses
//! `$CURSOR_API_KEY`, else a browser sign-in.

use std::error::Error;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};

use rusqlite::Connection;
use saddler_core::permission::summary;
use saddler_core::{
    AgentEvent, Availability, ErrorKind, PermissionAbandoned, PermissionAsker, PermissionDecision,
    PermissionMode, PermissionRequest, Provider, ToolCallMeta, ToolHost, ToolOutcome, ToolSpec,
    TurnContext, TurnRequest,
};
use saddler_providers::acp::{AcpConfig, AcpProvider, builtin_agent};
use saddler_providers::claude::{ClaudeConfig, ClaudeProvider};
use saddler_providers::codex::{CodexConfig, CodexProvider};
use saddler_providers::cursor::{CursorConfig, CursorProvider};
use saddler_session::Sessions;
use saddler_store::sqlite::SqliteStore;
use saddler_store::{NewSession, Session, SessionStore};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

/// The MCP server name; the model sees `mcp__chat__note`.
const SERVER: &str = "chat";
const SCOPE: &str = "chat";

type Db = Arc<std::sync::Mutex<Connection>>;
/// Every stdin line, read by one thread: chat input and y/n answers share it.
type Lines = Arc<Mutex<mpsc::UnboundedReceiver<String>>>;

/// Saves notes in the app's own table, next to saddler's prefixed ones.
struct Notes(Db);

#[async_trait::async_trait]
impl ToolHost for Notes {
    fn tools(&self, _allowed: Option<&[String]>) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "note".into(),
            description: "Saves a short note for the user.".into(),
            schema: json!({
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"],
            }),
        }]
    }

    async fn call(&self, name: &str, args: &str, _meta: ToolCallMeta) -> ToolOutcome {
        let args: Value = serde_json::from_str(args).unwrap_or_default();
        let (Some(text), "note") = (args["text"].as_str(), name) else {
            return ToolOutcome {
                text: format!("bad call: {name} {args}"),
                is_error: true,
                ..Default::default()
            };
        };
        let db = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        match db.execute("INSERT INTO notes (text) VALUES (?1)", [text]) {
            Ok(_) => ToolOutcome {
                text: format!("saved note #{}", db.last_insert_rowid()),
                ..Default::default()
            },
            Err(e) => ToolOutcome {
                text: e.to_string(),
                is_error: true,
                ..Default::default()
            },
        }
    }
}

/// Asks y/n on stdin for anything outside the allowlist.
struct StdinAsker(Lines);

#[async_trait::async_trait]
impl PermissionAsker for StdinAsker {
    async fn ask(&self, req: PermissionRequest) -> Result<PermissionDecision, PermissionAbandoned> {
        print!("\n  allow {}? [y/N] ", req.summary);
        flush();
        let line = self
            .0
            .lock()
            .await
            .recv()
            .await
            .ok_or(PermissionAbandoned)?;
        let allow = line.trim().eq_ignore_ascii_case("y");
        Ok(PermissionDecision {
            allow,
            reason: if allow { "" } else { "The user declined." }.into(),
            ..Default::default()
        })
    }
}

fn stdin_lines() -> Lines {
    let (tx, rx) = mpsc::unbounded_channel();
    // A plain thread, not tokio's stdin: a pending read must not hold up exit.
    std::thread::spawn(move || {
        for line in std::io::stdin().lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    Arc::new(Mutex::new(rx))
}

async fn provider(name: &str, dir: &Path) -> Result<Box<dyn Provider>, Box<dyn Error>> {
    Ok(match name {
        "claude" => Box::new(ClaudeProvider::new(ClaudeConfig::default())),
        "codex" => Box::new(CodexProvider::new(CodexConfig::default())),
        "cursor" => Box::new(cursor(dir).await?),
        acp => Box::new(AcpProvider::new(AcpConfig {
            agent: builtin_agent(acp).ok_or_else(|| {
                format!(
                    "unknown provider {name:?}: claude | codex | cursor | opencode | antigravity | grok"
                )
            })?,
            ..Default::default()
        })),
    })
}

/// Installs the bridge on first use and signs in through the browser when
/// there is no API key.
async fn cursor(dir: &Path) -> Result<CursorProvider, Box<dyn Error>> {
    let install_dir = dir.join("cursor");
    let p = CursorProvider::new(CursorConfig {
        api_key: std::env::var("CURSOR_API_KEY").unwrap_or_default(),
        auth_file: Some(dir.join("cursor-auth.json")),
        install_dir: install_dir.clone(),
        ..Default::default()
    });
    if std::env::var_os("CURSOR_SDK_BRIDGE_BIN").is_none()
        && !install_dir.join("cursor-bridge").exists()
    {
        println!("installing the Cursor bridge…");
        p.install(&CancellationToken::new(), &|_| {}).await?;
    }
    if let Availability::Unavailable(_) = p.availability() {
        let login = p.start_login().await?;
        println!("sign in to Cursor: {}", login.auth_url);
        p.wait_login(&login.login_id).await?;
    }
    Ok(p)
}

/// Everything one turn needs besides the prompt.
struct Chat {
    provider: Box<dyn Provider>,
    dir: PathBuf,
    sessions: Sessions,
    store: Arc<dyn SessionStore>,
    session: Session,
    mcp: saddler_mcp::Server,
    notes: Arc<dyn ToolHost>,
    asker: Arc<dyn PermissionAsker>,
}

impl Chat {
    async fn new_session(&mut self) -> Result<(), Box<dyn Error>> {
        self.session = self
            .store
            .create_session(NewSession {
                scope: SCOPE.into(),
                provider: self.provider.id().into(),
                ..Default::default()
            })
            .await?;
        Ok(())
    }

    /// Runs one turn; returns whether Ctrl-C cancelled it.
    async fn turn(&mut self, prompt: &str) -> Result<bool, Box<dyn Error>> {
        let p = &*self.provider;
        let allowed = Some(vec![format!("mcp__{SERVER}__note")]);
        let (host_mcp, _reg) = self.mcp.register(
            SERVER,
            self.notes.clone(),
            allowed.clone(),
            Some(self.asker.clone()),
        );
        let streamed = AtomicBool::new(false);
        let sink = move |ev: AgentEvent| {
            if !ev.nested() {
                show(&ev, &streamed);
            }
        };

        let cancel = CancellationToken::new();
        let mut cx = TurnContext::new(cancel.clone(), Arc::new(sink));
        // Claude asks through the MCP server; Codex and ACP agents call this.
        cx.permissions = Some(self.asker.clone());
        let req = TurnRequest {
            prompt: prompt.into(),
            cwd: std::env::current_dir()?,
            host_mcp: Some(host_mcp),
            allowed_tools: allowed,
            permission_mode: PermissionMode::Ask,
            include_partials: true,
            ..Default::default()
        };

        // Records the turn and picks resume, transcript inject or app history.
        let run = self.sessions.run_turn(&self.session.id, p, req, cx);
        tokio::pin!(run);
        let mut cancelled = false;
        let result = loop {
            tokio::select! {
                r = &mut run => break r,
                _ = tokio::signal::ctrl_c(), if !cancelled => {
                    cancelled = true;
                    cancel.cancel();
                }
            }
        };
        match result {
            Ok(r) if r.is_error => println!("\n  error: {}", r.text),
            Ok(_) => println!(),
            Err(e) if e.kind == ErrorKind::Canceled => println!("\n  (cancelled)"),
            Err(e) => {
                let hint = p.status().await.login_hint;
                println!("\n  error: {e}");
                if !hint.is_empty() {
                    println!("  try `{hint}`");
                }
            }
        }
        Ok(cancelled)
    }

    async fn switch(&mut self, name: &str) -> Result<(), Box<dyn Error>> {
        let next = provider(name, &self.dir).await?;
        if let Availability::Unavailable(why) = next.availability() {
            return Err(why.into());
        }
        std::mem::replace(&mut self.provider, next).shutdown().await;
        println!("now on {}", self.provider.label());
        Ok(())
    }

    /// The id of message `n` as `/history` numbers them.
    async fn message_id(&self, n: &str) -> Result<String, Box<dyn Error>> {
        let n: usize = n
            .trim()
            .parse()
            .map_err(|_| "usage: /fork <n>, /rewind <n>")?;
        let t = self.store.transcript(&self.session.id).await?;
        Ok(t.get(n).ok_or(format!("no message {n}"))?.id.clone())
    }

    async fn fork(&mut self, n: &str) -> Result<(), Box<dyn Error>> {
        let at = self.message_id(n).await?;
        self.session = self.sessions.fork(&self.session.id, &at).await?;
        println!("forked into {}", self.session.id);
        Ok(())
    }

    async fn rewind(&mut self, n: &str) -> Result<(), Box<dyn Error>> {
        let to = self.message_id(n).await?;
        self.sessions.rewind(&self.session.id, &to).await?;
        println!("rewound to message {}", n.trim());
        Ok(())
    }

    async fn history(&self) -> Result<(), Box<dyn Error>> {
        for (n, m) in self
            .store
            .transcript(&self.session.id)
            .await?
            .iter()
            .enumerate()
        {
            println!("[{n}] {} ({})", m.role.as_str(), m.provider);
            for b in &m.content {
                if let Some(t) = b.as_text() {
                    println!("{:>9}  {}", "", t.text);
                } else if let Some(u) = b.as_tool_use() {
                    println!("{:>9}  → {}", "", summary(&u.name, &u.input));
                } else if let Some(r) = b.as_tool_result() {
                    println!("{:>9}  {}", "", result_line(&r.result, r.is_error));
                }
            }
        }
        Ok(())
    }
}

/// Prints streamed text as it arrives and tools as one line each.
fn show(ev: &AgentEvent, streamed: &AtomicBool) {
    match ev {
        AgentEvent::TextDelta { text, .. } => {
            streamed.store(true, Ordering::Relaxed);
            print!("{text}");
            flush();
        }
        // The complete block repeats the deltas; print it only without them.
        AgentEvent::Text { text, .. } => {
            if !streamed.swap(false, Ordering::Relaxed) {
                print!("{text}");
            }
            println!();
        }
        AgentEvent::Step(s) => println!("  → {}", summary(&s.name, &s.input)),
        AgentEvent::ToolResult(r) => println!("  {}", result_line(&r.text, r.is_error)),
        AgentEvent::Notice { text } => println!("  ({text})"),
        _ => {}
    }
}

fn result_line(text: &str, is_error: bool) -> String {
    let first = text.lines().next().unwrap_or_default();
    let first: String = first.chars().take(100).collect();
    format!("{} {first}", if is_error { "✗" } else { "✓" })
}

fn flush() {
    let _ = std::io::stdout().flush();
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let name = std::env::args().nth(1).unwrap_or_else(|| "claude".into());
    let dir = std::env::var_os("CHAT_DIR")
        .map_or_else(|| std::env::temp_dir().join("saddler-chat"), PathBuf::from);
    std::fs::create_dir_all(&dir)?;
    let provider = provider(&name, &dir).await?;
    if let Availability::Unavailable(why) = provider.availability() {
        return Err(why.into());
    }

    // The app owns the connection; saddler's tables share it under a prefix.
    let conn = Connection::open(dir.join("chat.db"))?;
    conn.execute(
        "CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, text TEXT NOT NULL)",
        [],
    )?;
    let db: Db = Arc::new(std::sync::Mutex::new(conn));
    let store: Arc<dyn SessionStore> = Arc::new(SqliteStore::open(db.clone(), "saddler_").await?);

    let last = store.list_sessions(SCOPE).await?.pop();
    let mcp = saddler_mcp::Server::new();
    mcp.start().await?;
    let lines = stdin_lines();
    let mut chat = Chat {
        provider,
        dir,
        sessions: Sessions::new(store.clone()),
        store,
        session: Session::default(),
        mcp,
        notes: Arc::new(Notes(db)),
        asker: Arc::new(StdinAsker(lines.clone())),
    };
    match last {
        Some(s) => {
            println!("resuming {} (/new starts over)", s.id);
            chat.session = s;
        }
        None => chat.new_session().await?,
    }
    println!(
        "{} · /history /switch <provider> /fork <n> /rewind <n> /new /quit",
        chat.provider.label()
    );

    // Set by any Ctrl-C; a Ctrl-C at the prompt while set exits.
    let mut armed = false;
    loop {
        print!("> ");
        flush();
        let line = tokio::select! {
            line = async { lines.lock().await.recv().await } => line,
            _ = tokio::signal::ctrl_c() => {
                if armed {
                    println!();
                    break;
                }
                armed = true;
                println!("\n(Ctrl-C again to quit)");
                continue;
            }
        };
        let Some(line) = line else { break };
        armed = false;
        match line.trim() {
            "" => {}
            "/quit" => break,
            "/new" => {
                chat.new_session().await?;
                println!("new session {}", chat.session.id);
            }
            "/history" => chat.history().await?,
            cmd if cmd.starts_with('/') => {
                let (cmd, arg) = cmd.split_once(' ').unwrap_or((cmd, ""));
                let done = match cmd {
                    "/switch" => chat.switch(arg.trim()).await,
                    "/fork" => chat.fork(arg).await,
                    "/rewind" => chat.rewind(arg).await,
                    _ => Err(format!("unknown command {cmd}").into()),
                };
                if let Err(e) = done {
                    println!("  {e}");
                }
            }
            prompt => armed = chat.turn(prompt).await?,
        }
    }

    chat.provider.shutdown().await;
    chat.mcp.close().await?;
    Ok(())
}
