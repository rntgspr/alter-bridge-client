//! `daemon`: owns the broker WebSocket and the local socket, rings local recipients, and reports each outcome.

use std::collections::{HashSet, VecDeque};
use std::fs::{File, TryLockError};
use std::io::{Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use alter_bridge_protocol::{
    Author, ClientFrame, Command, DaemonAdvertisement, DeviceConnectResponse, ErrorCode,
    LocalCommand, Outcome, PROTOCOL_VERSION, Ping, ServerFrame, limits,
};
use serde_json::json;

use crate::config::{self, Config};
use crate::transport::{self, Exchange, Link, Reply, Requests, Socket, failure};
use crate::{Exit, ipc, launchd, notify, session};

/// Initial ceiling for the randomized reconnect delay.
const BACKOFF_MIN: Duration = Duration::from_secs(1);

/// Largest pause before a reconnect, and the connection age that resets the pause.
const BACKOFF_MAX: Duration = Duration::from_secs(60);

/// Peer silence after which the socket is no longer live.
const READ_TIMEOUT: Duration = Duration::from_secs(limits::PEER_SILENCE_SECS);

/// Pause between configuration checks while no usable credential exists.
const IDLE_POLL: Duration = Duration::from_millis(250);

/// Time `daemon stop` waits for the daemon to release its lock.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// Accepted notification IDs remembered to answer a replay without ringing again.
const ACCEPTED_MEMORY: usize = 1024;

/// Pings rung at the same time; further ones wait in the queue.
const RING_WORKERS: usize = 4;
const RING_QUEUE: usize = 64;
const DISCOVERY_INTERVAL: Duration = Duration::from_secs(5);

/// Ring queue and its bookkeeping, shared by every connection of this daemon.
struct Ringer {
    jobs: mpsc::SyncSender<(u64, Ping)>,
    outcomes: mpsc::Receiver<(u64, Ping, Result<(), String>)>,
    /// Notification IDs queued or being rung; a repeat of one is not rung again.
    in_flight: HashSet<String>,
    accepted: VecDeque<String>,
    epoch: Arc<std::sync::atomic::AtomicU64>,
}

/// Writes one log line, prefixed with the Unix time in seconds, to stderr; launchd appends it to the daemon log.
pub(crate) fn log(line: &str) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());

    eprintln!("{now} alter-bridge daemon: {line}");
}

/// Returns the lock file that marks the one running daemon of this user.
fn lock_path(home: &Path) -> PathBuf {
    home.join(".local/state/alter-bridge/daemon.lock")
}

/// Records the daemon PID and its connection state in the lock file it holds.
fn write_state(lock: &mut File, state: &str) {
    let written = lock
        .set_len(0)
        .and_then(|()| lock.rewind())
        .and_then(|()| writeln!(lock, "{}\n{state}", std::process::id()));

    if let Err(error) = written {
        log(&format!("cannot record state: {error}"));
    }
}

/// Creates the private state directory and takes the exclusive daemon lock.
fn acquire_lock(home: &Path) -> Result<File, String> {
    let path = lock_path(home);
    let directory = path.parent().expect("lock path has a parent");

    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)
        .map_err(|error| format!("daemon: cannot create {}: {error}", directory.display()))?;
    let parent = std::fs::symlink_metadata(directory)
        .map_err(|_| "daemon: cannot inspect state directory")?;
    let uid = crate::config::uid();
    if !parent.is_dir() || parent.uid() != uid || parent.permissions().mode() & 0o077 != 0 {
        return Err("daemon: state directory must be a private real directory".into());
    }
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|error| format!("daemon: cannot open {}: {error}", path.display()))?;
    let metadata = lock
        .metadata()
        .map_err(|_| "daemon: cannot inspect lock file")?;
    if !metadata.is_file()
        || metadata.uid() != uid
        || metadata.nlink() != 1
        || metadata.permissions().mode() & 0o077 != 0
        || metadata.len() > 128
    {
        return Err("daemon: lock must be a private owned regular file".into());
    }

    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) => Err("daemon: already running".to_string()),
        Err(TryLockError::Error(error)) => {
            Err(format!("daemon: cannot lock {}: {error}", path.display()))
        }
    }
}

/// Returns the PID and connection state of the running daemon, or `None` when none holds the lock.
fn running_daemon(home: &Path) -> Option<(i32, String)> {
    let path = lock_path(home);
    let lock = File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .ok()?;
    let metadata = lock.metadata().ok()?;
    let uid = crate::config::uid();
    if !metadata.is_file()
        || metadata.uid() != uid
        || metadata.nlink() != 1
        || metadata.permissions().mode() & 0o077 != 0
        || metadata.len() > 128
    {
        return None;
    }

    if !matches!(lock.try_lock(), Err(TryLockError::WouldBlock)) {
        return None;
    }

    let mut recorded = String::new();
    lock.take(128).read_to_string(&mut recorded).ok()?;
    let mut lines = recorded.lines();
    let pid = lines.next().and_then(|line| line.parse().ok()).unwrap_or(0);

    Some((pid, lines.next().unwrap_or("starting").to_string()))
}

/// Observes the held daemon lock without starting, stopping, or contacting the daemon.
pub(crate) fn observed_state(home: &Path) -> Option<String> {
    running_daemon(home).map(|(_, state)| state)
}

/// Starts the ring workers, which outlive every connection of this daemon.
fn start_ringer(home: &Path, link: &Link) -> Ringer {
    let (jobs, queued) = mpsc::sync_channel::<(u64, Ping)>(RING_QUEUE);
    let (reports, outcomes) = mpsc::channel();
    let queued = Arc::new(Mutex::new(queued));
    let epoch = Arc::new(std::sync::atomic::AtomicU64::new(1));

    for _ in 0..RING_WORKERS {
        let queued = Arc::clone(&queued);
        let reports = reports.clone();
        let home = home.to_path_buf();
        let epoch = Arc::clone(&epoch);
        let link = link.clone();

        std::thread::spawn(move || {
            loop {
                let next = queued.lock().expect("ring queue lock").recv();
                let Ok((job_epoch, ping)) = next else { return };
                if epoch.load(Ordering::Acquire) != job_epoch {
                    continue;
                }

                let outcome = owned_sessions(&link).and_then(|joined| {
                    if !joined.iter().any(|binding| binding.id == ping.to.id) {
                        return Err("recipient context has left; local delivery cancelled".into());
                    }

                    notify::ring(&home, &ping)
                });

                if reports.send((job_epoch, ping, outcome)).is_err() {
                    return;
                }
            }
        });
    }

    Ringer {
        jobs,
        outcomes,
        in_flight: HashSet::new(),
        accepted: VecDeque::new(),
        epoch,
    }
}

/// Shortens a failure reason to the contract's byte limit without splitting a character.
fn bounded_reason(reason: &str) -> String {
    let mut end = reason.len().min(limits::PING_FAIL_REASON_BYTES);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }

    reason[..end].to_string()
}

/// Queues one ping for ringing; returns a frame only when the outcome is already known.
fn accept_ping(ringer: &mut Ringer, ping: Ping, active: &HashSet<String>) -> Option<ClientFrame> {
    let notification_id = ping.notification_id.clone();

    if ringer.accepted.contains(&notification_id) {
        log(&format!(
            "ping {notification_id} was already accepted; acknowledged again without ringing"
        ));

        return Some(ClientFrame::PingAck { notification_id });
    }

    if ringer.in_flight.contains(&notification_id) {
        log(&format!(
            "ping {notification_id} is already being rung; the repeat was not rung again"
        ));

        return None;
    }

    let local = active.contains(&ping.to.id);
    if !local {
        let outcome =
            Err("the recipient is not an active native session on this device".to_string());

        return Some(report_outcome(ringer, &ping, outcome));
    }

    ringer.in_flight.insert(notification_id);
    let epoch = ringer.epoch.load(Ordering::Acquire);
    if ringer.jobs.try_send((epoch, ping.clone())).is_err() {
        ringer.in_flight.remove(&ping.notification_id);
        return Some(ClientFrame::PingFail {
            notification_id: ping.notification_id,
            reason: "local notification queue is full".into(),
        });
    }

    None
}

/// Records the outcome of one rung ping and returns the frame that reports it.
fn report_outcome(ringer: &mut Ringer, ping: &Ping, outcome: Result<(), String>) -> ClientFrame {
    let notification_id = ping.notification_id.clone();
    ringer.in_flight.remove(&notification_id);

    match outcome {
        Ok(()) => {
            if ringer.accepted.len() == ACCEPTED_MEMORY {
                ringer.accepted.pop_front();
            }
            ringer.accepted.push_back(notification_id.clone());
            log(&format!(
                "ping {notification_id} for {} submitted locally (replay: {})",
                ping.to.id, ping.replay
            ));

            ClientFrame::PingAck { notification_id }
        }
        Err(reason) => {
            log(&format!(
                "ping {notification_id} for {} failed: {reason}",
                ping.to.id
            ));

            ClientFrame::PingFail {
                notification_id,
                reason: bounded_reason(&reason),
            }
        }
    }
}

/// Serves one connection until it ends, multiplexing requests, notices and pings; returns why it ended.
fn serve(
    socket: &mut Socket,
    exchange: &mut Exchange,
    ringer: &mut Ringer,
    config: &Config,
    updates: &mpsc::Receiver<Result<(Config, DaemonAdvertisement), String>>,
    stop: &AtomicBool,
) -> (String, bool) {
    let mut last_heard = Instant::now();
    let mut active = HashSet::new();
    let mut last_refresh = Instant::now();
    let empty = DaemonAdvertisement {
        id: config.device_id.clone(),
        name: config.device_id.clone(),
        sessions: Vec::new(),
    };
    if let Err(ended) = transport::send(socket, &ClientFrame::Advertise { daemon: empty }) {
        return (ended, false);
    }

    loop {
        if stop.load(Ordering::Acquire) {
            let _ = socket.close(None);
            return ("daemon stopping".into(), false);
        }

        if let Err(ended) = exchange.send_queued(socket) {
            return (ended, false);
        }
        exchange.expire();

        loop {
            let update = match updates.try_recv() {
                Ok(update) => update,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    return ("session discovery stopped".into(), false);
                }
            };
            let (current, advertisement) = match update {
                Ok(update) => update,
                Err(error) => {
                    ringer.epoch.fetch_add(1, Ordering::AcqRel);
                    let _ = socket.close(None);
                    return (error, false);
                }
            };
            if current.url != config.url
                || current.token != config.token
                || current.device_id != config.device_id
            {
                ringer.epoch.fetch_add(1, Ordering::AcqRel);
                let _ = socket.close(None);
                return ("credentials or server changed".into(), false);
            }
            active = advertisement
                .sessions
                .iter()
                .map(|identity| identity.id.clone())
                .collect();
            last_refresh = Instant::now();
            if let Err(ended) = transport::send(
                socket,
                &ClientFrame::Advertise {
                    daemon: advertisement,
                },
            ) {
                return (ended, false);
            }
        }
        if last_refresh.elapsed() > DISCOVERY_INTERVAL * 4 && !active.is_empty() {
            active.clear();
            let empty = DaemonAdvertisement {
                id: config.device_id.clone(),
                name: config.device_id.clone(),
                sessions: Vec::new(),
            };
            if let Err(ended) = transport::send(socket, &ClientFrame::Advertise { daemon: empty }) {
                return (ended, false);
            }
        }
        while let Ok((epoch, ping, outcome)) = ringer.outcomes.try_recv() {
            if epoch != ringer.epoch.load(Ordering::Acquire) {
                continue;
            }
            let frame = report_outcome(ringer, &ping, outcome);

            if let Err(ended) = transport::send(socket, &frame) {
                return (ended, false);
            }
        }

        let frame = match transport::read(socket) {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                if last_heard.elapsed() >= READ_TIMEOUT {
                    return (
                        format!("connection lost: silent for {}s", READ_TIMEOUT.as_secs()),
                        false,
                    );
                }
                continue;
            }
            Err(ended) if ended.contains("code 4003") => {
                ringer.epoch.fetch_add(1, Ordering::AcqRel);
                return (ended, true);
            }
            Err(ended) if ended.starts_with("unreadable") => {
                last_heard = Instant::now();
                log(&format!("ignored an {ended}"));
                continue;
            }
            Err(ended) => return (ended, false),
        };
        last_heard = Instant::now();

        let reply = match frame {
            ServerFrame::Ping(ping) => accept_ping(ringer, ping, &active),
            ServerFrame::Response { id, outcome } => {
                exchange.resolve(&id, outcome);
                None
            }
            ServerFrame::Error {
                code,
                notification_id,
            } => {
                if matches!(code, ErrorCode::DeviceRevoked | ErrorCode::Unauthenticated) {
                    ringer.epoch.fetch_add(1, Ordering::AcqRel);

                    return ("server rejected device credentials".into(), true);
                }
                log(&format!(
                    "server rejected a frame: {code:?} (notification {notification_id:?})"
                ));
                None
            }
            ServerFrame::Welcome { .. } => None,
        };

        if let Some(frame) = reply
            && let Err(ended) = transport::send(socket, &frame)
        {
            return (ended, false);
        }
    }
}

/// Daemon facts shared with local request handlers.
struct Shared {
    home: PathBuf,
    link: Link,
    state: Mutex<&'static str>,
}

impl Shared {
    /// Records the connection state for `daemon_status` and the lock file.
    fn set_state(&self, lock: &mut File, state: &'static str) {
        *self.state.lock().expect("state lock") = state;
        write_state(lock, state);
    }
}

/// Runs a blocking bootstrap operation off the local reader thread.
fn spawn_reply(reply: Reply, work: impl FnOnce() -> Outcome + Send + 'static) {
    std::thread::spawn(move || reply(work()));
}

/// Answers one local command: daemon facts, enrollment, bootstrap probes, or the device link.
fn handle_local(shared: &Shared, command: LocalCommand, reply: Reply) {
    let preferences = config::preferences(&shared.home);
    let url = preferences.as_ref().ok().and_then(|file| file.url.clone());
    let enrolled = preferences.as_ref().is_ok_and(|file| file.token.is_some());

    let command = match command {
        LocalCommand::DaemonStatus {} => {
            let state = *shared.state.lock().expect("state lock");
            return reply(Outcome::Ok(json!({
                "state": state,
                "pid": std::process::id(),
                "version": PROTOCOL_VERSION,
            })));
        }
        LocalCommand::Enroll {
            server_url,
            code,
            device_id,
        } => {
            let home = shared.home.clone();
            return spawn_reply(reply, move || enroll(&home, &server_url, code, device_id));
        }
        LocalCommand::Broker(command) => command,
    };

    match command {
        Command::Enroll { .. } => reply(failure(
            ErrorCode::InvalidRequest,
            "enroll through the local enroll command",
        )),
        Command::Health {} | Command::Ready {} if shared.link.is_up() => {
            shared.link.submit(command, reply)
        }
        Command::Health {} | Command::Ready {} | Command::Revoke { .. } => match url {
            Some(url) => spawn_reply(reply, move || transport::bootstrap_call(&url, command)),
            None => reply(failure(
                ErrorCode::Unavailable,
                "no broker URL is configured",
            )),
        },
        _ if !enrolled => reply(failure(
            ErrorCode::Unauthenticated,
            "no saved device credentials; enroll this device first",
        )),
        _ if *shared.state.lock().expect("state lock") == "revoked" => reply(failure(
            ErrorCode::DeviceRevoked,
            "saved device credentials were revoked",
        )),
        command => shared.link.submit(command, reply),
    }
}

/// Enrolls over a bootstrap connection and saves the credential atomically before any use.
fn enroll(home: &Path, server_url: &str, code: String, device_id: String) -> Outcome {
    if !limits::is_pairing_code(&code) || !limits::is_device_id(&device_id) {
        return failure(
            ErrorCode::InvalidRequest,
            "pairing code or device ID has an invalid form",
        );
    }
    let url = match config::check_url(server_url) {
        Ok(url) => url,
        Err(error) => return failure(ErrorCode::InvalidRequest, &error),
    };
    let mut transaction = match config::Transaction::open(home) {
        Ok(transaction) => transaction,
        Err(error) => return failure(ErrorCode::Unavailable, &error),
    };
    if transaction.file.token.is_some() {
        return failure(
            ErrorCode::DeviceExists,
            "disconnect the saved device before enrolling again",
        );
    }

    let command = Command::Enroll {
        code,
        device_id: device_id.clone(),
    };
    let value = match transport::bootstrap_call(&url, command) {
        Outcome::Ok(value) => value,
        failed => return failed,
    };
    let issued = match serde_json::from_value::<DeviceConnectResponse>(value) {
        Ok(issued)
            if issued.device_id == device_id
                && issued.generation != 0
                && limits::is_device_token(&issued.token)
                && limits::is_disconnect_key(&issued.disconnect_key) =>
        {
            issued
        }
        _ => {
            return failure(
                ErrorCode::UnknownOutcome,
                "invalid issuance response; the credential was not saved",
            );
        }
    };

    transaction.file.url = Some(url);
    transaction.file.device_id = Some(device_id.clone());
    transaction.file.token = Some(issued.token);
    transaction.file.disconnect_key = Some(issued.disconnect_key);
    if let Err(error) = transaction.save() {
        let state = if error.written {
            "configuration was replaced, but durability is unconfirmed"
        } else {
            "the issued credential is unsaved and unused; enroll again with a new code"
        };
        return failure(ErrorCode::Internal, &format!("{}; {state}", error.message));
    }

    Outcome::Ok(json!({
        "device_id": device_id,
        "generation": issued.generation,
        "saved": true,
    }))
}

/// Sleeps up to `pause` in short steps; returns `true` when stopping.
fn pause(pause: Duration, stop: &AtomicBool) -> bool {
    let until = Instant::now() + pause;
    while Instant::now() < until {
        if stop.load(Ordering::Acquire) {
            return true;
        }
        std::thread::sleep(
            until
                .saturating_duration_since(Instant::now())
                .min(IDLE_POLL),
        );
    }

    stop.load(Ordering::Acquire)
}

/// Runs the managed daemon until the process ends.
fn run_daemon(home: &Path) -> Result<(), Exit> {
    run_until(home, &AtomicBool::new(false))
}

/// Takes the lock, serves the local socket before credentials exist, and runs the device link until `stop`.
pub(crate) fn run_until(home: &Path, stop: &AtomicBool) -> Result<(), Exit> {
    let mut lock = acquire_lock(home).map_err(Exit::Failure)?;
    let listener = ipc::bind(home).map_err(Exit::Failure)?;
    let (link, requests) = transport::link();
    let shared = Arc::new(Shared {
        home: home.to_path_buf(),
        link: link.clone(),
        state: Mutex::new("starting"),
    });

    let result = std::thread::scope(|scope| {
        let handler: ipc::Handler = {
            let shared = Arc::clone(&shared);
            Arc::new(move |command, reply| handle_local(&shared, command, reply))
        };
        scope.spawn(|| ipc::serve(listener, stop, handler));

        let result = connect_loop(home, &shared, &mut lock, &link, &requests, stop);
        if result.is_err() {
            stop.store(true, Ordering::Release);
        }
        result
    });

    ipc::unbind(home);
    result
}

/// Connects with saved credentials, reconnecting with backoff, until `stop`.
fn connect_loop(
    home: &Path,
    shared: &Shared,
    lock: &mut File,
    link: &Link,
    requests: &Requests,
    stop: &AtomicBool,
) -> Result<(), Exit> {
    let mut ringer = start_ringer(home, link);
    let mut previous: Option<(String, String, String)> = None;
    let mut revoked: Option<(String, String, String)> = None;
    let mut backoff = BACKOFF_MIN;

    while !stop.load(Ordering::Acquire) {
        let config = match config::load(home) {
            Ok(config) => config,
            Err(_) => {
                shared.set_state(lock, "unconfigured");
                pause(IDLE_POLL, stop);
                continue;
            }
        };
        let credential = (
            config.url.clone(),
            config.device_id.clone(),
            config.token.clone(),
        );
        if revoked.as_ref() == Some(&credential) {
            shared.set_state(lock, "revoked");
            pause(IDLE_POLL, stop);
            continue;
        }
        shared.set_state(lock, "disconnected");

        if previous.as_ref() != Some(&credential) {
            ringer.epoch.fetch_add(1, Ordering::AcqRel);
            ringer.in_flight.clear();
            ringer.accepted.clear();
            while ringer.outcomes.try_recv().is_ok() {}
            previous = Some(credential.clone());
            backoff = BACKOFF_MIN;
        }

        match transport::open(&config.url, Some(&config.token)) {
            Ok(mut socket) => {
                let connected_at = Instant::now();
                let mut exchange = Exchange::start(requests);
                shared.set_state(lock, "connected");

                let (updates, receiver) = mpsc::sync_channel(2);
                let discovery_home = home.to_path_buf();
                let discovery_link = link.clone();
                let discovery_epoch = Arc::clone(&ringer.epoch);
                let epoch = discovery_epoch.load(Ordering::Acquire);
                let prior = config::load(home).map_err(Exit::Failure)?;
                std::thread::spawn(move || {
                    while discovery_epoch.load(Ordering::Acquire) == epoch {
                        let result = advertisement(&discovery_home, &prior, &discovery_link);
                        if matches!(
                            updates.try_send(result),
                            Err(mpsc::TrySendError::Disconnected(_))
                        ) {
                            break;
                        }
                        std::thread::sleep(DISCOVERY_INTERVAL);
                    }
                });

                let (reason, ended_by_revocation) = serve(
                    &mut socket,
                    &mut exchange,
                    &mut ringer,
                    &config,
                    &receiver,
                    stop,
                );
                drop(exchange);
                ringer.epoch.fetch_add(1, Ordering::AcqRel);
                log(&reason);
                shared.set_state(lock, "disconnected");
                if ended_by_revocation {
                    log("credentials revoked; waiting for new credentials");
                    revoked = Some(credential);
                    continue;
                }
                if connected_at.elapsed() >= BACKOFF_MAX {
                    backoff = BACKOFF_MIN;
                }
            }
            Err(error) => {
                log(&error);
                if error.contains("status 401") {
                    ringer.epoch.fetch_add(1, Ordering::AcqRel);
                    log("credentials refused; waiting for new credentials");
                    revoked = Some(credential);
                    continue;
                }
            }
        }

        let random = config::random_bytes::<8>().map_err(Exit::Failure)?;
        let ceiling = backoff.as_millis() as u64;
        let until =
            Instant::now() + Duration::from_millis(1 + u64::from_le_bytes(random) % ceiling);
        while Instant::now() < until && !stop.load(Ordering::Acquire) {
            std::thread::sleep(
                until
                    .saturating_duration_since(Instant::now())
                    .min(IDLE_POLL),
            );
            if let Ok(current) = config::load(home)
                && (current.url != config.url
                    || current.device_id != config.device_id
                    || current.token != config.token)
            {
                ringer.epoch.fetch_add(1, Ordering::AcqRel);
                break;
            }
        }
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }

    Ok(())
}

/// Returns the bindings owned by this device, through the device link.
fn owned_sessions(link: &Link) -> Result<Vec<Author>, String> {
    match link.call(Command::Sessions {}) {
        Outcome::Ok(value) => serde_json::from_value(value["sessions"].clone())
            .map_err(|_| "owned session list is unreadable".to_string()),
        Outcome::Error(detail) => Err(detail.message),
    }
}

/// Intersects registered bindings with current local provider activity in a background refresh.
fn advertisement(
    home: &Path,
    prior: &Config,
    link: &Link,
) -> Result<(Config, DaemonAdvertisement), String> {
    let config = config::load(home)?;
    if config.url != prior.url || config.device_id != prior.device_id || config.token != prior.token
    {
        return Err("credentials or server changed".into());
    }
    let owned = owned_sessions(link)
        .map_err(|error| {
            log(&format!(
                "owned session refresh failed: {error}; registration may be pending"
            ));
        })
        .unwrap_or_default();
    let (mut local, mut discovery_errors) = session::active(home);
    match crate::opencode::available(home, &owned) {
        Ok(idle) => local.extend(
            idle.into_iter()
                .filter(|session| !local.iter().any(|known| known.id == session.id))
                .collect::<Vec<_>>(),
        ),
        Err(error) => discovery_errors.push(error),
    }
    discovery_errors.extend(crate::opencode::reconcile(home, &local));
    for error in discovery_errors {
        log(&format!("native discovery failed: {error}"));
    }
    let unregistered = local
        .iter()
        .filter(|candidate| !owned.iter().any(|binding| binding.id == candidate.id))
        .count();
    if unregistered > 0 {
        log(&format!(
            "registration_pending: {unregistered} active native sessions lack an owned binding"
        ));
    }

    let mut sessions: Vec<Author> = local
        .into_iter()
        .filter(|candidate| owned.iter().any(|binding| binding.id == candidate.id))
        .collect();
    sessions.extend(
        owned
            .iter()
            .filter(|binding| crate::probe::is_probe(&binding.id))
            .cloned(),
    );
    if sessions.len() > limits::ADVERTISED_SESSIONS {
        return Err(format!(
            "daemon: more than {} active identities cannot be advertised",
            limits::ADVERTISED_SESSIONS
        ));
    }

    let device_id = config.device_id.clone();
    Ok((
        config,
        DaemonAdvertisement {
            id: device_id.clone(),
            name: device_id,
            sessions,
        },
    ))
}

/// Reports whether a daemon is running and connected; a stopped daemon is a failure.
fn status(home: &Path) -> Result<(), Exit> {
    match running_daemon(home) {
        Some((pid, state)) => {
            println!("running ({state}, pid {pid})");

            Ok(())
        }
        None => Err(Exit::Failure("daemon: not running".to_string())),
    }
}

/// Ends launchd supervision first, so nothing restarts the daemon, then stops the process.
fn stop(home: &Path) -> Result<(), Exit> {
    launchd::unload()?;

    if let Some((pid, _)) = running_daemon(home)
        && pid > 1
    {
        // SAFETY: kill only sends a signal; the PID was recorded by the process holding the lock.
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }

    let deadline = Instant::now() + STOP_TIMEOUT;
    while running_daemon(home).is_some() {
        if Instant::now() >= deadline {
            return Err(Exit::Failure(
                "daemon: still running after stop".to_string(),
            ));
        }

        std::thread::sleep(Duration::from_millis(50));
    }

    println!("stopped");

    Ok(())
}

/// Reinstalls and reloads the launchd job, then waits briefly until the daemon socket answers
/// and, with saved credentials, reports an accepted device connection.
fn restart(home: &Path) -> Result<(), Exit> {
    let enrolled = config::preferences(home).is_ok_and(|file| file.token.is_some());

    stop(home)?;
    launchd::install(home)?;

    let deadline = Instant::now() + STOP_TIMEOUT;
    while Instant::now() < deadline {
        let state = ipc::call(home, LocalCommand::DaemonStatus {})
            .ok()
            .and_then(|value| value["state"].as_str().map(str::to_string));
        if let Some(state) = state
            && (state == "connected" || !enrolled)
        {
            println!("running ({state})");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    Err(Exit::Failure("daemon started, but device connection is pending; inspect daemon status and ~/Library/Logs/alter-bridge.log".into()))
}

/// Runs the notification daemon lifecycle command.
pub fn run(args: &[String], home: &Path) -> Result<(), Exit> {
    match args {
        [mode] if mode == "run" => run_daemon(home),
        [mode] if mode == "status" => status(home),
        [mode] if mode == "stop" => stop(home),
        [mode] if mode == "restart" => restart(home),
        [mode] if mode == "install" => launchd::install(home).map(|()| println!("installed")),
        [mode] if mode == "uninstall" => launchd::uninstall(home).map(|()| println!("uninstalled")),
        _ => Err(Exit::Usage(
            "usage: alter-bridge daemon run|status|stop|restart|install|uninstall\n".to_string(),
        )),
    }
}
