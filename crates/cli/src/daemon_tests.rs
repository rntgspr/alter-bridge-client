//! Daemon transport tests: a temporary home, the real Unix socket and a fake broker WebSocket.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use alter_bridge_protocol::{
    AdmissionMode, ClientFrame, Command, ErrorCode, Identity, LocalCommand, Outcome,
    PROTOCOL_VERSION, Ping, ServerFrame, limits,
};
use serde_json::{Value, json};
use tungstenite::Message;

use crate::{config, daemon, ipc};

/// Device bearer issued by the fake broker.
const TOKEN: &str = "abababababababababababababababababababababababababababababababab";

/// Disconnect key issued by the fake broker.
const KEY: &str = "12345678-1234-4123-8123-123456789abc";

/// Private temporary home, removed on drop.
struct Home(PathBuf);

impl Home {
    /// Creates a short private directory under `/tmp`, short enough for a Unix socket path.
    fn new() -> Self {
        let suffix = config::random_bytes::<6>()
            .unwrap()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let path = PathBuf::from(format!("/tmp/abg-{suffix}"));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();

        Self(path)
    }

    /// Returns the home path.
    fn path(&self) -> &Path {
        &self.0
    }

    /// Saves preferences with a broker URL and, optionally, device credentials.
    fn save(&self, url: &str, enrolled: bool) {
        let mut transaction = config::Transaction::open(self.path()).unwrap();
        transaction.file.url = Some(url.into());
        transaction.file.device_id = Some("mac".into());
        if enrolled {
            transaction.file.token = Some(TOKEN.into());
            transaction.file.disconnect_key = Some(KEY.into());
        }
        assert!(transaction.save().is_ok());
    }
}

impl Drop for Home {
    /// Removes the temporary home.
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// One in-process daemon bound to a temporary home.
struct Running {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<(), String>>>,
}

impl Running {
    /// Starts the daemon and waits until its socket accepts connections.
    fn start(home: &Path) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let home_path = home.to_path_buf();
        let flag = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            daemon::run_until(&home_path, &flag).map_err(crate::Exit::text)
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while UnixStream::connect(ipc::socket_path(home)).is_err() {
            assert!(Instant::now() < deadline, "daemon socket did not open");
            std::thread::sleep(Duration::from_millis(10));
        }

        Self {
            stop,
            thread: Some(thread),
        }
    }

    /// Stops the daemon and returns its result.
    fn stop(mut self) -> Result<(), String> {
        self.stop.store(true, Ordering::Release);
        self.thread.take().unwrap().join().unwrap()
    }
}

impl Drop for Running {
    /// Stops a daemon that a test did not stop explicitly.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What the fake broker does after one client frame or idle tick.
enum Act {
    Send(ServerFrame),
    Close,
}

/// Per-connection view handed to the fake broker script.
struct Conn {
    device: bool,
    held: Vec<(String, Command)>,
}

/// Script that answers client frames; `None` is an idle tick.
type Script = Arc<dyn Fn(&mut Conn, Option<ClientFrame>) -> Vec<Act> + Send + Sync>;

/// Minimal broker: `hello`/`welcome`, then a script answers every frame.
struct Broker {
    url: String,
    bearers: Arc<Mutex<Vec<Option<String>>>>,
}

impl Broker {
    /// Starts the fake broker on a loopback port.
    fn start(script: Script) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let bearers = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&bearers);

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let script = Arc::clone(&script);
                let seen = Arc::clone(&seen);
                std::thread::spawn(move || serve_fake(stream, script, seen));
            }
        });

        Self { url, bearers }
    }

    /// Returns the bearer of every accepted connection, in order.
    fn bearers(&self) -> Vec<Option<String>> {
        self.bearers.lock().unwrap().clone()
    }
}

/// Serves one fake broker connection.
fn serve_fake(stream: std::net::TcpStream, script: Script, seen: Arc<Mutex<Vec<Option<String>>>>) {
    let mut bearer = None;
    let callback = |request: &tungstenite::handshake::server::Request,
                    response: tungstenite::handshake::server::Response| {
        bearer = request
            .headers()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .map(str::to_string);
        Ok(response)
    };
    let Ok(mut socket) = tungstenite::accept_hdr(stream, callback) else {
        return;
    };
    seen.lock().unwrap().push(bearer.clone());

    let Ok(Message::Text(hello)) = socket.read() else {
        return;
    };
    assert!(matches!(
        serde_json::from_str::<ClientFrame>(&hello),
        Ok(ClientFrame::Hello {
            version: PROTOCOL_VERSION
        })
    ));
    let mode = if bearer.is_some() {
        AdmissionMode::Device
    } else {
        AdmissionMode::Bootstrap
    };
    let welcome = ServerFrame::Welcome {
        version: PROTOCOL_VERSION,
        mode,
    };
    if socket
        .send(Message::text(serde_json::to_string(&welcome).unwrap()))
        .is_err()
    {
        return;
    }

    socket
        .get_mut()
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let mut conn = Conn {
        device: bearer.is_some(),
        held: Vec::new(),
    };
    loop {
        let frame = match socket.read() {
            Ok(Message::Text(text)) => Some(serde_json::from_str::<ClientFrame>(&text).unwrap()),
            Ok(_) => continue,
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                None
            }
            Err(_) => return,
        };

        for act in script(&mut conn, frame) {
            match act {
                Act::Send(frame) => {
                    let text = serde_json::to_string(&frame).unwrap();
                    if socket.send(Message::text(text)).is_err() {
                        return;
                    }
                }
                Act::Close => {
                    let _ = socket.close(None);
                    let _ = socket.flush();
                    return;
                }
            }
        }
    }
}

/// Builds a successful response frame.
fn ok(id: &str, value: Value) -> Act {
    Act::Send(ServerFrame::Response {
        id: id.into(),
        outcome: Outcome::Ok(value),
    })
}

/// Echo script: answers every request with its operation and fetch actor.
fn echo(_: &mut Conn, frame: Option<ClientFrame>) -> Vec<Act> {
    match frame {
        Some(ClientFrame::Request { id, command }) => vec![ok(&id, describe(&command))],
        _ => Vec::new(),
    }
}

/// Describes a command for echo answers.
fn describe(command: &Command) -> Value {
    match command {
        Command::Fetch { actor, .. } => json!({"echo": actor.id}),
        Command::Sessions {} => json!({"sessions": []}),
        other => json!({"op": serde_json::to_value(other).unwrap()["op"]}),
    }
}

/// Builds a fetch command for a unique actor.
fn fetch(actor: &str) -> LocalCommand {
    LocalCommand::Broker(Command::Fetch {
        actor: Identity { id: actor.into() },
        limit: None,
    })
}

/// Builds a send command, a mutation.
fn send(message_id: &str) -> LocalCommand {
    LocalCommand::Broker(Command::Send(alter_bridge_protocol::SendRequest {
        actor: Identity { id: "a".into() },
        to: Identity { id: "b".into() },
        message_id: message_id.into(),
        message_type: Default::default(),
        thread: None,
        in_reply_to: None,
        body: "x".into(),
    }))
}

/// Waits until the daemon reports a connected device link.
fn wait_connected(home: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let state = ipc::call(home, LocalCommand::DaemonStatus {}).unwrap();
        if state["state"] == "connected" {
            return;
        }
        assert!(Instant::now() < deadline, "device link did not connect");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Returns the error code of a failed call.
fn code(result: Result<Value, alter_bridge_protocol::ErrorDetail>) -> ErrorCode {
    result.expect_err("call must fail").code
}

/// Checks private socket modes and local service before any configuration exists.
#[test]
fn socket_is_private_and_bootstrap_answers_without_config() {
    let home = Home::new();
    let daemon = Running::start(home.path());

    let socket = ipc::socket_path(home.path());
    let metadata = std::fs::symlink_metadata(&socket).unwrap();
    assert!(metadata.file_type().is_socket());
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    let parent = std::fs::metadata(socket.parent().unwrap()).unwrap();
    assert_eq!(parent.permissions().mode() & 0o777, 0o700);

    let state = ipc::call(home.path(), LocalCommand::DaemonStatus {}).unwrap();
    assert_eq!(state["state"], "unconfigured");
    assert_eq!(
        code(ipc::call(
            home.path(),
            LocalCommand::Broker(Command::Directory {})
        )),
        ErrorCode::Unauthenticated
    );
    assert_eq!(
        code(ipc::call(home.path(), send("m-1"))),
        ErrorCode::Unauthenticated
    );
    assert_eq!(
        code(ipc::call(
            home.path(),
            LocalCommand::Broker(Command::Health {})
        )),
        ErrorCode::Unavailable
    );

    let broker = Broker::start(Arc::new(echo));
    home.save(&broker.url, false);
    let health = ipc::call(home.path(), LocalCommand::Broker(Command::Health {})).unwrap();
    assert_eq!(health["op"], "health");
    assert_eq!(broker.bearers(), vec![None]);

    daemon.stop().unwrap();
}

/// Checks enrollment over bootstrap, atomic save, then authenticated use on the device link.
#[test]
fn enrollment_saves_credentials_before_device_use() {
    let home = Home::new();
    let script: Script = Arc::new(|conn, frame| match frame {
        Some(ClientFrame::Request { id, command }) if !conn.device => match command {
            Command::Enroll { device_id, .. } => vec![ok(
                &id,
                json!({"device_id": device_id, "generation": 1, "token": TOKEN, "disconnect_key": KEY}),
            )],
            _ => vec![Act::Close],
        },
        other => echo(conn, other),
    });
    let broker = Broker::start(script);
    let daemon = Running::start(home.path());

    let enroll = LocalCommand::Enroll {
        server_url: broker.url.clone(),
        code: "abc123".into(),
        device_id: "mac".into(),
    };
    let result = ipc::call(home.path(), enroll.clone()).unwrap();
    assert_eq!(result["device_id"], "mac");
    assert!(result.get("token").is_none());
    assert!(result.get("disconnect_key").is_none());

    let saved = config::load(home.path()).unwrap();
    assert_eq!(saved.token, TOKEN);
    assert_eq!(saved.url, broker.url);

    wait_connected(home.path());
    let status = ipc::call(home.path(), LocalCommand::Broker(Command::Status {})).unwrap();
    assert_eq!(status["op"], "status");
    let bearers = broker.bearers();
    assert_eq!(bearers[0], None);
    assert!(
        bearers[1..]
            .iter()
            .all(|bearer| bearer.as_deref() == Some(TOKEN))
    );

    assert_eq!(
        code(ipc::call(home.path(), enroll)),
        ErrorCode::DeviceExists
    );

    daemon.stop().unwrap();
}

/// Checks that concurrent clients each get their own answer while the broker answers out of order.
#[test]
fn concurrent_local_clients_are_correlated() {
    let home = Home::new();
    let script: Script = Arc::new(|conn, frame| match frame {
        Some(ClientFrame::Request { id, command }) => {
            conn.held.push((id, command));
            Vec::new()
        }
        Some(_) => Vec::new(),
        None => conn
            .held
            .drain(..)
            .rev()
            .map(|(id, command)| ok(&id, describe(&command)))
            .collect(),
    });
    let broker = Broker::start(script);
    home.save(&broker.url, true);
    let daemon = Running::start(home.path());
    wait_connected(home.path());

    let workers: Vec<_> = (0..8)
        .map(|worker| {
            let home = home.path().to_path_buf();
            std::thread::spawn(move || {
                for round in 0..8 {
                    let actor = format!("w{worker}-r{round}");
                    let reply = ipc::call(&home, fetch(&actor)).unwrap();
                    assert_eq!(reply["echo"], actor);
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }

    let mut stream = UnixStream::connect(ipc::socket_path(home.path())).unwrap();
    for index in 0..limits::PENDING_REQUESTS {
        let request = json!({"version": 1, "id": format!("p-{index}"), "command": {"op": "fetch", "actor": {"id": format!("x{index}")}}});
        writeln!(stream, "{request}").unwrap();
    }
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    let mut answers = HashMap::new();
    let mut reader = BufReader::new(stream);
    for _ in 0..limits::PENDING_REQUESTS {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let value: Value = serde_json::from_str(&line).unwrap();
        answers.insert(
            value["id"].as_str().unwrap().to_string(),
            value["ok"]["echo"].as_str().unwrap().to_string(),
        );
    }
    for index in 0..limits::PENDING_REQUESTS {
        assert_eq!(answers[&format!("p-{index}")], format!("x{index}"));
    }

    daemon.stop().unwrap();
}

/// Checks the local pending bound, oversize frames and malformed requests.
#[test]
fn local_bounds_refuse_without_blocking() {
    let home = Home::new();
    let release = Arc::new(AtomicBool::new(false));
    let gate = Arc::clone(&release);
    let script: Script = Arc::new(move |conn, frame| match frame {
        Some(ClientFrame::Request { id, command }) if matches!(command, Command::Fetch { .. }) => {
            conn.held.push((id, command));
            Vec::new()
        }
        Some(other) => echo(conn, Some(other)),
        None if gate.load(Ordering::Acquire) => conn
            .held
            .drain(..)
            .map(|(id, command)| ok(&id, describe(&command)))
            .collect(),
        None => Vec::new(),
    });
    let broker = Broker::start(script);
    home.save(&broker.url, true);
    let daemon = Running::start(home.path());
    wait_connected(home.path());

    let stream = UnixStream::connect(ipc::socket_path(home.path())).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    let mut writer = stream.try_clone().unwrap();
    for index in 0..=limits::PENDING_REQUESTS {
        let request = json!({"version": 1, "id": format!("q-{index}"), "command": {"op": "fetch", "actor": {"id": "a"}}});
        writeln!(writer, "{request}").unwrap();
    }
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let mut answers = HashMap::new();
    let last = format!("q-{}", limits::PENDING_REQUESTS);
    while !answers.contains_key(&last) {
        line.clear();
        reader.read_line(&mut line).unwrap();
        let value: Value = serde_json::from_str(&line).unwrap();
        answers.insert(value["id"].as_str().unwrap().to_string(), value);
    }
    assert_eq!(answers[&last]["error"]["code"], "rate_limited");

    release.store(true, Ordering::Release);
    while answers.len() <= limits::PENDING_REQUESTS {
        line.clear();
        reader.read_line(&mut line).unwrap();
        let value: Value = serde_json::from_str(&line).unwrap();
        answers.insert(value["id"].as_str().unwrap().to_string(), value);
    }
    let limited = answers
        .values()
        .filter(|value| value["error"]["code"] == "rate_limited")
        .count();
    assert!(limited <= 2, "only the bounds may refuse: {limited}");

    let mut malformed = UnixStream::connect(ipc::socket_path(home.path())).unwrap();
    writeln!(
        malformed,
        r#"{{"version": 1, "id": "m-1", "command": {{"op": "nope"}}}}"#
    )
    .unwrap();
    writeln!(
        malformed,
        r#"{{"version": 9, "id": "m-2", "command": {{"op": "daemon_status"}}}}"#
    )
    .unwrap();
    let mut reader = BufReader::new(malformed);
    for (id, expected) in [("m-1", "invalid_request"), ("m-2", "unsupported_version")] {
        line.clear();
        reader.read_line(&mut line).unwrap();
        let value: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["id"], id);
        assert_eq!(value["error"]["code"], expected);
    }

    let mut oversize = UnixStream::connect(ipc::socket_path(home.path())).unwrap();
    oversize
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    let chunk = vec![b'x'; 1 << 20];
    let mut written = 0;
    while written <= limits::IPC_FRAME_BYTES {
        if oversize.write_all(&chunk).is_err() {
            break;
        }
        written += chunk.len();
    }
    let mut rest = Vec::new();
    let read = std::io::Read::read_to_end(&mut oversize, &mut rest);
    assert!(
        read.is_err() || rest.is_empty(),
        "oversize line must close the connection"
    );

    assert!(ipc::call(home.path(), LocalCommand::DaemonStatus {}).is_ok());
    daemon.stop().unwrap();
}

/// Checks that a lost connection never reports a definite failure and drops stale responses.
#[test]
fn disconnect_mid_request_is_unknown_and_stale_responses_are_dropped() {
    let home = Home::new();
    let old_ids = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = Arc::clone(&old_ids);
    let script: Script = Arc::new(move |conn, frame| match frame {
        Some(ClientFrame::Request { id, command }) if conn.device => match &command {
            Command::Send(_) | Command::Directory {} => {
                seen.lock().unwrap().push(id);
                conn.held.push((String::new(), command));
                if conn.held.len() == 2 {
                    vec![Act::Close]
                } else {
                    Vec::new()
                }
            }
            Command::Fetch { .. } => {
                let mut acts: Vec<Act> = seen
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|old| ok(old, json!({"echo": "stale"})))
                    .collect();
                acts.push(ok(&id, describe(&command)));
                acts
            }
            _ => vec![ok(&id, describe(&command))],
        },
        _ => Vec::new(),
    });
    let broker = Broker::start(script);
    home.save(&broker.url, true);
    let daemon = Running::start(home.path());
    wait_connected(home.path());

    let mutation = {
        let home = home.path().to_path_buf();
        std::thread::spawn(move || ipc::call(&home, send("m-lost")))
    };
    std::thread::sleep(Duration::from_millis(200));
    let read = ipc::call(home.path(), LocalCommand::Broker(Command::Directory {}));
    assert_eq!(code(mutation.join().unwrap()), ErrorCode::UnknownOutcome);
    assert_eq!(code(read), ErrorCode::Unavailable);

    wait_connected(home.path());
    let fresh = ipc::call(home.path(), fetch("fresh")).unwrap();
    assert_eq!(fresh["echo"], "fresh");
    assert_eq!(old_ids.lock().unwrap().len(), 2);

    daemon.stop().unwrap();
}

/// Checks that notices keep flowing on the device link while requests share it.
#[test]
fn notices_share_the_device_link() {
    let home = Home::new();
    let (reports, received) = mpsc::channel();
    let reports = Mutex::new(reports);
    let sent = AtomicUsize::new(0);
    let script: Script = Arc::new(move |conn, frame| match frame {
        Some(ClientFrame::PingFail {
            notification_id, ..
        }) => {
            let _ = reports.lock().unwrap().send(notification_id);
            Vec::new()
        }
        Some(ClientFrame::Advertise { .. })
            if conn.device && sent.fetch_add(1, Ordering::AcqRel) == 0 =>
        {
            vec![Act::Send(ServerFrame::Ping(Ping {
                notice_kind: alter_bridge_protocol::NoticeKind::Message,
                receipt: None,
                notification_id: "n-1".into(),
                to: Identity {
                    id: "absent".into(),
                },
                author: alter_bridge_protocol::Author {
                    id: "b".into(),
                    name: "b".into(),
                },
                message_id: "m".into(),
                message_type: Default::default(),
                room: "r".into(),
                position: 1,
                replay: false,
                author_local_assistant: false,
            }))]
        }
        other => echo(conn, other),
    });
    let broker = Broker::start(script);
    home.save(&broker.url, true);
    let daemon = Running::start(home.path());
    wait_connected(home.path());

    assert_eq!(
        received.recv_timeout(Duration::from_secs(10)).unwrap(),
        "n-1"
    );
    assert_eq!(ipc::call(home.path(), fetch("a")).unwrap()["echo"], "a");

    daemon.stop().unwrap();
}

/// Checks the request deadline: reads become unavailable and mutations unknown.
#[test]
fn unanswered_requests_hit_the_deadline() {
    let home = Home::new();
    let script: Script = Arc::new(|conn, frame| match frame {
        Some(ClientFrame::Request { command, .. })
            if matches!(command, Command::Send(_) | Command::Directory {}) =>
        {
            Vec::new()
        }
        other => echo(conn, other),
    });
    let broker = Broker::start(script);
    home.save(&broker.url, true);
    let daemon = Running::start(home.path());
    wait_connected(home.path());

    let mutation = {
        let home = home.path().to_path_buf();
        std::thread::spawn(move || ipc::call(&home, send("m-slow")))
    };
    let read = ipc::call(home.path(), LocalCommand::Broker(Command::Directory {}));
    assert_eq!(code(read), ErrorCode::Unavailable);
    assert_eq!(code(mutation.join().unwrap()), ErrorCode::UnknownOutcome);

    daemon.stop().unwrap();
}

/// Checks stale socket replacement, refusal of foreign paths and a second daemon.
#[test]
fn stale_socket_restart_and_foreign_paths() {
    let home = Home::new();
    let daemon = Running::start(home.path());
    let second = daemon::run_until(home.path(), &AtomicBool::new(false));
    assert!(second.is_err(), "a second daemon must not start");
    assert!(ipc::call(home.path(), LocalCommand::DaemonStatus {}).is_ok());
    daemon.stop().unwrap();

    let socket = ipc::socket_path(home.path());
    assert!(
        UnixStream::connect(&socket).is_err(),
        "a stopped daemon accepts nothing"
    );
    assert_eq!(
        code(ipc::call(home.path(), LocalCommand::DaemonStatus {})),
        ErrorCode::DaemonUnavailable
    );

    let _ = std::fs::remove_file(&socket);
    drop(UnixListener::bind(&socket).unwrap());
    let restarted = Running::start(home.path());
    assert!(ipc::call(home.path(), LocalCommand::DaemonStatus {}).is_ok());
    restarted.stop().unwrap();

    let _ = std::fs::remove_file(&socket);
    std::fs::write(&socket, b"keep").unwrap();
    assert!(daemon::run_until(home.path(), &AtomicBool::new(true)).is_err());
    assert_eq!(std::fs::read(&socket).unwrap(), b"keep");

    std::fs::remove_file(&socket).unwrap();
    let target = home.path().join("target");
    std::fs::write(&target, b"keep").unwrap();
    std::os::unix::fs::symlink(&target, &socket).unwrap();
    assert!(daemon::run_until(home.path(), &AtomicBool::new(true)).is_err());
    assert!(
        std::fs::symlink_metadata(&socket)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"keep");
}

/// Checks that daemon transport sources make no direct broker HTTP calls.
#[test]
fn daemon_transport_has_no_direct_broker_client() {
    for source in [
        include_str!("daemon.rs"),
        include_str!("transport.rs"),
        include_str!("ipc.rs"),
    ] {
        assert!(!source.contains("api::Client"));
        assert!(!source.contains("ureq"));
    }
}
