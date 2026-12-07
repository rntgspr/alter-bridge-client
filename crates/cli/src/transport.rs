//! `transport`: daemon-owned broker WebSocket: `hello`, bootstrap calls and correlated device requests.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use alter_bridge_protocol::{
    AdmissionMode, ClientFrame, Command, ErrorBody, ErrorCode, ErrorDetail, Outcome,
    PROTOCOL_VERSION, ServerFrame, limits,
};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket, client_tls_with_config};

use crate::config;

/// Time each step of TCP connect, TLS, the WebSocket upgrade and `welcome` may block.
pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest wait on the socket before queued requests and finished pings are handled.
pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Daemon deadline for one broker request; exceeds the server deadline, below the CLI deadline.
pub(crate) const REQUEST_DEADLINE: Duration =
    Duration::from_secs(limits::REQUEST_DEADLINE_SECS + 2);

/// Broker WebSocket of one connection.
pub(crate) type Socket = WebSocket<MaybeTlsStream<TcpStream>>;

/// Receives the outcome of one request exactly once.
pub(crate) type Reply = Box<dyn FnOnce(Outcome) + Send>;

/// Builds an error outcome.
pub(crate) fn failure(code: ErrorCode, message: &str) -> Outcome {
    Outcome::Error(ErrorDetail {
        code,
        message: message.into(),
    })
}

/// Reports whether a broker operation only reads, so a lost response cannot hide a commit.
pub(crate) fn is_read(command: &Command) -> bool {
    matches!(
        command,
        Command::Health {}
            | Command::Ready {}
            | Command::Status {}
            | Command::Directory {}
            | Command::Sessions {}
            | Command::Fetch { .. }
            | Command::InboxCheck { .. }
    )
}

/// Outcome of a request whose response was lost after it left: never a definite failure.
pub(crate) fn lost(read: bool) -> Outcome {
    if read {
        failure(
            ErrorCode::Unavailable,
            "broker response was lost; retry the read",
        )
    } else {
        failure(
            ErrorCode::UnknownOutcome,
            "broker response was lost after the request left; it may have committed",
        )
    }
}

/// Returns a random hexadecimal connection epoch.
fn new_epoch() -> String {
    config::random_bytes::<8>()
        .map(|bytes| bytes.iter().map(|byte| format!("{byte:02x}")).collect())
        .unwrap_or_else(|_| format!("{:x}", Instant::now().elapsed().as_nanos()))
}

/// Opens a TCP connection to the first reachable address of the host, bounded by the handshake timeout.
fn connect_tcp(host: &str, port: u16) -> Result<TcpStream, String> {
    let addresses = (host, port)
        .to_socket_addrs()
        .map_err(|error| format!("cannot resolve {host}: {error}"))?;
    let mut failure = format!("{host} resolved to no address");

    for address in addresses {
        match TcpStream::connect_timeout(&address, HANDSHAKE_TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(error) => failure = error.to_string(),
        }
    }

    Err(format!("cannot connect: {failure}"))
}

/// Sets the read and write timeouts of the underlying TCP stream.
fn set_timeouts(socket: &mut Socket, read: Duration) -> Result<(), String> {
    let stream = match socket.get_mut() {
        MaybeTlsStream::Plain(stream) => stream,
        MaybeTlsStream::NativeTls(stream) => stream.get_mut(),
        _ => return Err("unsupported TLS stream".into()),
    };

    stream
        .set_read_timeout(Some(read))
        .and_then(|()| stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT)))
        .map_err(|_| "cannot set socket timeout".into())
}

/// Maps a refused Upgrade to a log reason; a 401 keeps `status 401` for revocation detection.
fn upgrade_error<Role: tungstenite::handshake::HandshakeRole>(
    error: tungstenite::HandshakeError<Role>,
) -> String {
    let tungstenite::HandshakeError::Failure(tungstenite::Error::Http(response)) = error else {
        return "device upgrade failed: transport or TLS error".into();
    };
    let code = response
        .body()
        .as_ref()
        .filter(|body| body.len() <= 4096)
        .and_then(|body| serde_json::from_slice::<ErrorBody>(body).ok())
        .map(|body| body.error.code);

    match code {
        Some(code) => format!(
            "device upgrade refused with status {} ({code:?})",
            response.status().as_u16()
        ),
        None => format!(
            "device upgrade refused with status {}",
            response.status().as_u16()
        ),
    }
}

/// Opens the broker WebSocket with native TLS and no redirects, then completes `hello`/`welcome`.
///
/// A bearer requests device admission; none requests bootstrap admission.
pub(crate) fn open(url: &str, token: Option<&str>) -> Result<Socket, String> {
    let base = url
        .strip_prefix("https://")
        .map(|rest| ("wss", rest))
        .or_else(|| url.strip_prefix("http://").map(|rest| ("ws", rest)))
        .ok_or("invalid saved broker URL")?;
    let uri: tungstenite::http::Uri = format!("{}://{}/device/ws", base.0, base.1)
        .parse()
        .map_err(|_| "invalid saved broker URL")?;
    let host = uri
        .host()
        .ok_or("saved broker has no host")?
        .trim_matches(&['[', ']'][..])
        .to_string();
    let port = uri
        .port_u16()
        .unwrap_or(if base.0 == "wss" { 443 } else { 80 });
    let authority = uri
        .authority()
        .ok_or("saved broker has no host")?
        .to_string();

    let stream = connect_tcp(&host, port)?;
    stream
        .set_read_timeout(Some(HANDSHAKE_TIMEOUT))
        .and_then(|()| stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT)))
        .map_err(|_| "cannot set handshake timeout")?;

    let mut request = tungstenite::http::Request::builder()
        .uri(uri)
        .header("Host", authority)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header(
            "Sec-WebSocket-Key",
            tungstenite::handshake::client::generate_key(),
        );
    if let Some(token) = token {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    let request = request
        .body(())
        .map_err(|_| "cannot prepare device upgrade")?;
    let limits_config = tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(limits::WEBSOCKET_FRAME_BYTES))
        .max_frame_size(Some(limits::WEBSOCKET_FRAME_BYTES));
    let (mut socket, _) = client_tls_with_config(request, stream, Some(limits_config), None)
        .map_err(upgrade_error)?;

    send(
        &mut socket,
        &ClientFrame::Hello {
            version: PROTOCOL_VERSION,
        },
    )?;
    let expected = if token.is_some() {
        AdmissionMode::Device
    } else {
        AdmissionMode::Bootstrap
    };
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    loop {
        if Instant::now() >= deadline {
            return Err("broker did not answer hello".into());
        }

        match read(&mut socket)? {
            None => continue,
            Some(ServerFrame::Welcome { version, mode })
                if version == PROTOCOL_VERSION && mode == expected =>
            {
                break;
            }
            Some(ServerFrame::Error {
                code: ErrorCode::DeviceBusy,
                ..
            }) => return Err("device_busy: another daemon owns the live socket".into()),
            Some(ServerFrame::Error { code, .. }) => {
                return Err(format!("broker refused hello: {code:?}"));
            }
            Some(_) => return Err("broker answered hello with an unexpected frame".into()),
        }
    }

    set_timeouts(&mut socket, POLL_INTERVAL)?;

    Ok(socket)
}

/// Sends one client frame; an error is the reason the connection ended.
pub(crate) fn send(socket: &mut Socket, frame: &ClientFrame) -> Result<(), String> {
    let text = serde_json::to_string(frame).expect("client frames serialize");

    socket
        .send(Message::text(text))
        .map_err(|error| format!("connection lost while sending: {error}"))
}

/// Reads one server frame; `None` on a read timeout or a non-text frame; an error ends the connection.
pub(crate) fn read(socket: &mut Socket) -> Result<Option<ServerFrame>, String> {
    let text = match socket.read() {
        Ok(Message::Text(text)) => text,
        Ok(Message::Close(frame)) => {
            let code = frame.map_or(1000, |frame| u16::from(frame.code));
            return Err(format!("closed by the server with code {code}"));
        }
        Ok(_) => return Ok(None),
        Err(tungstenite::Error::Io(error))
            if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(format!("connection lost: {error}")),
    };

    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| format!("unreadable server frame: {error}"))
}

/// Runs one command on a short bootstrap connection that never touches the device lease.
pub(crate) fn bootstrap_call(url: &str, command: Command) -> Outcome {
    let read_only = is_read(&command);
    let mut socket = match open(url, None) {
        Ok(socket) => socket,
        Err(error) => return failure(ErrorCode::Unavailable, &error),
    };

    let id = format!("{}-1", new_epoch());
    if send(
        &mut socket,
        &ClientFrame::Request {
            id: id.clone(),
            command,
        },
    )
    .is_err()
    {
        return lost(read_only);
    }

    let deadline = Instant::now() + REQUEST_DEADLINE;
    let outcome = loop {
        if Instant::now() >= deadline {
            break lost(read_only);
        }

        match read(&mut socket) {
            Ok(Some(ServerFrame::Response {
                id: answered,
                outcome,
            })) if answered == id => break outcome,
            Ok(_) => continue,
            Err(_) => break lost(read_only),
        }
    };

    let _ = socket.close(None);
    outcome
}

/// One request waiting in the queue for the device connection.
struct Queued {
    command: Command,
    reply: Reply,
    deadline: Instant,
}

/// Handle that submits broker requests to the daemon's device connection.
#[derive(Clone)]
pub(crate) struct Link {
    sender: mpsc::SyncSender<Queued>,
    inflight: Arc<AtomicUsize>,
    up: Arc<AtomicBool>,
}

/// Queue side of the link, drained by the connection loop.
pub(crate) struct Requests {
    receiver: mpsc::Receiver<Queued>,
    up: Arc<AtomicBool>,
}

/// Creates a link and its request queue, bounded by `PENDING_REQUESTS`.
pub(crate) fn link() -> (Link, Requests) {
    let (sender, receiver) = mpsc::sync_channel(limits::PENDING_REQUESTS);
    let up = Arc::new(AtomicBool::new(false));

    (
        Link {
            sender,
            inflight: Arc::new(AtomicUsize::new(0)),
            up: Arc::clone(&up),
        },
        Requests { receiver, up },
    )
}

impl Link {
    /// Reports whether a device connection is serving requests.
    pub(crate) fn is_up(&self) -> bool {
        self.up.load(Ordering::Acquire)
    }

    /// Queues one request; refuses at once when the link is down or full.
    pub(crate) fn submit(&self, command: Command, reply: Reply) {
        if !self.is_up() {
            return reply(failure(
                ErrorCode::Unavailable,
                "device connection is down; the request was not sent",
            ));
        }

        if self.inflight.fetch_add(1, Ordering::AcqRel) >= limits::PENDING_REQUESTS {
            self.inflight.fetch_sub(1, Ordering::AcqRel);
            return reply(failure(
                ErrorCode::RateLimited,
                "too many pending broker requests",
            ));
        }

        let inflight = Arc::clone(&self.inflight);
        let reply: Reply = Box::new(move |outcome| {
            inflight.fetch_sub(1, Ordering::AcqRel);
            reply(outcome);
        });
        let queued = Queued {
            command,
            reply,
            deadline: Instant::now() + REQUEST_DEADLINE,
        };
        if let Err(mpsc::TrySendError::Full(queued) | mpsc::TrySendError::Disconnected(queued)) =
            self.sender.try_send(queued)
        {
            (queued.reply)(failure(
                ErrorCode::RateLimited,
                "too many pending broker requests",
            ));
        }
    }

    /// Runs one request and waits for its outcome, for the daemon's own discovery.
    pub(crate) fn call(&self, command: Command) -> Outcome {
        let read_only = is_read(&command);
        let (sender, receiver) = mpsc::channel();
        self.submit(
            command,
            Box::new(move |outcome| {
                let _ = sender.send(outcome);
            }),
        );

        receiver
            .recv_timeout(REQUEST_DEADLINE + Duration::from_secs(1))
            .unwrap_or_else(|_| lost(read_only))
    }
}

/// One request sent on the current connection.
struct Waiting {
    read: bool,
    reply: Reply,
    deadline: Instant,
}

/// Requests of one device connection, correlated by `<epoch>-<counter>`.
pub(crate) struct Exchange<'a> {
    requests: &'a Requests,
    epoch: String,
    counter: u64,
    waiting: HashMap<String, Waiting>,
}

impl<'a> Exchange<'a> {
    /// Starts a connection generation with a fresh epoch and marks the link up.
    pub(crate) fn start(requests: &'a Requests) -> Self {
        requests.up.store(true, Ordering::Release);

        Self {
            requests,
            epoch: new_epoch(),
            counter: 0,
            waiting: HashMap::new(),
        }
    }

    /// Sends every queued request; requests past their deadline are refused unsent.
    pub(crate) fn send_queued(&mut self, socket: &mut Socket) -> Result<(), String> {
        while let Ok(queued) = self.requests.receiver.try_recv() {
            if Instant::now() >= queued.deadline {
                (queued.reply)(failure(
                    ErrorCode::Unavailable,
                    "request deadline passed before it was sent",
                ));
                continue;
            }

            self.counter += 1;
            let id = format!("{}-{}", self.epoch, self.counter);
            let read = is_read(&queued.command);
            let frame = ClientFrame::Request {
                id: id.clone(),
                command: queued.command,
            };
            if let Err(error) = send(socket, &frame) {
                (queued.reply)(lost(read));
                return Err(error);
            }

            self.waiting.insert(
                id,
                Waiting {
                    read,
                    reply: queued.reply,
                    deadline: queued.deadline,
                },
            );
        }

        Ok(())
    }

    /// Routes one response to its request; responses of other epochs or finished requests are dropped.
    pub(crate) fn resolve(&mut self, id: &str, outcome: Outcome) {
        if let Some(waiting) = self.waiting.remove(id) {
            (waiting.reply)(outcome);
        }
    }

    /// Answers requests past their deadline as lost; a late response is then dropped.
    pub(crate) fn expire(&mut self) {
        let now = Instant::now();
        let expired: Vec<String> = self
            .waiting
            .iter()
            .filter(|(_, waiting)| now >= waiting.deadline)
            .map(|(id, _)| id.clone())
            .collect();

        for id in expired {
            if let Some(waiting) = self.waiting.remove(&id) {
                (waiting.reply)(lost(waiting.read));
            }
        }
    }
}

impl Drop for Exchange<'_> {
    /// Ends the generation: sent requests are lost, queued ones were never sent.
    fn drop(&mut self) {
        self.requests.up.store(false, Ordering::Release);

        for (_, waiting) in self.waiting.drain() {
            (waiting.reply)(lost(waiting.read));
        }

        while let Ok(queued) = self.requests.receiver.try_recv() {
            (queued.reply)(failure(
                ErrorCode::Unavailable,
                "device connection closed before the request was sent",
            ));
        }
    }
}
