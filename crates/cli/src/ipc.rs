//! `ipc`: owner-only daemon Unix socket, newline-delimited JSON framing and the CLI call helper.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use alter_bridge_protocol::{
    Command, ErrorCode, ErrorDetail, LocalCommand, LocalRequest, LocalResponse, Outcome,
    PROTOCOL_VERSION, is_request_id, limits,
};

use crate::config;
use crate::transport::{self, Reply, failure};

/// Pause between accept attempts while no client is waiting.
const ACCEPT_POLL: Duration = Duration::from_millis(20);

/// Handles one local command and answers through the reply exactly once.
pub(crate) type Handler = Arc<dyn Fn(LocalCommand, Reply) + Send + Sync>;

/// Returns the daemon socket path inside the private state directory.
pub(crate) fn socket_path(home: &Path) -> PathBuf {
    home.join(".local/state/alter-bridge/daemon.sock")
}

/// Binds the owner-only socket; the caller must hold `daemon.lock`.
///
/// A leftover socket is replaced; any other file type at the path is refused and left untouched.
pub(crate) fn bind(home: &Path) -> Result<UnixListener, String> {
    let path = socket_path(home);

    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_socket() => std::fs::remove_file(&path)
            .map_err(|error| format!("daemon: cannot remove stale socket: {error}"))?,
        Ok(_) => {
            return Err(format!(
                "daemon: refusing to replace {}: it is not a socket",
                path.display()
            ));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(format!("daemon: cannot inspect socket path: {error}")),
    }

    let listener = UnixListener::bind(&path)
        .map_err(|error| format!("daemon: cannot bind {}: {error}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .and_then(|()| listener.set_nonblocking(true))
        .map_err(|error| format!("daemon: cannot secure socket: {error}"))?;

    Ok(listener)
}

/// Removes the socket at shutdown when the path is still a socket; the caller holds `daemon.lock`.
pub(crate) fn unbind(home: &Path) {
    let path = socket_path(home);

    if std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_socket()) {
        let _ = std::fs::remove_file(path);
    }
}

/// Returns the user ID and, when the OS reports it, the process ID of the connected peer.
#[cfg(target_os = "macos")]
fn peer_credentials(stream: &UnixStream) -> Option<(u32, Option<u32>)> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: the descriptor is a live socket and both pointers are valid for writes.
    let result = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    if result != 0 {
        return None;
    }

    let mut pid: libc::pid_t = 0;
    let mut length = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: the descriptor is a live socket and the buffer matches the reported length.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut length,
        )
    };

    Some((uid, (result == 0 && pid > 0).then_some(pid as u32)))
}

/// Returns the user ID and, when the OS reports it, the process ID of the connected peer.
#[cfg(not(target_os = "macos"))]
fn peer_credentials(stream: &UnixStream) -> Option<(u32, Option<u32>)> {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the descriptor is a live socket and the buffer matches the reported length.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut credentials as *mut libc::ucred).cast(),
            &mut length,
        )
    };

    (result == 0).then_some((
        credentials.uid,
        (credentials.pid > 0).then_some(credentials.pid as u32),
    ))
}

/// Returns the native chat session ID that the agent host exported to this process.
///
/// Claude Code, Codex and Kimi export their native session ID to child processes.
pub(crate) fn env_session() -> Option<String> {
    [
        "CLAUDE_CODE_SESSION_ID",
        "CODEX_THREAD_ID",
        "KIMI_CODE_SESSION_ID",
    ]
    .iter()
    .filter_map(|name| std::env::var(name).ok())
    .find(|value| !value.is_empty())
}

/// Returns the actor ID that a local command acts as, when it names one.
fn command_actor(command: &LocalCommand) -> Option<&str> {
    let LocalCommand::Broker(command) = command else {
        return None;
    };

    match command {
        Command::Join { actor, .. }
        | Command::Leave { actor }
        | Command::Reconnect { actor, .. }
        | Command::Hold { actor }
        | Command::Release { actor }
        | Command::Fetch { actor, .. }
        | Command::Commit { actor, .. }
        | Command::InboxCheck { actor } => Some(&actor.id),
        Command::Send(request) => Some(&request.actor.id),
        _ => None,
    }
}

/// Returns the provider name (`claude` or `codex`) of the nearest provider ancestor of `pid`.
///
/// Walks one `ps` snapshot of the process table; `None` when no provider ancestor exists.
fn provider_ancestor(pid: u32) -> Option<&'static str> {
    let output = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,comm="])
        .output()
        .ok()?;
    let table: std::collections::HashMap<u32, (u32, String)> =
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                let pid = fields.next()?.parse().ok()?;
                let ppid = fields.next()?.parse().ok()?;
                let comm = fields.collect::<Vec<_>>().join(" ");
                Some((pid, (ppid, comm)))
            })
            .collect();

    let mut current = pid;
    for _ in 0..64 {
        let (parent, comm) = table.get(&current)?;
        let name = comm.rsplit('/').next().unwrap_or(comm);
        if let Some(provider) = ["claude", "codex", "kimi"].into_iter().find(|p| *p == name) {
            return Some(provider);
        }
        if *parent <= 1 || *parent == current {
            return None;
        }
        current = *parent;
    }

    None
}

/// Logs a warning when the caller's evidence does not bind it to the requested actor; never rejects.
///
/// Evidence: the env session ID sent by the CLI and a `claude` or `codex` ancestor of the peer PID.
fn check_caller(pid: Option<u32>, command: &LocalCommand, caller_session: Option<&str>) {
    let Some(actor) = command_actor(command) else {
        return;
    };

    match caller_session {
        Some(session) if session == actor => {}
        Some(session) => crate::daemon::log(&format!(
            "caller check: actor {actor} differs from caller session {session} (pid {pid:?})"
        )),
        None => crate::daemon::log(&format!(
            "caller check: actor {actor} requested without a caller session (pid {pid:?})"
        )),
    }

    if pid.and_then(provider_ancestor).is_none() {
        crate::daemon::log(&format!(
            "caller check: actor {actor} requested by pid {pid:?} without a claude or codex ancestor"
        ));
    }
}

/// Accepts same-UID clients until `stop` is set; each connection is served on its own threads.
pub(crate) fn serve(listener: UnixListener, stop: &AtomicBool, handler: Handler) {
    let open = Arc::new(AtomicUsize::new(0));

    while !stop.load(Ordering::Acquire) {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(ACCEPT_POLL);
                continue;
            }
            Err(_) => {
                std::thread::sleep(ACCEPT_POLL);
                continue;
            }
        };

        let Some((uid, pid)) = peer_credentials(&stream) else {
            continue;
        };
        if uid != config::uid() || stream.set_nonblocking(false).is_err() {
            continue;
        }
        if open.fetch_add(1, Ordering::AcqRel) >= limits::IPC_CONNECTIONS {
            open.fetch_sub(1, Ordering::AcqRel);
            continue;
        }

        let handler = Arc::clone(&handler);
        let open = Arc::clone(&open);
        std::thread::spawn(move || {
            connection(stream, handler, pid);
            open.fetch_sub(1, Ordering::AcqRel);
        });
    }
}

/// Reads one line of at most `IPC_FRAME_BYTES`; `Ok(None)` at end of stream, `Err` when oversize.
fn read_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> Result<Option<()>, ()> {
    line.clear();
    let limit = limits::IPC_FRAME_BYTES as u64 + 1;
    let read = reader
        .by_ref()
        .take(limit)
        .read_until(b'\n', line)
        .map_err(|_| ())?;

    if line.last() == Some(&b'\n') {
        line.pop();
        return Ok(Some(()));
    }
    if read as u64 == limit {
        return Err(());
    }

    Ok(None)
}

/// Returns the request ID of a malformed line when it is readable.
fn readable_id(line: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(line).ok()?;

    value
        .get("id")?
        .as_str()
        .filter(|id| is_request_id(id))
        .map(str::to_string)
}

/// Serves one local connection: pipelined requests, out-of-order responses, bounded pending.
///
/// `pid` is the peer process ID, used only for the log-only caller check.
fn connection(stream: UnixStream, handler: Handler, pid: Option<u32>) {
    let Ok(mut output) = stream.try_clone() else {
        return;
    };
    let (responses, outbox) = mpsc::sync_channel::<LocalResponse>(limits::PENDING_REQUESTS * 2);
    let writer = std::thread::spawn(move || {
        for response in outbox {
            let mut text = serde_json::to_vec(&response).expect("local responses serialize");
            text.push(b'\n');
            if output.write_all(&text).is_err() {
                return;
            }
        }
    });

    let pending = Arc::new(AtomicUsize::new(0));
    let mut reader = BufReader::new(&stream);
    let mut line = Vec::new();
    loop {
        match read_line(&mut reader, &mut line) {
            Ok(Some(())) => {}
            Ok(None) => break,
            Err(()) => {
                let _ = stream.shutdown(std::net::Shutdown::Both);
                break;
            }
        }

        let request = match serde_json::from_slice::<LocalRequest>(&line) {
            Ok(request) if is_request_id(&request.id) => request,
            _ => match readable_id(&line) {
                Some(id) => {
                    let outcome = failure(
                        ErrorCode::InvalidRequest,
                        "request does not match the protocol",
                    );
                    if responses.send(LocalResponse { id, outcome }).is_err() {
                        break;
                    }
                    continue;
                }
                None => {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    break;
                }
            },
        };

        let id = request.id;
        if request.version != PROTOCOL_VERSION {
            let outcome = failure(
                ErrorCode::UnsupportedVersion,
                "local protocol version differs from the daemon",
            );
            if responses.send(LocalResponse { id, outcome }).is_err() {
                break;
            }
            continue;
        }
        if pending.fetch_add(1, Ordering::AcqRel) >= limits::PENDING_REQUESTS {
            pending.fetch_sub(1, Ordering::AcqRel);
            let outcome = failure(ErrorCode::RateLimited, "too many pending local requests");
            if responses.send(LocalResponse { id, outcome }).is_err() {
                break;
            }
            continue;
        }

        check_caller(pid, &request.command, request.caller_session.as_deref());

        let sender = responses.clone();
        let counter = Arc::clone(&pending);
        handler(
            request.command,
            Box::new(move |outcome| {
                counter.fetch_sub(1, Ordering::AcqRel);
                let _ = sender.try_send(LocalResponse { id, outcome });
            }),
        );
    }

    drop(responses);
    let _ = writer.join();
}

/// Generates a random UUID v4 request ID.
fn request_id() -> Result<String, String> {
    let mut bytes = config::random_bytes::<16>()?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();

    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

/// Sends one command to the running daemon and waits for its correlated answer.
///
/// A missing or refusing daemon gives `daemon_unavailable`; a lost answer gives `unknown_outcome`
/// for mutations and `unavailable` for reads. This never starts a daemon or contacts the broker.
pub(crate) fn call(home: &Path, command: LocalCommand) -> Result<serde_json::Value, ErrorDetail> {
    call_within(
        home,
        command,
        Duration::from_secs(limits::IPC_DEADLINE_SECS),
    )
}

/// Like `call`, with a caller-owned response deadline (hooks keep a shorter budget).
pub(crate) fn call_within(
    home: &Path,
    command: LocalCommand,
    deadline: Duration,
) -> Result<serde_json::Value, ErrorDetail> {
    let read_only = match &command {
        LocalCommand::DaemonStatus {} => true,
        LocalCommand::Enroll { .. } => false,
        LocalCommand::Broker(command) => transport::is_read(command),
    };
    let unavailable = |message: &str| ErrorDetail {
        code: ErrorCode::DaemonUnavailable,
        message: message.into(),
    };
    let into_result = |outcome: Outcome| match outcome {
        Outcome::Ok(value) => Ok(value),
        Outcome::Error(detail) => Err(detail),
    };

    let id = request_id().map_err(|error| unavailable(&error))?;
    let mut stream = UnixStream::connect(socket_path(home))
        .map_err(|_| unavailable("daemon is not running; start the managed service"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(limits::IPC_CONNECT_SECS)))
        .and_then(|()| stream.set_read_timeout(Some(deadline.max(Duration::from_millis(1)))))
        .map_err(|_| unavailable("cannot configure the daemon socket"))?;

    let request = LocalRequest {
        version: PROTOCOL_VERSION,
        id: id.clone(),
        command,
        caller_session: env_session(),
    };
    let mut text = serde_json::to_vec(&request).expect("local requests serialize");
    text.push(b'\n');
    stream
        .write_all(&text)
        .map_err(|_| unavailable("daemon did not accept the request"))?;

    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    loop {
        match read_line(&mut reader, &mut line) {
            Ok(Some(())) => {}
            _ => return into_result(transport::lost(read_only)),
        }

        match serde_json::from_slice::<LocalResponse>(&line) {
            Ok(response) if response.id == id => return into_result(response.outcome),
            _ => continue,
        }
    }
}

/// Sends one broker command through the daemon; a refusal becomes `Exit::Remote` under `context`.
pub(crate) fn broker(
    home: &Path,
    command: Command,
    context: &str,
) -> Result<serde_json::Value, crate::Exit> {
    call(home, LocalCommand::Broker(command))
        .map_err(|error| crate::Exit::Remote(context.to_string(), error))
}

/// Sends one broker command and decodes its result into the expected shape.
pub(crate) fn broker_as<T: serde::de::DeserializeOwned>(
    home: &Path,
    command: Command,
    context: &str,
) -> Result<T, crate::Exit> {
    let value = broker(home, command, context)?;

    serde_json::from_value(value).map_err(|_| {
        crate::Exit::Failure(format!(
            "{context}: daemon returned an unexpected result shape"
        ))
    })
}
