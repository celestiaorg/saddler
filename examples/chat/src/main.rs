//! An interactive chat with any provider, stored in SQLite and resumed
//! across runs. `saddler::session::Sessions` runs the turns, so the chat can
//! switch providers, fork and rewind without losing the conversation.
//!
//! ```text
//! cargo run -p chat                  # Claude Code
//! cargo run -p chat -- codex         # or opencode | antigravity | grok | cursor
//! ```
//!
//! Type `/help` for the commands. Ctrl-C cancels the running turn; Ctrl-C at
//! the prompt twice exits. The database (and Cursor's bridge and sign-in)
//! live in `$CHAT_DIR`, default `<tmp>/saddler-chat`. Cursor uses
//! `$CURSOR_API_KEY`, else a browser sign-in. `NO_COLOR` turns colors off.

use std::error::Error;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, PoisonError};

use rusqlite::Connection;
use saddler::permission::summary;
use saddler::providers::acp::{AcpConfig, AcpProvider, builtin_agent};
use saddler::providers::claude::{ClaudeConfig, ClaudeProvider};
use saddler::providers::codex::{CodexConfig, CodexProvider};
use saddler::providers::cursor::{CursorConfig, CursorProvider};
use saddler::session::Sessions;
use saddler::store::sqlite::SqliteStore;
use saddler::store::{NewSession, Session, SessionStore};
use saddler::{
    AgentEvent, Availability, ErrorKind, MessageId, PermissionAbandoned, PermissionAsker,
    PermissionDecision, PermissionMode, PermissionRequest, Provider, TokenUsage, ToolCallMeta,
    ToolHost, ToolOutcome, ToolSpec, TurnContext, TurnRequest, TurnResult, parse_model_ref,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

/// The MCP server name; the model sees `mcp__chat__note`.
const SERVER: &str = "chat";
const SCOPE: &str = "chat";
const PROVIDERS: &str = "claude | codex | cursor | opencode | antigravity | grok";

const COMMANDS: &[(&str, &str)] = &[
    (
        "/switch <provider>",
        "change agent; the conversation carries over",
    ),
    (
        "/model [id]",
        "list models, or pick one (empty = provider default)",
    ),
    ("/history", "numbered messages of this session"),
    ("/fork <n>", "branch a new session after message n"),
    ("/rewind <n>", "drop everything after message n"),
    ("/sessions", "every saved session"),
    ("/resume <n>", "continue session n from /sessions"),
    ("/notes", "notes the agent saved with the app's own tool"),
    ("/new", "start a fresh session"),
    ("/quit", "exit"),
];

type Db = Arc<std::sync::Mutex<Connection>>;
/// Every stdin line, read by one thread: chat input and y/n answers share it.
type Lines = Arc<Mutex<mpsc::UnboundedReceiver<String>>>;

fn color() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none())
}

fn paint(code: &str, s: impl std::fmt::Display) -> String {
    if color() {
        format!("\x1b[{code}m{s}\x1b[0m")
    } else {
        s.to_string()
    }
}

fn bold(s: impl std::fmt::Display) -> String {
    paint("1", s)
}
fn dim(s: impl std::fmt::Display) -> String {
    paint("2", s)
}
fn cyan(s: impl std::fmt::Display) -> String {
    paint("36", s)
}
fn green(s: impl std::fmt::Display) -> String {
    paint("32", s)
}
fn red(s: impl std::fmt::Display) -> String {
    paint("31", s)
}
fn yellow(s: impl std::fmt::Display) -> String {
    paint("33", s)
}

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
            ..Default::default()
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
        print!("\n{} allow {}? [y/N] ", yellow("?"), bold(&req.summary));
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
            agent: builtin_agent(acp)
                .ok_or_else(|| format!("unknown provider {name:?}: {PROVIDERS}"))?,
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
        println!("{}", dim("installing the Cursor bridge…"));
        p.install(&CancellationToken::new(), &|_| {}).await?;
    }
    if let Availability::Unavailable(_) = p.availability() {
        let login = p.start_login().await?;
        println!("sign in to Cursor: {}", cyan(&login.auth_url));
        p.wait_login(&login.login_id).await?;
    }
    Ok(p)
}

/// Renders one turn's live events; shared with the sink.
#[derive(Default)]
struct View {
    /// The cursor sits after streamed text, not at a line start.
    mid_line: AtomicBool,
    text_streamed: AtomicBool,
    thinking_streamed: AtomicBool,
    /// The model the harness reported in `Init`.
    model: std::sync::Mutex<String>,
}

impl View {
    fn line(&self, s: &str) {
        if self.mid_line.swap(false, Ordering::Relaxed) {
            println!();
        }
        println!("{s}");
    }

    fn inline(&self, s: &str) {
        self.mid_line.store(true, Ordering::Relaxed);
        print!("{s}");
        flush();
    }

    fn end_line(&self) {
        if self.mid_line.swap(false, Ordering::Relaxed) {
            println!();
        }
    }

    fn show(&self, ev: &AgentEvent) {
        match ev {
            AgentEvent::Init { model, .. } if !model.is_empty() => {
                *self.model.lock().unwrap_or_else(PoisonError::into_inner) = model.clone();
            }
            AgentEvent::ThinkingDelta { text, .. } => {
                if !self.thinking_streamed.swap(true, Ordering::Relaxed) {
                    self.end_line();
                    self.inline(&dim("✻ "));
                }
                self.inline(&dim(text));
            }
            AgentEvent::ThinkingTokens { tokens, .. } => {
                print!("\r{}", dim(format!("✻ thinking ~{tokens} tokens")));
                self.mid_line.store(true, Ordering::Relaxed);
                flush();
            }
            AgentEvent::Thinking { text, .. } => {
                if self.thinking_streamed.swap(false, Ordering::Relaxed) || text.is_empty() {
                    self.end_line();
                } else {
                    self.line(&dim(format!("✻ {text}")));
                }
            }
            AgentEvent::TextDelta { text, .. } => {
                if !self.text_streamed.swap(true, Ordering::Relaxed) {
                    self.end_line();
                }
                self.inline(text);
            }
            // The complete block repeats the deltas; print it only without them.
            AgentEvent::Text { text, .. } => {
                if self.text_streamed.swap(false, Ordering::Relaxed) {
                    self.end_line();
                } else {
                    self.line(text);
                }
            }
            AgentEvent::Step(s) => {
                self.line(&format!("{} {}", cyan("⏺"), summary(&s.name, &s.input)))
            }
            AgentEvent::ToolResult(r) => {
                self.line(&format!("  {}", result_line(&r.text, r.is_error)));
            }
            AgentEvent::Notice { text } => self.line(&yellow(format!("({text})"))),
            AgentEvent::Fallback {
                from_model,
                to_model,
                ..
            } if !to_model.is_empty() => {
                self.line(&yellow(format!("↯ {from_model} → {to_model}")));
            }
            AgentEvent::Compact { status, .. } if status == saddler::event::COMPACT_DONE => {
                self.line(&dim("context compacted"));
            }
            _ => {}
        }
    }
}

/// Everything one turn needs besides the prompt.
struct Chat {
    provider: Box<dyn Provider>,
    /// Empty = the provider's default.
    model: String,
    /// What the provider's default turned out to be: reported at a turn's
    /// start and recorded on its messages. Empty until a turn has run.
    default_model: String,
    dir: PathBuf,
    sessions: Sessions,
    store: Arc<dyn SessionStore>,
    session: Session,
    mcp: saddler::mcp::Server,
    notes: Arc<dyn ToolHost>,
    db: Db,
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

    /// The model the next turn runs.
    fn model_name(&self) -> String {
        match (self.model.as_str(), self.default_model.as_str()) {
            ("", "") => "default model".into(),
            ("", seen) => format!("{} (default)", self.provider.model_label(seen)),
            (picked, _) => self.provider.model_label(picked),
        }
    }

    /// Picks up the default model from this provider's last recorded reply.
    async fn learn_default_model(&mut self) -> Result<(), Box<dyn Error>> {
        let t = self.store.transcript(&self.session.id).await?;
        if let Some(m) = t
            .iter()
            .rev()
            .find(|m| m.provider == self.provider.id() && !m.model.is_empty())
        {
            self.default_model = m.model.clone();
        }
        Ok(())
    }

    /// One line: which agent, which model, which session.
    async fn status(&self) -> Result<(), Box<dyn Error>> {
        let n = self.store.transcript(&self.session.id).await?.len();
        println!(
            "{} {} {}",
            bold(self.provider.label()),
            dim(format!("· {} ·", self.model_name())),
            dim(format!("session {} · {n} messages", self.session.id)),
        );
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
        let view = Arc::new(View::default());
        let v = view.clone();
        let sink = move |ev: AgentEvent| {
            if !ev.nested() {
                v.show(&ev);
            }
        };

        let cancel = CancellationToken::new();
        let mut cx = TurnContext::new(cancel.clone(), Arc::new(sink));
        // Claude asks through the MCP server; Codex and ACP agents call this.
        cx.permissions = Some(self.asker.clone());
        let req = TurnRequest {
            prompt: prompt.into(),
            model: self.model.clone(),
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
        view.end_line();
        match result {
            Ok(r) if r.is_error => println!("{}", red(format!("error: {}", r.text))),
            Ok(r) => {
                let model = view
                    .model
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                println!("{}", dim(footer(p, &model, &r)));
                if self.model.is_empty() && !model.is_empty() {
                    self.default_model = model;
                }
            }
            Err(e) if e.kind == ErrorKind::Canceled => println!("{}", yellow("(cancelled)")),
            Err(e) => {
                let hint = p.status().await.login_hint;
                println!("{}", red(format!("error: {e}")));
                if !hint.is_empty() {
                    println!("  try `{hint}`");
                }
            }
        }
        println!();
        Ok(cancelled)
    }

    async fn switch(&mut self, name: &str) -> Result<(), Box<dyn Error>> {
        let next = provider(name, &self.dir).await?;
        if let Availability::Unavailable(why) = next.availability() {
            return Err(why.into());
        }
        std::mem::replace(&mut self.provider, next).shutdown().await;
        self.model.clear();
        self.default_model.clear();
        self.learn_default_model().await?;
        print!("{} ", green("switched, context carries over:"));
        self.status().await
    }

    async fn model(&mut self, id: &str) -> Result<(), Box<dyn Error>> {
        if !id.is_empty() {
            self.model = id.into();
            return self.status().await;
        }
        for m in self.provider.models().await? {
            let id = parse_model_ref(&m.model_ref).id;
            let current = if self.model.is_empty() {
                &self.default_model
            } else {
                &self.model
            };
            let mark = if id == *current {
                green("●")
            } else {
                " ".into()
            };
            println!("{mark} {id:<32} {}", dim(&m.label));
        }
        if self.model.is_empty() {
            println!("{}", dim("(using the provider default)"));
        }
        Ok(())
    }

    /// The id of message `n` as `/history` numbers them.
    async fn message_id(&self, n: &str) -> Result<MessageId, Box<dyn Error>> {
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
        print!("{} ", green(format!("forked after message {}:", n.trim())));
        self.status().await
    }

    async fn rewind(&mut self, n: &str) -> Result<(), Box<dyn Error>> {
        let to = self.message_id(n).await?;
        self.sessions.rewind(&self.session.id, &to).await?;
        print!("{} ", green(format!("rewound to message {}:", n.trim())));
        self.status().await
    }

    async fn history(&self) -> Result<(), Box<dyn Error>> {
        for (n, m) in self
            .store
            .transcript(&self.session.id)
            .await?
            .iter()
            .enumerate()
        {
            let who = match m.role.as_str() {
                "user" => green("you"),
                role => cyan(role),
            };
            println!("{} {who} {}", dim(format!("[{n}]")), dim(&m.provider));
            for b in &m.content {
                if let Some(t) = b.as_text() {
                    println!("     {}", t.text);
                } else if let Some(u) = b.as_tool_use() {
                    println!("     {} {}", cyan("⏺"), summary(&u.name, &u.input));
                } else if let Some(r) = b.as_tool_result() {
                    println!("       {}", result_line(&r.result, r.is_error));
                }
            }
        }
        Ok(())
    }

    async fn list_sessions(&self) -> Result<Vec<Session>, Box<dyn Error>> {
        Ok(self.store.list_sessions(SCOPE).await?)
    }

    async fn show_sessions(&self) -> Result<(), Box<dyn Error>> {
        for (n, s) in self.list_sessions().await?.iter().enumerate() {
            let count = self.store.transcript(&s.id).await?.len();
            let here = if s.id == self.session.id {
                green("●")
            } else {
                " ".into()
            };
            let fork = s
                .parent_session_id
                .as_ref()
                .map(|p| format!(" · fork of {p}"))
                .unwrap_or_default();
            println!(
                "{here} {} {} {}",
                dim(format!("[{n}]")),
                s.id,
                dim(format!("{} · {count} messages{fork}", s.provider)),
            );
        }
        Ok(())
    }

    async fn resume(&mut self, n: &str) -> Result<(), Box<dyn Error>> {
        let n: usize = n.trim().parse().map_err(|_| "usage: /resume <n>")?;
        self.session = self
            .list_sessions()
            .await?
            .into_iter()
            .nth(n)
            .ok_or(format!("no session {n}"))?;
        self.learn_default_model().await?;
        self.status().await
    }

    fn notes(&self) -> Result<(), Box<dyn Error>> {
        let db = self.db.lock().unwrap_or_else(PoisonError::into_inner);
        let mut stmt = db.prepare("SELECT id, text FROM notes ORDER BY id")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        let mut any = false;
        for row in rows {
            let (id, text) = row?;
            println!("{} {text}", dim(format!("#{id}")));
            any = true;
        }
        if !any {
            println!("{}", dim("no notes yet: ask the agent to save one"));
        }
        Ok(())
    }
}

/// `claude-sonnet-4-6 · 1.2k in · 340 out · ctx 6% · 3.1s`
fn footer(p: &dyn Provider, model: &str, r: &TurnResult) -> String {
    let billed = if r.total == TokenUsage::default() {
        &r.usage
    } else {
        &r.total
    };
    let mut parts = vec![if model.is_empty() {
        p.label().to_owned()
    } else {
        p.model_label(model)
    }];
    let input = billed.input_tokens + billed.cache_read_tokens + billed.cache_creation_tokens;
    if input > 0 || billed.output_tokens > 0 {
        parts.push(format!(
            "{} in · {} out",
            tokens(input),
            tokens(billed.output_tokens)
        ));
    }
    if r.usage.context_window > 0 {
        parts.push(format!(
            "ctx {}%",
            r.usage.context_used() * 100 / r.usage.context_window
        ));
    }
    if r.duration_ms > 0 {
        parts.push(format!(
            "{}.{}s",
            r.duration_ms / 1000,
            r.duration_ms % 1000 / 100
        ));
    }
    parts.join(" · ")
}

fn tokens(n: i64) -> String {
    if n >= 1000 {
        format!("{}.{}k", n / 1000, n % 1000 / 100)
    } else {
        n.to_string()
    }
}

fn result_line(text: &str, is_error: bool) -> String {
    let first = text.lines().next().unwrap_or_default();
    let first: String = first.chars().take(100).collect();
    if is_error {
        format!("{} {}", red("✗"), dim(first))
    } else {
        format!("{} {}", green("✓"), dim(first))
    }
}

fn help() {
    for (cmd, what) in COMMANDS {
        println!("  {} {}", cyan(format!("{cmd:<20}")), dim(what));
    }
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
    let db_path = dir.join("chat.db");
    let conn = Connection::open(&db_path)?;
    conn.execute(
        "CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, text TEXT NOT NULL)",
        [],
    )?;
    let db: Db = Arc::new(std::sync::Mutex::new(conn));
    let store: Arc<dyn SessionStore> = Arc::new(SqliteStore::open(db.clone(), "saddler_").await?);

    let last = store.list_sessions(SCOPE).await?.pop();
    let mcp = saddler::mcp::Server::new();
    mcp.start().await?;
    let lines = stdin_lines();
    let mut chat = Chat {
        provider,
        model: String::new(),
        default_model: String::new(),
        dir,
        sessions: Sessions::new(store.clone()),
        store,
        session: Session::default(),
        mcp,
        notes: Arc::new(Notes(db.clone())),
        db,
        asker: Arc::new(StdinAsker(lines.clone())),
    };
    let resumed = last.is_some();
    match last {
        Some(s) => chat.session = s,
        None => chat.new_session().await?,
    }
    chat.learn_default_model().await?;

    println!(
        "{} {}",
        bold("saddler chat"),
        dim(format!("· {}", db_path.display()))
    );
    chat.status().await?;
    if resumed {
        println!("{}", dim("resumed the last session; /new starts over"));
    }
    println!(
        "{}\n",
        dim(format!("/help for commands · agents: {PROVIDERS}"))
    );

    // Set by any Ctrl-C; a Ctrl-C at the prompt while set exits.
    let mut armed = false;
    loop {
        print!(
            "{} {} {} ",
            bold(cyan(chat.provider.id())),
            dim(chat.model_name()),
            bold(cyan("›"))
        );
        flush();
        let line = tokio::select! {
            line = async { lines.lock().await.recv().await } => line,
            _ = tokio::signal::ctrl_c() => {
                if armed {
                    println!();
                    break;
                }
                armed = true;
                println!("\n{}", dim("(Ctrl-C again to quit)"));
                continue;
            }
        };
        let Some(line) = line else { break };
        armed = false;
        let done = match line.trim() {
            "" => Ok(()),
            "/quit" => break,
            "/help" => {
                help();
                Ok(())
            }
            "/new" => match chat.new_session().await {
                Ok(()) => chat.status().await,
                Err(e) => Err(e),
            },
            "/history" => chat.history().await,
            "/sessions" => chat.show_sessions().await,
            "/notes" => chat.notes(),
            cmd if cmd.starts_with('/') => {
                let (cmd, arg) = cmd.split_once(' ').unwrap_or((cmd, ""));
                match cmd {
                    "/switch" => chat.switch(arg.trim()).await,
                    "/model" => chat.model(arg.trim()).await,
                    "/fork" => chat.fork(arg).await,
                    "/rewind" => chat.rewind(arg).await,
                    "/resume" => chat.resume(arg).await,
                    _ => Err(format!("unknown command {cmd}; /help lists them").into()),
                }
            }
            prompt => {
                println!();
                armed = chat.turn(prompt).await?;
                Ok(())
            }
        };
        if let Err(e) = done {
            println!("{}", red(e));
        }
    }

    chat.provider.shutdown().await;
    chat.mcp.close().await?;
    Ok(())
}
