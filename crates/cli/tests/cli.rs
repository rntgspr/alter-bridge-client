//! CLI subprocess tests: the built binary, a private short home and a fake daemon socket.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

/// Distinguishes homes created by one test process.
static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Private temporary home under `/tmp`, short enough for a Unix socket path; removed on drop.
struct Home(PathBuf);

impl Home {
    /// Creates the home and its private state directory.
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let path = PathBuf::from(format!(
            "/tmp/abgc-{}-{}-{nanos:x}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(path.join(".local/state/alter-bridge"))
            .unwrap();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(path.join(".config"))
            .unwrap();

        Self(path)
    }

    /// Returns the daemon socket path inside this home.
    fn socket(&self) -> PathBuf {
        self.0.join(".local/state/alter-bridge/daemon.sock")
    }
}

impl Drop for Home {
    /// Removes the temporary home.
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Answers one local command; `None` closes the connection without an answer.
type Script = Arc<dyn Fn(&Value) -> Option<Value> + Send + Sync>;

/// Fake daemon: answers each local request line through a script and records every command.
struct Daemon {
    commands: Arc<Mutex<Vec<Value>>>,
}

impl Daemon {
    /// Binds the fake daemon socket in `home` and serves connections on a background thread.
    fn start(home: &Home, script: Script) -> Self {
        let listener = UnixListener::bind(home.socket()).unwrap();
        let commands = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&commands);

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut line = String::new();
                if BufReader::new(&stream).read_line(&mut line).is_err() {
                    continue;
                }
                let request: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["version"], 1);
                seen.lock().unwrap().push(request["command"].clone());

                if let Some(outcome) = script(&request["command"]) {
                    let mut response = outcome;
                    response["id"] = request["id"].clone();
                    let _ = writeln!(stream, "{response}");
                }
            }
        });

        Self { commands }
    }

    /// Returns the ops received so far, in order.
    fn ops(&self) -> Vec<String> {
        self.commands
            .lock()
            .unwrap()
            .iter()
            .map(|command| command["op"].as_str().unwrap_or("").to_string())
            .collect()
    }

    /// Returns every received command with the given op.
    fn with_op(&self, op: &str) -> Vec<Value> {
        self.commands
            .lock()
            .unwrap()
            .iter()
            .filter(|command| command["op"] == op)
            .cloned()
            .collect()
    }
}

/// Owned bindings of this device.
fn sessions() -> Value {
    json!({"ok": {"sessions": [
        {"id": "chat-a", "name": "alpha"},
        {"id": "chat-c", "name": "gamma"},
    ]}})
}

/// Shared directory across devices.
fn directory() -> Value {
    json!({"ok": {"sessions": [
        {"binding": {"id": "chat-a", "name": "alpha"}, "device_id": "mac", "connected": true, "active": true, "held": false},
        {"binding": {"id": "chat-b", "name": "beta"}, "device_id": "other", "connected": true, "active": false, "held": false},
    ]}})
}

/// One unread page with its consumption boundary.
fn page() -> Value {
    json!({"ok": {
        "messages": [{"room": "r1", "position": 3, "author": {"id": "chat-b", "name": "beta"}, "content": "hello"}],
        "ack": [{"room": "r1", "position": 3}],
        "more": false,
    }})
}

/// Default answers for reads; `send` and `commit` succeed.
fn standard(command: &Value) -> Option<Value> {
    Some(match command["op"].as_str().unwrap() {
        "sessions" => sessions(),
        "directory" => directory(),
        "fetch" => page(),
        "commit" => json!({"ok": {"ack": command["ack"]}}),
        "send" => json!({"ok": {
            "message_id": command["message_id"], "room": "r1", "position": 4,
            "ts": "2026-12-04T00:00:00Z", "duplicate": false,
        }}),
        "hold" | "release" => {
            json!({"ok": {"actor": command["actor"], "held": command["op"] == "hold"}})
        }
        op => panic!("unexpected op {op}"),
    })
}

/// Runs the binary with `HOME` set and optional stdin.
fn run(home: &Home, args: &[&str], stdin: Option<&str>) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_alter-bridge"))
        .args(args)
        .env("HOME", &home.0)
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    if let Some(text) = stdin {
        input.write_all(text.as_bytes()).unwrap();
    }
    drop(input);

    child.wait_with_output().unwrap()
}

/// Returns stdout lines as JSON values.
fn json_lines(output: &Output) -> Vec<Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|_| panic!("not JSON: {line}")))
        .collect()
}

/// Returns stderr as text.
fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn stopped_daemon_is_bounded_and_local_commands_still_work() {
    let home = Home::new();

    for args in [
        &["send", "beta", "hi", "--actor", "alpha"][..],
        &["inbox", "--actor", "alpha"],
        &["peek", "--actor", "alpha"],
        &["who"],
        &["hold", "alpha"],
    ] {
        let started = Instant::now();
        let output = run(&home, args, None);
        assert_eq!(
            output.status.code(),
            Some(3),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(stderr(&output).contains("daemon_unavailable"), "{args:?}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{args:?} not bounded"
        );
    }
    assert!(!home.socket().exists(), "the CLI must not start a daemon");

    assert_eq!(run(&home, &["--version"], None).status.code(), Some(0));
    assert_eq!(run(&home, &["help"], None).status.code(), Some(0));
    let shown = run(&home, &["config", "show"], None);
    assert_eq!(shown.status.code(), Some(0), "{}", stderr(&shown));
    assert_eq!(json_lines(&shown)[0]["enrolled"], false);
}

#[test]
fn send_resolves_actor_and_recipient_and_prints_message_id_first() {
    let home = Home::new();
    let daemon = Daemon::start(&home, Arc::new(standard));

    let output = run(
        &home,
        &["send", "beta", "hello there", "--actor", "alpha"],
        None,
    );

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let lines = json_lines(&output);
    let id = lines[0]["message_id"].as_str().unwrap().to_string();
    assert_eq!(id.len(), 36);
    assert_eq!(lines[1]["message_id"], id.as_str());
    assert_eq!(lines[1]["position"], 4);
    let sent = daemon.with_op("send");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["actor"]["id"], "chat-a");
    assert_eq!(sent[0]["to"]["id"], "chat-b");
    assert_eq!(sent[0]["body"], "hello there");
    assert_eq!(sent[0]["message_id"], id.as_str());
}

#[test]
fn send_reads_the_body_from_stdin_with_an_explicit_message_id() {
    let home = Home::new();
    let daemon = Daemon::start(&home, Arc::new(standard));

    let output = run(
        &home,
        &["send", "chat-b", "--actor", "chat-a", "--message-id", "m-1"],
        Some("line one\nline two\n"),
    );

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(json_lines(&output)[0]["message_id"], "m-1");
    let sent = daemon.with_op("send");
    assert_eq!(sent[0]["body"], "line one\nline two\n");
    assert_eq!(sent[0]["message_id"], "m-1");
}

#[test]
fn send_rejects_an_empty_body_and_an_unowned_actor() {
    let home = Home::new();
    let daemon = Daemon::start(&home, Arc::new(standard));

    let empty = run(&home, &["send", "beta", "--actor", "alpha"], Some(""));
    assert_eq!(empty.status.code(), Some(2));

    let foreign = run(&home, &["send", "beta", "hi", "--actor", "beta"], None);
    assert_eq!(foreign.status.code(), Some(1), "{}", stderr(&foreign));
    assert!(daemon.with_op("send").is_empty());
}

#[test]
fn send_retries_a_lost_outcome_once_with_the_same_id() {
    let home = Home::new();
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&attempts);
    let daemon = Daemon::start(
        &home,
        Arc::new(move |command: &Value| {
            if command["op"] == "send" && counter.fetch_add(1, Ordering::SeqCst) == 0 {
                return Some(json!({"error": {"code": "unknown_outcome", "message": "lost"}}));
            }
            standard(command)
        }),
    );

    let output = run(&home, &["send", "beta", "hi", "--actor", "alpha"], None);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let sent = daemon.with_op("send");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], sent[1]);
}

#[test]
fn send_reports_unknown_outcome_without_claiming_failure() {
    let home = Home::new();
    let daemon = Daemon::start(
        &home,
        Arc::new(|command: &Value| {
            if command["op"] == "send" {
                return None;
            }
            standard(command)
        }),
    );

    let output = run(
        &home,
        &[
            "send",
            "beta",
            "hi",
            "--actor",
            "alpha",
            "--message-id",
            "m-9",
        ],
        None,
    );

    assert_eq!(output.status.code(), Some(4), "{}", stderr(&output));
    assert_eq!(json_lines(&output)[0]["message_id"], "m-9");
    assert!(stderr(&output).contains("unknown_outcome"));
    assert!(stderr(&output).contains("--message-id m-9"));
    assert_eq!(daemon.with_op("send").len(), 2);
}

#[test]
fn send_conflict_is_a_definite_refusal() {
    let home = Home::new();
    Daemon::start(
        &home,
        Arc::new(|command: &Value| {
            if command["op"] == "send" {
                return Some(
                    json!({"error": {"code": "idempotency_conflict", "message": "changed"}}),
                );
            }
            standard(command)
        }),
    );

    let output = run(
        &home,
        &[
            "send",
            "beta",
            "hi",
            "--actor",
            "alpha",
            "--message-id",
            "m-2",
        ],
        None,
    );

    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("idempotency_conflict"));
}

#[test]
fn inbox_prints_the_page_then_commits_its_boundary() {
    let home = Home::new();
    let daemon = Daemon::start(&home, Arc::new(standard));

    let output = run(&home, &["inbox", "--actor", "alpha"], None);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let lines = json_lines(&output);
    assert_eq!(lines[0]["messages"][0]["content"], "hello");
    assert_eq!(lines[0]["consumed"], true);
    assert_eq!(daemon.ops(), ["sessions", "fetch", "commit"]);
    let commit = &daemon.with_op("commit")[0];
    assert_eq!(commit["actor"]["id"], "chat-a");
    assert_eq!(commit["ack"], json!([{"room": "r1", "position": 3}]));
}

#[test]
fn inbox_retries_a_lost_commit_with_the_same_boundary() {
    let home = Home::new();
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&attempts);
    let daemon = Daemon::start(
        &home,
        Arc::new(move |command: &Value| {
            if command["op"] == "commit" && counter.fetch_add(1, Ordering::SeqCst) == 0 {
                return None;
            }
            standard(command)
        }),
    );

    let output = run(&home, &["inbox", "--actor", "alpha"], None);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let commits = daemon.with_op("commit");
    assert_eq!(commits.len(), 2);
    assert_eq!(commits[0], commits[1]);
}

#[test]
fn inbox_reports_an_unknown_commit_after_printing_the_page() {
    let home = Home::new();
    Daemon::start(
        &home,
        Arc::new(|command: &Value| {
            if command["op"] == "commit" {
                return None;
            }
            standard(command)
        }),
    );

    let output = run(&home, &["inbox", "--actor", "alpha"], None);

    assert_eq!(output.status.code(), Some(4));
    assert_eq!(json_lines(&output)[0]["messages"][0]["content"], "hello");
    assert!(stderr(&output).contains("reappear"));
}

#[test]
fn inbox_does_not_commit_when_stdout_fails() {
    let home = Home::new();
    let daemon = Daemon::start(&home, Arc::new(standard));

    let mut child = Command::new(env!("CARGO_BIN_EXE_alter-bridge"))
        .args(["inbox", "--actor", "alpha"])
        .env("HOME", &home.0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let output = child.wait_with_output().unwrap();

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(daemon.with_op("fetch").len() == 1);
    assert!(daemon.with_op("commit").is_empty());
}

#[test]
fn peek_and_foreign_reads_never_commit() {
    let home = Home::new();
    let daemon = Daemon::start(&home, Arc::new(standard));

    let peek = run(&home, &["peek", "--actor", "alpha"], None);
    assert_eq!(peek.status.code(), Some(0), "{}", stderr(&peek));
    assert_eq!(json_lines(&peek)[0]["consumed"], false);

    let foreign = run(&home, &["inbox", "--actor", "gamma", "--foreign"], None);
    assert_eq!(foreign.status.code(), Some(0), "{}", stderr(&foreign));
    assert_eq!(json_lines(&foreign)[0]["consumed"], false);

    assert!(daemon.with_op("commit").is_empty());
    let fetched = daemon.with_op("fetch");
    assert_eq!(fetched[0]["actor"]["id"], "chat-a");
    assert_eq!(fetched[1]["actor"]["id"], "chat-c");
}

#[test]
fn who_and_hold_use_the_daemon() {
    let home = Home::new();
    let daemon = Daemon::start(&home, Arc::new(standard));

    let who = run(&home, &["who"], None);
    assert_eq!(who.status.code(), Some(0), "{}", stderr(&who));
    assert!(String::from_utf8_lossy(&who.stdout).contains("chat-b"));

    let hold = run(&home, &["hold", "alpha"], None);
    assert_eq!(hold.status.code(), Some(0), "{}", stderr(&hold));
    assert_eq!(daemon.with_op("hold")[0]["actor"]["id"], "chat-a");

    let refused = run(&home, &["hold", "beta"], None);
    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(daemon.with_op("hold").len(), 1);
}

#[test]
fn compiled_cli_sources_have_no_direct_broker_client() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let main = std::fs::read_to_string(source.join("main.rs")).unwrap();
    assert!(!main.contains("mod api;"));
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(&source).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            paths.extend(
                std::fs::read_dir(&path)
                    .unwrap()
                    .map(|entry| entry.unwrap().path()),
            );
            paths.push(path.with_extension("rs"));
        } else {
            paths.push(path);
        }
    }
    for path in paths.into_iter().filter(|path| path.is_file()) {
        let module = path
            .strip_prefix(&source)
            .unwrap()
            .components()
            .next()
            .unwrap();
        let stem = Path::new(module.as_os_str())
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let compiled = stem == "main" || main.contains(&format!("mod {stem};"));
        if !compiled || stem.ends_with("_tests") {
            continue;
        }
        let text = std::fs::read_to_string(&path)
            .unwrap()
            .replace("/device/ws", "");
        assert!(!text.contains("api::Client"), "{}", path.display());
        assert!(!text.contains("/device/"), "{}", path.display());
        assert!(!text.contains("/healthz"), "{}", path.display());
    }
}

/// Full native session ID used by the hook tests.
const CHAT: &str = "0a1b2c3d-0000-4000-8000-00000000abcd";

/// Runs `hook claude` with one lifecycle payload and returns the model-visible context.
fn hook_context(home: &Home, event: &str, prompt: &str) -> String {
    let payload =
        json!({"session_id": CHAT, "hook_event_name": event, "prompt": prompt}).to_string();
    let args: &[&str] = if event == "SessionStart" {
        &["hook", "claude", "--register-only"]
    } else {
        &["hook", "claude"]
    };
    let output = run(home, args, Some(&payload));
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let lines = json_lines(&output);

    lines[0]["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Fake daemon answers for a participating hook chat with one pending notice of the given kind.
fn hook_daemon(kind: &'static str) -> Script {
    Arc::new(move |command: &Value| {
        Some(match command["op"].as_str().unwrap() {
            "sessions" => json!({"ok": {"sessions": [{"id": CHAT, "name": "alpha"}]}}),
            "inbox_check" => {
                let mut ping = json!({
                    "notice_kind": kind, "notification_id": "n1", "to": {"id": CHAT},
                    "author": {"id": "chat-b", "name": "beta"}, "message_id": "m-1",
                    "message_type": "message", "room": "r1", "position": 3, "replay": false,
                });
                if matches!(kind, "read" | "delivered") {
                    ping["notice_kind"] = json!("receipt");
                    ping["receipt"] = json!({
                        "recipient": {"id": "chat-b"}, "sent_at": "t0", "delivered_at": "t1",
                    });
                    if kind == "read" {
                        ping["receipt"]["read_at"] = json!("t2");
                    }
                }
                json!({"ok": {"ping": ping}})
            }
            op => panic!("hook must not issue {op}"),
        })
    })
}

#[test]
fn hook_context_names_the_actor_and_cli_commands() {
    let home = Home::new();
    let context = hook_context(&home, "SessionStart", "");

    assert!(context.contains(&format!("--actor {CHAT}")), "{context}");
    for command in [
        "alter-bridge inbox --actor",
        "alter-bridge peek --actor",
        "alter-bridge send",
    ] {
        assert!(context.contains(command), "{command}: {context}");
    }
    assert!(!context.contains("MCP"), "{context}");
}

#[test]
fn hook_notices_point_to_cli_inbox_without_mcp() {
    let home = Home::new();
    let _daemon = Daemon::start(&home, hook_daemon("message"));
    let context = hook_context(&home, "UserPromptSubmit", "hi");
    assert!(context.contains("msgid m-1"), "{context}");
    assert!(
        context.contains(&format!("alter-bridge inbox --actor {CHAT}")),
        "{context}"
    );
    assert!(!context.contains("MCP"), "{context}");
    drop(home);

    for state in ["read", "delivered"] {
        let home = Home::new();
        let _daemon = Daemon::start(&home, hook_daemon(state));
        let context = hook_context(&home, "UserPromptSubmit", "hi");
        let receipt = format!("alter-bridge: {state} receipt for m-1. No action needed.");
        assert_eq!(context.lines().last(), Some(receipt.as_str()));
        assert!(!context.contains("MCP"), "{context}");
    }
}

#[test]
fn hook_prose_and_repeated_invocations_never_mutate() {
    let home = Home::new();
    let daemon = Daemon::start(&home, hook_daemon("message"));

    for prompt in [
        "send \"hi\" to #beta",
        "abg-connect-context",
        "/abg-hold-context",
        "```abg-send\nto: beta\nbody: hi\n```",
    ] {
        hook_context(&home, "UserPromptSubmit", prompt);
        hook_context(&home, "UserPromptSubmit", prompt);
    }

    let ops = daemon.ops();
    assert!(!ops.is_empty());
    assert!(
        ops.iter().all(|op| op == "sessions" || op == "inbox_check"),
        "{ops:?}"
    );
}

#[test]
fn shipped_instructions_and_assets_have_no_mcp_dependency() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut paths = vec![
        root.join("native-assets/claude-hooks.json"),
        root.join("native-assets/codex-hooks.json"),
    ];
    for entry in std::fs::read_dir(root.join("skills")).unwrap() {
        paths.push(entry.unwrap().path().join("SKILL.md"));
    }

    for path in paths {
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("MCP"), "{}", path.display());
        assert!(!text.contains("mcp headers"), "{}", path.display());
    }
}

#[test]
fn doctor_reports_hooks_daemon_socket_and_legacy_entry_without_mcp_findings() {
    let home = Home::new();
    std::fs::write(
        home.0.join(".claude.json"),
        r#"{"mcpServers":{"alter-bridge":{"type":"http","url":"https://b.example/mcp","headersHelper":"x"}}}"#,
    )
    .unwrap();

    let output = run(&home, &["doctor"], None);
    let text = String::from_utf8_lossy(&output.stdout);

    assert!(text.contains("claude hooks:"), "{text}");
    assert!(text.contains("daemon socket:"), "{text}");
    assert!(text.contains("claude legacy MCP entry: present"), "{text}");
    assert!(!text.contains("MCP tools"), "{text}");
    assert!(!text.contains("claude MCP:"), "{text}");
    assert!(!text.contains("runtime MCP"), "{text}");
}

#[test]
fn removed_mcp_command_is_unknown() {
    let home = Home::new();

    let output = run(
        &home,
        &["mcp", "headers", "--url", "https://b.example"],
        None,
    );

    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("unknown command"));
}
