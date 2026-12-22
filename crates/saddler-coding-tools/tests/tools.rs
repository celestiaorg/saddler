//! Every tool through [`ToolHost::call`], in a temporary project.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use saddler_coding_tools::{CodingTools, READ_ONLY_TOOLS, TOOLS};
use saddler_core::{
    PermissionAbandoned, PermissionAsker, PermissionDecision, PermissionMode, PermissionRequest,
    ToolCallMeta, ToolHost, ToolOutcome,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

fn project(files: &[(&str, &str)]) -> (TempDir, CodingTools) {
    let dir = tempfile::tempdir().unwrap();
    for (name, body) in files {
        let path = dir.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    let tools = CodingTools::new(dir.path()).with_permissions(PermissionMode::Bypass, None);
    (dir, tools)
}

async fn run(tools: &CodingTools, name: &str, args: Value) -> ToolOutcome {
    let meta = ToolCallMeta {
        call_id: "call-1".into(),
        cancel: CancellationToken::new(),
    };
    tools.call(name, &args.to_string(), meta).await
}

async fn ok(tools: &CodingTools, name: &str, args: Value) -> String {
    let out = run(tools, name, args).await;
    assert!(!out.is_error, "{}", out.text);
    out.text
}

async fn err(tools: &CodingTools, name: &str, args: Value) -> String {
    let out = run(tools, name, args).await;
    assert!(out.is_error, "{}", out.text);
    out.text
}

fn text(dir: &TempDir, name: &str) -> String {
    std::fs::read_to_string(dir.path().join(name)).unwrap()
}

#[tokio::test]
async fn tools_follow_the_allowlist() {
    let (_dir, tools) = project(&[]);
    let names = |allowed: Option<&[String]>| -> Vec<String> {
        tools.tools(allowed).into_iter().map(|t| t.name).collect()
    };
    assert_eq!(names(None), TOOLS);
    assert_eq!(names(Some(&READ_ONLY_TOOLS.map(String::from))).len(), 3);
    assert_eq!(names(Some(&["mcp__app__Bash".into()])), ["Bash"]);
    assert!(names(Some(&[])).is_empty());
    assert_eq!(err(&tools, "Nope", json!({})).await, "unknown tool: Nope");
}

#[tokio::test]
async fn read_numbers_lines_and_says_how_to_read_on() {
    let long = "x".repeat(3000);
    let (dir, tools) = project(&[
        ("a.txt", "one\ntwo\n\nfour"),
        ("empty", ""),
        ("long", &long),
        ("big", &"some text on a line\n".repeat(5000)),
        ("wide", &format!("{}\n", "y".repeat(1999)).repeat(2000)),
        ("bin", "a\0b"),
    ]);
    let read = |args: Value| ok(&tools, "Read", args);
    assert_eq!(
        read(json!({"file_path": "a.txt"})).await,
        "1\tone\n2\ttwo\n3\t\n4\tfour\n"
    );
    assert_eq!(
        read(json!({"file_path": "a.txt", "offset": 2.0, "limit": 1})).await,
        "2\ttwo\n\n<lines 2-2 of 4: pass offset 3 to read on>\n"
    );
    assert_eq!(read(json!({"file_path": "empty"})).await, "<empty file>");
    assert_eq!(
        read(json!({"file_path": "long", "limit": null})).await,
        format!("1\t{}…\n", "x".repeat(2000))
    );
    let big = read(json!({"file_path": "big"})).await;
    assert!(
        big.ends_with("<lines 1-2000 of 5000: pass offset 2001 to read on>\n"),
        "{}",
        &big[big.len() - 80..]
    );
    let wide = read(json!({"file_path": "wide"})).await;
    assert!(wide.len() < 210_000, "{}", wide.len());
    assert!(wide.contains("to read on"));

    std::fs::create_dir(dir.path().join("sub")).unwrap();
    for (args, want) in [
        (json!({"file_path": "a.txt", "offset": 9}), "has 4 lines"),
        (json!({"file_path": "bin"}), "binary file"),
        (json!({"file_path": "sub"}), "is a directory"),
        (json!({"file_path": "none"}), "none: No such file"),
        (json!({"file_path": " "}), "path is empty"),
        (json!({}), "missing field `file_path`"),
    ] {
        let e = err(&tools, "Read", args).await;
        assert!(e.contains(want), "{e}");
    }
}

#[tokio::test]
async fn read_shows_an_image_by_its_bytes() {
    let (dir, tools) = project(&[("fake.png", "only text\n")]);
    std::fs::write(dir.path().join("dot.jpg"), b"\x89PNG\r\n\x1a\n\0").unwrap();
    let out = run(&tools, "Read", json!({"file_path": "dot.jpg"})).await;
    assert_eq!(out.text, "dot.jpg (image/png)");
    assert_eq!(out.images[0].mime, "image/png");
    assert_eq!(out.images[0].data, "iVBORw0KGgoA");
    let out = ok(&tools, "Read", json!({"file_path": "fake.png"})).await;
    assert_eq!(out, "1\tonly text\n");
}

#[tokio::test]
async fn paths_stay_inside_the_project() {
    let (dir, tools) = project(&[("a.txt", "a\n"), ("sub/b.txt", "b\n")]);
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("x"), "secret").unwrap();
    let link = |to: &Path, name: &str| {
        std::os::unix::fs::symlink(to, dir.path().join(name)).unwrap();
    };
    link(outside.path(), "link");
    link(&outside.path().join("new"), "dangling");
    link(&dir.path().join("a.txt"), "inner");

    let abs = |p: &Path| p.to_string_lossy().into_owned();
    for path in [
        "../x".into(),
        "sub/../../x".into(),
        "missing/../../x".into(),
        abs(&outside.path().join("x")),
        "link/x".into(),
        "link/new/dir/file".into(),
        "dangling".into(),
    ] {
        for (tool, args) in [
            ("Read", json!({"file_path": path})),
            ("Write", json!({"file_path": path, "content": "x"})),
            ("Grep", json!({"pattern": "s", "path": path})),
            ("Glob", json!({"pattern": "*", "path": path})),
        ] {
            let e = err(&tools, tool, args).await;
            assert!(e.contains("outside the project"), "{tool} {path}: {e}");
        }
    }
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 1);

    for path in [
        "a.txt".into(),
        "sub/../a.txt".into(),
        "inner".into(),
        abs(&dir.path().join("a.txt")),
    ] {
        assert_eq!(
            ok(&tools, "Read", json!({"file_path": path})).await,
            "1\ta\n"
        );
    }
}

#[tokio::test]
async fn edit_replaces_exact_text() {
    let (dir, tools) = project(&[("a.go", "hello world\n"), ("dup", "a b a\n")]);
    // Latin-1 bytes around the edit survive it.
    std::fs::write(dir.path().join("latin"), b"caf\xe9 old \xe9\n").unwrap();
    for f in ["a.go", "dup", "latin"] {
        ok(&tools, "Read", json!({"file_path": f})).await;
    }
    let edit = |f: &str, old: &str, new: &str| json!({"file_path": f, "old_string": old, "new_string": new});
    ok(&tools, "Edit", edit("a.go", "hello", "hi")).await;
    assert_eq!(text(&dir, "a.go"), "hi world\n");
    ok(&tools, "Edit", edit("latin", "old", "new")).await;
    assert_eq!(
        std::fs::read(dir.path().join("latin")).unwrap(),
        b"caf\xe9 new \xe9\n"
    );
    for (args, want) in [
        (edit("dup", "a", "c"), "matches 2 times"),
        (edit("dup", "z", "c"), "not found"),
        (edit("dup", "a", "a"), "the same"),
        (edit("dup", "", "c"), "empty"),
        (edit("none", "a", "c"), "No such file"),
    ] {
        let e = err(&tools, "Edit", args).await;
        assert!(e.contains(want), "{e}");
    }
    let mut all = edit("dup", "a", "c");
    all["replace_all"] = true.into();
    ok(&tools, "Edit", all).await;
    assert_eq!(text(&dir, "dup"), "c b c\n");
}

#[tokio::test]
async fn write_creates_files_and_refuses_misspelled_arguments() {
    let (dir, tools) = project(&[]);
    ok(
        &tools,
        "Write",
        json!({"file_path": "new/dir/b.txt", "content": "new"}),
    )
    .await;
    assert_eq!(text(&dir, "new/dir/b.txt"), "new");
    ok(&tools, "Write", json!({"file_path": "e", "content": ""})).await;
    assert_eq!(text(&dir, "e"), "");
    let e = err(&tools, "Write", json!({"file_path": "w", "contents": "x"})).await;
    assert!(e.contains("contents"), "{e}");
    assert!(!dir.path().join("w").exists());
    let e = err(&tools, "Write", json!({"file_path": "new", "content": "x"})).await;
    assert!(e.contains("is a directory"), "{e}");
}

#[tokio::test]
async fn a_file_changes_only_as_the_session_last_saw_it() {
    let (dir, tools) = project(&[("a.txt", "one\n")]);
    let edit =
        |old: &str, new: &str| json!({"file_path": "a.txt", "old_string": old, "new_string": new});
    let write = json!({"file_path": "a.txt", "content": "mine\n"});
    for (tool, args) in [("Edit", edit("one", "two")), ("Write", write.clone())] {
        let e = err(&tools, tool, args).await;
        assert!(e.contains("not been read"), "{e}");
    }
    ok(&tools, "Read", json!({"file_path": "a.txt"})).await;
    // A later turn's clone knows what the session read.
    let turn = tools.clone().with_permissions(PermissionMode::Bypass, None);
    ok(&turn, "Edit", edit("one", "two")).await;
    ok(&tools, "Edit", edit("two", "three")).await;
    std::fs::write(dir.path().join("a.txt"), "theirs, longer\n").unwrap();
    let e = err(&tools, "Write", write.clone()).await;
    assert!(e.contains("changed since"), "{e}");
    assert_eq!(text(&dir, "a.txt"), "theirs, longer\n");
    ok(&tools, "Read", json!({"file_path": "a.txt"})).await;
    ok(&tools, "Write", write).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn parallel_edits_of_one_file_all_land() {
    let body: String = (0..20).map(|i| format!("line-{i:02}\n")).collect();
    let (dir, tools) = project(&[("a.txt", &body)]);
    ok(&tools, "Read", json!({"file_path": "a.txt"})).await;
    let mut set = tokio::task::JoinSet::new();
    for i in 0..20 {
        let tools = tools.clone();
        set.spawn(async move {
            let args = json!({"file_path": "a.txt", "old_string": format!("line-{i:02}"),
                "new_string": format!("done-{i:02}")});
            ok(&tools, "Edit", args).await
        });
    }
    set.join_all().await;
    assert_eq!(text(&dir, "a.txt"), body.replace("line", "done"));
}

/// Answers `allow`, after running `first`.
struct Asker {
    allow: bool,
    asked: Mutex<Vec<PermissionRequest>>,
    first: Box<dyn Fn() + Send + Sync>,
}

impl Asker {
    fn new(allow: bool, first: impl Fn() + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            allow,
            asked: Mutex::default(),
            first: Box::new(first),
        })
    }
}

#[async_trait::async_trait]
impl PermissionAsker for Asker {
    async fn ask(&self, req: PermissionRequest) -> Result<PermissionDecision, PermissionAbandoned> {
        (self.first)();
        self.asked.lock().push(req);
        Ok(PermissionDecision {
            allow: self.allow,
            reason: "not today".into(),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn changes_wait_for_permission() {
    let (dir, tools) = project(&[("a.txt", "one\n")]);
    let write = json!({"file_path": "new.txt", "content": "x"});
    let bash = json!({"command": "touch ran"});
    let ran = |dir: &TempDir| dir.path().join("ran").exists();

    let no = Asker::new(false, || {});
    for (tools, want) in [
        (CodingTools::new(dir.path()), "Bash is not allowed here"),
        (
            tools.clone().with_permissions(PermissionMode::Ask, None),
            "Bash is not allowed here",
        ),
        (
            tools
                .clone()
                .with_permissions(PermissionMode::Deny, Some(Asker::new(true, || {}))),
            "Bash is not allowed here",
        ),
        (
            tools
                .clone()
                .with_permissions(PermissionMode::Ask, Some(no.clone())),
            "not today",
        ),
    ] {
        ok(&tools, "Read", json!({"file_path": "a.txt"})).await;
        let e = err(&tools, "Bash", bash.clone()).await;
        assert_eq!(e, format!("permission denied: {want}"));
        assert!(!ran(&dir));
        let e = err(&tools, "Write", write.clone()).await;
        assert!(e.starts_with("permission denied"), "{e}");
        assert!(!dir.path().join("new.txt").exists());
    }
    let asked = no.asked.lock().clone();
    assert_eq!(asked.len(), 2, "Read does not ask");
    assert_eq!(asked[0].id, "call-1");
    assert_eq!(asked[0].tool, "Bash");
    assert_eq!(asked[0].input, bash.to_string());
    assert_eq!(asked[0].summary, "Bash: touch ran");

    // A call that cannot work is not worth asking about.
    let yes = Asker::new(true, || {});
    let asking = tools
        .clone()
        .with_permissions(PermissionMode::Ask, Some(yes.clone()));
    err(&asking, "Bash", json!({"command": " "})).await;
    let bad = json!({"file_path": "a.txt", "old_string": "nope", "new_string": "x"});
    err(&asking, "Edit", bad).await;
    assert!(yes.asked.lock().is_empty());
    ok(&asking, "Bash", bash).await;
    assert!(ran(&dir));
}

#[tokio::test]
async fn a_file_that_changes_while_the_human_decides_is_kept() {
    let (dir, tools) = project(&[("a.txt", "one\n")]);
    ok(&tools, "Read", json!({"file_path": "a.txt"})).await;
    let path = dir.path().join("a.txt");
    let asker = Asker::new(true, move || {
        std::fs::write(&path, "one, by the human\n").unwrap()
    });
    let tools = tools.with_permissions(PermissionMode::Ask, Some(asker));
    let edit = json!({"file_path": "a.txt", "old_string": "one", "new_string": "two"});
    let e = err(&tools, "Edit", edit).await;
    assert!(e.contains("changed since"), "{e}");
    assert_eq!(text(&dir, "a.txt"), "one, by the human\n");
}

fn repo() -> (TempDir, CodingTools) {
    let (dir, tools) = project(&[
        (".gitignore", "ignored.go\nout/\n"),
        ("ignored.go", "func Alpha()\n"),
        ("out/gen.go", "func Alpha()\n"),
        (".github/ci.yml", "Alpha: true\n"),
        ("sub/deep/b.go", "one\nfunc Alpha()\nthree\n"),
        ("sub/deep/notes.txt", "Alpha\n"),
        ("sub/deep/regexp.txt", "a(\n"),
    ]);
    let git = std::process::Command::new("git")
        .args(["init", "-q"])
        .arg(dir.path())
        .status();
    assert!(git.unwrap().success());
    std::fs::write(dir.path().join(".git/Alpha.go"), "Alpha").unwrap();
    (dir, tools)
}

#[tokio::test]
async fn grep_searches_as_ripgrep_does() {
    let (dir, tools) = repo();
    let grep = |args: Value| ok(&tools, "Grep", args);
    let b = "sub/deep/b.go:2:func Alpha()";
    assert_eq!(
        grep(json!({"pattern": "Alpha"})).await,
        format!(".github/ci.yml:1:Alpha: true\n{b}\nsub/deep/notes.txt:1:Alpha")
    );
    for args in [
        json!({"pattern": "Alpha", "glob": "*.go"}),
        json!({"pattern": "Alpha", "glob": "**/*.{go,rs}"}),
        json!({"pattern": "Alpha", "glob": "sub/deep/*.go"}),
        json!({"pattern": "Alpha", "type": "go", "path": ""}),
        json!({"pattern": "alpha", "-i": true, "path": "sub", "glob": "deep/*.go"}),
        json!({"pattern": "Alpha", "path": "sub/deep/b.go", "-n": true}),
    ] {
        assert_eq!(grep(args.clone()).await, b, "{args}");
    }
    assert_eq!(grep(json!({"pattern": "alpha"})).await, "No matches.");
    assert_eq!(
        grep(json!({"pattern": "Alpha", "glob": "!deep"})).await,
        ".github/ci.yml:1:Alpha: true"
    );
    assert_eq!(
        grep(json!({"pattern": "Alpha", "path": "sub", "-C": 1})).await,
        format!("sub/deep/b.go-1-one\n{b}\nsub/deep/b.go-3-three\n--\nsub/deep/notes.txt:1:Alpha")
    );
    assert_eq!(
        grep(json!({"pattern": "one.*Alpha", "multiline": true})).await,
        format!("sub/deep/b.go:1:one\n{b}")
    );
    assert_eq!(
        grep(json!({"pattern": "Alpha", "path": "sub", "output_mode": "files_with_matches"})).await,
        "sub/deep/b.go\nsub/deep/notes.txt"
    );
    assert_eq!(
        grep(json!({"pattern": "e$", "output_mode": "count"})).await,
        ".github/ci.yml:1\nsub/deep/b.go:2"
    );
    std::fs::write(dir.path().join("many"), "hit\n".repeat(300)).unwrap();
    let many = grep(json!({"pattern": "hit"})).await;
    assert_eq!(many.lines().filter(|l| l.starts_with("many:")).count(), 200);
    assert!(many.contains("only the first 200 lines"), "{many}");
    for (args, want) in [
        (json!({"pattern": "a("}), "regex parse error"),
        (json!({"pattern": "a", "type": "nope"}), "nope"),
        (json!({"pattern": "a", "output_mode": "x"}), "output_mode"),
        (json!({"pattern": "a", "path": "gone"}), "does not exist"),
        (json!({"pattern": ""}), "pattern is empty"),
    ] {
        let e = err(&tools, "Grep", args).await;
        assert!(e.contains(want), "{e}");
    }
}

#[tokio::test]
async fn glob_finds_files_that_are_not_ignored() {
    let (dir, tools) = repo();
    let glob = |args: Value| ok(&tools, "Glob", args);
    assert_eq!(glob(json!({"pattern": "*.go"})).await, "sub/deep/b.go");
    assert_eq!(glob(json!({"pattern": "**/*.yml"})).await, ".github/ci.yml");
    assert_eq!(
        glob(json!({"pattern": "deep/*.go"})).await,
        "No files matched."
    );
    assert_eq!(
        glob(json!({"pattern": "deep/*.txt", "path": "sub"})).await,
        "sub/deep/notes.txt\nsub/deep/regexp.txt"
    );
    std::fs::create_dir(dir.path().join("many")).unwrap();
    for i in 0..1001 {
        std::fs::write(dir.path().join(format!("many/{i}.x")), "").unwrap();
    }
    let many = glob(json!({"pattern": "*.x"})).await;
    assert!(many.contains("only the first 1000 lines"));
    assert!(
        err(&tools, "Glob", json!({"pattern": "a{"}))
            .await
            .contains("a{")
    );
}

#[tokio::test]
async fn bash_reports_output_and_failure() {
    let (dir, tools) = project(&[]);
    let bash = |command: &str| json!({"command": command});
    assert_eq!(ok(&tools, "Bash", bash("echo hi")).await, "hi");
    assert_eq!(ok(&tools, "Bash", bash("true")).await, "(no output)");
    let pwd = ok(&tools, "Bash", bash("pwd -P")).await;
    assert_eq!(Path::new(&pwd), dir.path().canonicalize().unwrap());
    let path = ok(&tools, "Bash", bash("echo \"$PATH\"")).await;
    let own = std::env::var("PATH").unwrap();
    assert!(path.starts_with(&own), "{path} does not start with {own}");
    assert_eq!(
        err(&tools, "Bash", bash("echo out; echo bad >&2; exit 3")).await,
        "Exit code 3\nout\nstderr:\nbad"
    );
    assert_eq!(
        err(&tools, "Bash", bash("kill -9 $$")).await,
        "Killed by signal 9"
    );
    // Both ends of long output: failures come last.
    let long = ok(&tools, "Bash", bash("seq 1 100000")).await;
    assert!(long.starts_with("1\n2\n") && long.ends_with("\n99999\n100000"));
    assert!(long.contains("<output cut here>") && long.lines().count() <= 501);
    let wide = "head -c 3000000 /dev/zero | tr '\\0' 'x'; echo; echo end";
    let wide = ok(&tools, "Bash", bash(wide)).await;
    assert!(
        wide.len() < 110_000 && wide.ends_with("end"),
        "{}",
        wide.len()
    );
}

#[tokio::test]
async fn bash_does_not_inherit_scrubbed_variables() {
    let (_dir, tools) = project(&[]);
    // Cargo sets it for every test.
    let show = json!({"command": "echo \"[$CARGO_PKG_NAME]\""});
    assert_eq!(
        ok(&tools, "Bash", show.clone()).await,
        "[saddler-coding-tools]"
    );
    let tools = tools.with_env_scrub(vec!["CARGO_PKG_NAME".into()]);
    assert_eq!(ok(&tools, "Bash", show).await, "[]");
}

/// How a call can end before its command does.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Stop {
    Cancel,
    Drop,
    Timeout,
}

#[tokio::test]
async fn stopping_bash_kills_what_it_started() {
    let stopped = |how: Stop| async move {
        let (dir, tools) = project(&[]);
        let cancel = CancellationToken::new();
        let meta = ToolCallMeta {
            call_id: String::new(),
            cancel: cancel.clone(),
        };
        let mut args = json!({"command": "touch up; (sleep 2; touch survived) & sleep 30"});
        if how == Stop::Timeout {
            args["timeout"] = 1.into();
        }
        let started = Instant::now();
        let call = tokio::spawn(async move { tools.call("Bash", &args.to_string(), meta).await });
        while !dir.path().join("up").exists() {
            assert!(started.elapsed() < Duration::from_secs(20), "never started");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let up = Instant::now();
        match how {
            Stop::Cancel => cancel.cancel(),
            Stop::Drop => call.abort(),
            Stop::Timeout => {}
        }
        let out = call.await.map(|out| (out.is_error, out.text)).ok();
        assert_eq!(
            out,
            match how {
                Stop::Cancel => Some((true, "canceled".into())),
                Stop::Drop => None,
                Stop::Timeout => Some((true, "Timed out after 1 seconds".into())),
            }
        );
        assert!(up.elapsed() < Duration::from_secs(5), "{how:?}");
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(!dir.path().join("survived").exists(), "{how:?}");
    };
    tokio::join!(
        stopped(Stop::Cancel),
        stopped(Stop::Drop),
        stopped(Stop::Timeout)
    );
}

/// The login shell is read once per process, so the slow one gets its own.
#[tokio::test]
async fn cancelling_does_not_wait_for_a_slow_login_shell() {
    const NAME: &str = "cancelling_does_not_wait_for_a_slow_login_shell";
    const CHILD: &str = "SADDLER_TEST_SLOW_SHELL";
    let (dir, tools) = project(&[("shell", "#!/bin/sh\n: > \"$0.up\"\nexec sleep 8\n")]);
    let Some(up) = std::env::var_os(CHILD) else {
        let shell = dir.path().join("shell");
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME])
            .env("SHELL", &shell)
            .env(CHILD, dir.path().join("shell.up"))
            .output()
            .await
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        return;
    };
    let cancel = CancellationToken::new();
    let meta = ToolCallMeta {
        call_id: String::new(),
        cancel: cancel.clone(),
    };
    let call = tokio::spawn(async move {
        let args = json!({"command": "true"}).to_string();
        tools.call("Bash", &args, meta).await
    });
    let started = Instant::now();
    while !Path::new(&up).exists() {
        assert!(started.elapsed() < Duration::from_secs(20), "never started");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let canceled = Instant::now();
    cancel.cancel();
    assert_eq!(call.await.unwrap().text, "canceled");
    assert!(canceled.elapsed() < Duration::from_secs(4));
}

#[tokio::test]
async fn bash_does_not_wait_for_a_background_process() {
    let (_dir, tools) = project(&[]);
    ok(&tools, "Bash", json!({"command": "true"})).await;
    let started = Instant::now();
    let out = ok(&tools, "Bash", json!({"command": "echo start; sleep 20 &"})).await;
    assert!(out.starts_with("start\n<a background process"), "{out}");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[cfg(not(feature = "pdf"))]
#[tokio::test]
async fn a_pdf_needs_the_feature() {
    let (_dir, tools) = project(&[("a.pdf", "%PDF-1.4\n")]);
    let e = err(&tools, "Read", json!({"file_path": "a.pdf"})).await;
    assert!(e.contains("is a PDF"), "{e}");
}

/// A PDF of `pages` letter pages, each drawing `content`.
#[cfg(feature = "pdf")]
fn pdf(pages: usize, content: &str) -> String {
    let kids: Vec<String> = (0..pages).map(|i| format!("{} 0 R", 4 + i)).collect();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        format!(
            "<< /Type /Pages /Kids [{}] /Count {pages} >>",
            kids.join(" ")
        ),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
    ];
    objects.extend((0..pages).map(|_| {
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 3 0 R \
         /Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >> >>"
            .to_owned()
    }));
    let mut out = "%PDF-1.4\n".to_owned();
    let mut offsets = Vec::new();
    for (i, o) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.push_str(&format!("{} 0 obj\n{o}\nendobj\n", i + 1));
    }
    let (xref, size) = (out.len(), objects.len() + 1);
    out.push_str(&format!("xref\n0 {size}\n0000000000 65535 f \n"));
    for offset in offsets {
        out.push_str(&format!("{offset:010} 00000 n \n"));
    }
    out.push_str(&format!(
        "trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n"
    ));
    out
}

#[cfg(feature = "pdf")]
#[tokio::test]
async fn read_shows_pdf_pages() {
    use base64::Engine as _;
    let hello = "BT /F1 24 Tf 72 720 Td (Hello world) Tj 0 -30 Td (Line two) Tj ET";
    let (_dir, tools) = project(&[
        ("one.bin", &pdf(1, hello)),
        ("scan.pdf", &pdf(1, "")),
        ("long.pdf", &pdf(12, hello)),
        ("bad.pdf", "%PDF-1.4\nnot a pdf"),
    ]);
    let read = |args: Value| run(&tools, "Read", args);
    let one = read(json!({"file_path": "one.bin"})).await;
    assert_eq!(
        one.text,
        "Pages 1-1 of 1, each also as an image.\n\nPage 1:\nHello world\nLine two\n"
    );
    assert_eq!(one.images[0].mime, "image/png");
    let png = base64::engine::general_purpose::STANDARD
        .decode(&one.images[0].data)
        .unwrap();
    let side = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap());
    let (w, h) = (side(16), side(20));
    assert!(h <= 1568 && w * h <= 1_200_000 && w > 600, "{w}x{h}");

    let scan = read(json!({"file_path": "scan.pdf"})).await;
    assert!(scan.text.contains("Page 1 has no text"), "{}", scan.text);
    assert_eq!(scan.images.len(), 1);

    let part = read(json!({"file_path": "long.pdf", "pages": "11-14"})).await;
    assert!(part.text.starts_with("Pages 11-12 of 12"), "{}", part.text);
    assert!(part.text.contains("\nPage 12:\nHello world\n"));
    assert_eq!(part.images.len(), 2);
    let third = read(json!({"file_path": "long.pdf", "pages": "3"})).await;
    assert!(third.text.starts_with("Pages 3-3 of 12"), "{}", third.text);
    for (args, want) in [
        (json!({"file_path": "long.pdf"}), "has 12 pages"),
        (
            json!({"file_path": "long.pdf", "pages": "1-21"}),
            "at most 20",
        ),
        (
            json!({"file_path": "long.pdf", "pages": "13"}),
            "past the end",
        ),
        (
            json!({"file_path": "long.pdf", "pages": "2-1"}),
            "not a page",
        ),
        (json!({"file_path": "bad.pdf"}), "not readable"),
    ] {
        let e = err(&tools, "Read", args).await;
        assert!(e.contains(want), "{e}");
    }
}
