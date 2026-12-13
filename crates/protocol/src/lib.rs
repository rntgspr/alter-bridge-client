//! Shared message, device lifecycle and notification protocol types.

use serde::{Deserialize, Serialize};

/// Size limits of the contract.
pub mod limits {
    /// Largest shared directory response in bytes.
    pub const DIRECTORY_RESPONSE_BYTES: usize = 1_048_576;
    /// Largest accepted HTTP request body, in bytes.
    pub const REQUEST_BODY_BYTES: usize = 1_048_576;

    /// Longest `message_id`, `thread`, or `in_reply_to`, in characters.
    pub const TOKEN_FIELD_CHARS: usize = 128;

    /// Longest identity `id`, in bytes.
    pub const IDENTITY_ID_BYTES: usize = 256;

    /// Longest binding `name`, in bytes.
    pub const BINDING_NAME_BYTES: usize = 128;

    /// Default and maximum inbox `limit`.
    pub const INBOX_LIMIT: u32 = 100;

    /// Content size after which an inbox response stops adding messages, in bytes.
    pub const INBOX_CONTENT_BYTES: usize = 4 * 1_048_576;

    /// Most `ack` entries in one read acknowledgement or inbox response.
    pub const ACK_ENTRIES: usize = 1000;

    /// First resend delay after a `ping_fail`, in seconds.
    pub const RESEND_DELAY_SECS: u64 = 5;

    /// Largest resend delay after repeated `ping_fail` frames, in seconds.
    pub const RESEND_DELAY_MAX_SECS: u64 = 60;

    /// Largest WebSocket frame in either direction, in bytes; covers a fully escaped inbox page.
    pub const WEBSOCKET_FRAME_BYTES: usize = 32 * 1_048_576;

    /// Largest frame accepted on a pre-credential WebSocket, in bytes.
    pub const BOOTSTRAP_FRAME_BYTES: usize = 4096;

    /// Most requests on one pre-credential WebSocket before the server closes it.
    pub const BOOTSTRAP_REQUESTS: usize = 4;

    /// Lifetime of one pre-credential WebSocket, in seconds.
    pub const BOOTSTRAP_SECS: u64 = 10;

    /// Most unanswered requests on one WebSocket or one local socket connection.
    pub const PENDING_REQUESTS: usize = 64;

    /// Server deadline for one WebSocket request, in seconds.
    pub const REQUEST_DEADLINE_SECS: u64 = 10;

    /// Largest newline-delimited JSON frame on the daemon Unix socket, in bytes.
    pub const IPC_FRAME_BYTES: usize = WEBSOCKET_FRAME_BYTES;

    /// Most concurrent local socket connections accepted by the daemon.
    pub const IPC_CONNECTIONS: usize = 32;

    /// CLI deadline for one daemon response, in seconds; exceeds the server deadline.
    pub const IPC_DEADLINE_SECS: u64 = 15;

    /// CLI deadline for connecting to the daemon socket before `daemon_unavailable`, in seconds.
    pub const IPC_CONNECT_SECS: u64 = 2;

    /// Longest `ping_fail.reason`, in bytes.
    pub const PING_FAIL_REASON_BYTES: usize = 256;

    /// Most pending notifications kept per recipient identity.
    pub const PENDING_NOTIFICATIONS: usize = 100;

    /// Interval between server WebSocket pings, in seconds.
    pub const WEBSOCKET_PING_SECS: u64 = 30;

    /// Length of the startup pairing code, in lowercase hexadecimal characters.
    pub const PAIRING_CODE_CHARS: usize = 6;

    /// Failed pairing code attempts accepted per sliding minute, across all clients.
    pub const PAIRING_FAILURES_PER_MINUTE: usize = 5;

    /// Most sessions in one daemon `advertise` frame.
    pub const ADVERTISED_SESSIONS: usize = 1000;

    /// Silence after which either WebSocket peer treats the connection as dead, in seconds.
    pub const PEER_SILENCE_SECS: u64 = 240;

    /// Longest device ID, in bytes.
    pub const DEVICE_ID_BYTES: usize = 128;

    /// Checks the pairing code form: exactly six lowercase hexadecimal characters.
    pub fn is_pairing_code(value: &str) -> bool {
        value.len() == PAIRING_CODE_CHARS
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }

    /// Validates a device label of lowercase alphanumeric segments separated by single hyphens.
    pub fn is_device_id(value: &str) -> bool {
        !value.is_empty()
            && value.len() <= DEVICE_ID_BYTES
            && value.split('-').all(|segment| {
                !segment.is_empty()
                    && segment
                        .bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
            })
    }

    /// Checks the private device bearer representation without accepting other credentials.
    pub fn is_device_token(value: &str) -> bool {
        value.len() == 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }

    /// Checks the canonical lowercase UUID-v4 disconnect key emitted by the server.
    pub fn is_disconnect_key(value: &str) -> bool {
        value.len() == 36
            && value.bytes().enumerate().all(|(index, byte)| match index {
                8 | 13 | 18 | 23 => byte == b'-',
                14 => byte == b'4',
                19 => matches!(byte, b'8' | b'9' | b'a' | b'b'),
                _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte),
            })
    }
}

/// One participating session with independent device and session presence.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectoryEntry {
    pub binding: Author,
    pub device_id: String,
    pub connected: bool,
    pub active: bool,
    #[serde(default)]
    pub held: bool,
}

/// Shared directory result of the `directory` command.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectoryResponse {
    pub sessions: Vec<DirectoryEntry>,
}

/// Credential issuance request; issuance alone does not claim the device label.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceConnectRequest {
    pub code: String,
    pub device_id: String,
}

/// One issuance response containing secrets that are never retained in plaintext server-side.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceConnectResponse {
    pub device_id: String,
    pub generation: u64,
    pub token: String,
    pub disconnect_key: String,
}

/// Device registration lifecycle, independent of the accepted notification socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceState {
    Issued,
    Active,
    Revoked,
}

/// A nonactivating credential status without any private material.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceStatusResponse {
    pub device_id: String,
    pub generation: u64,
    pub state: DeviceState,
    pub connected: bool,
}

/// Generation-specific revocation authenticated with the current pairing code and private key.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceDisconnectRequest {
    pub code: String,
    pub device_id: String,
    pub disconnect_key: String,
}

/// Stable acknowledgement returned again when the same generation's disconnect is retried.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceDisconnectResponse {
    pub revoked_generation: u64,
}

/// Durable participant key containing one opaque session ID.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub id: String,
}

/// Author snapshot stored with a message or registered to a device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Author {
    pub id: String,
    pub name: String,
}

/// Checks a display name: 1 to `BINDING_NAME_BYTES` bytes without control characters.
pub fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= limits::BINDING_NAME_BYTES
        && !name.chars().any(char::is_control)
}

impl Identity {
    /// Checks an opaque session ID: 1 to `IDENTITY_ID_BYTES` bytes without control characters.
    pub fn is_valid(&self) -> bool {
        !self.id.is_empty()
            && self.id.len() <= limits::IDENTITY_ID_BYTES
            && !self.id.chars().any(char::is_control)
    }
}

impl Author {
    /// Validates opaque session ID and display-name lengths and rejects control characters.
    pub fn is_valid(&self) -> bool {
        self.identity().is_valid() && is_valid_name(&self.name)
    }

    /// Returns the identity key of the author, without the display name.
    pub fn identity(&self) -> Identity {
        Identity {
            id: self.id.clone(),
        }
    }
}

/// Kind of a message, stored in its content frontmatter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageType {
    #[default]
    Message,
    Question,
    Result,
    Ack,
}

impl MessageType {
    /// Every message type, in wire order.
    pub const ALL: [MessageType; 4] = [
        MessageType::Message,
        MessageType::Question,
        MessageType::Result,
        MessageType::Ack,
    ];

    /// Returns the wire spelling of the message type.
    pub fn as_str(self) -> &'static str {
        match self {
            MessageType::Message => "message",
            MessageType::Question => "question",
            MessageType::Result => "result",
            MessageType::Ack => "ack",
        }
    }
}

/// Arguments of the `send` command, also used by the store after actor authorization.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendRequest {
    pub actor: Identity,
    pub to: Identity,
    pub message_id: String,
    #[serde(rename = "type", default)]
    pub message_type: MessageType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<String>,
    pub body: String,
}

/// Result of committing a message or reusing its idempotency record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendResponse {
    pub message_id: String,
    pub room: String,
    pub position: u64,
    pub ts: String,
    pub duplicate: bool,
}

/// One unread message's notice metadata, or no pending message; never an acknowledgement.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboxCheckResponse {
    pub ping: Option<Ping>,
}

/// Native hook registration, scoped to the authenticating device generation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceSessionRequest {
    pub id: String,
    pub name: String,
}

/// The registered actor and the device that owns it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceSessionResponse {
    pub actor: Identity,
    pub device_id: String,
}

/// Metadata-only prompt check for one registered actor.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceInboxCheckRequest {
    pub actor: Identity,
}

/// Bounded inbox retrieval or nonconsuming peek request.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InboxRequest {
    pub actor: Identity,
    pub limit: Option<u32>,
}

/// One pending message of an inbox response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboxMessage {
    pub room: String,
    pub position: u64,
    pub author: Author,
    pub content: String,
}

/// Consumed position of one room, as acknowledged or as returned by a read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AckEntry {
    pub room: String,
    pub position: u64,
}

/// Selected inbox page and its cursor boundary; inbox commits it before success, peek does not.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboxResponse {
    pub messages: Vec<InboxMessage>,
    pub ack: Vec<AckEntry>,
    pub more: bool,
}

/// Stable daemon metadata and the local identities currently active on it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonAdvertisement {
    pub id: String,
    pub name: String,
    pub sessions: Vec<Author>,
}

/// Distinguishes unread-message notices from server-authoritative status facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeKind {
    Message,
    Receipt,
}

/// Independent durable facts about one exact message and its original recipient.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReceiptFacts {
    pub recipient: Identity,
    pub sent_at: String,
    pub delivered_at: Option<String>,
    pub read_at: Option<String>,
}

/// Metadata-only message or receipt notice sent on the notification WebSocket.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ping {
    pub notice_kind: NoticeKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt: Option<ReceiptFacts>,
    pub notification_id: String,
    pub to: Identity,
    pub author: Author,
    pub message_id: String,
    pub message_type: MessageType,
    pub room: String,
    pub position: u64,
    pub replay: bool,
    /// Broker fact: the author is an assistant context bound to the recipient's own device.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub author_local_assistant: bool,
}

/// Wire protocol version sent in `hello` and every local request.
pub const PROTOCOL_VERSION: u32 = 1;

/// Checks a request ID: 1 to `TOKEN_FIELD_CHARS` characters without control characters.
pub fn is_request_id(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= limits::TOKEN_FIELD_CHARS
        && !value.chars().any(char::is_control)
}

/// Authority granted to one WebSocket after `hello`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdmissionMode {
    Bootstrap,
    Device,
}

/// Kind of a joined context; independent of its display name and native provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextType {
    /// A terminal coding agent; notices go through the device daemon.
    #[default]
    Cli,
    /// A desktop app chat; notices go through the device daemon.
    App,
    /// A named assistant; notices go to its callback subscription.
    Assistant,
}

/// One broker operation carried by a WebSocket or local request.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Health {},
    Ready {},
    Enroll {
        code: String,
        device_id: String,
    },
    Revoke {
        code: String,
        device_id: String,
        disconnect_key: String,
    },
    Status {},
    Directory {},
    Sessions {},
    Join {
        actor: Identity,
        name: String,
        #[serde(default)]
        context: ContextType,
    },
    Leave {
        actor: Identity,
    },
    Reconnect {
        actor: Identity,
        previous_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    Hold {
        actor: Identity,
    },
    Release {
        actor: Identity,
    },
    Send(SendRequest),
    Fetch {
        actor: Identity,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    Commit {
        actor: Identity,
        ack: Vec<AckEntry>,
    },
    InboxCheck {
        actor: Identity,
    },
}

impl Command {
    /// Reports whether a pre-credential WebSocket may run this operation.
    pub fn is_bootstrap(&self) -> bool {
        matches!(
            self,
            Command::Health {}
                | Command::Ready {}
                | Command::Enroll { .. }
                | Command::Revoke { .. }
        )
    }
}

/// Result or error of one request.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok(serde_json::Value),
    Error(ErrorDetail),
}

/// Operation sent from a CLI client to the daemon over the Unix socket.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum LocalCommand {
    Enroll {
        server_url: String,
        code: String,
        device_id: String,
    },
    DaemonStatus {},
    #[serde(untagged)]
    Broker(Command),
}

/// One newline-delimited JSON request on the daemon Unix socket.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalRequest {
    pub version: u32,
    pub id: String,
    pub command: LocalCommand,
    /// Native chat session ID from the calling CLI's environment; evidence only, never trusted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_session: Option<String>,
}

/// One newline-delimited JSON response on the daemon Unix socket.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalResponse {
    pub id: String,
    #[serde(flatten)]
    pub outcome: Outcome,
}

/// Frame sent by the server on the device WebSocket.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerFrame {
    Welcome {
        version: u32,
        mode: AdmissionMode,
    },
    Response {
        id: String,
        #[serde(flatten)]
        outcome: Outcome,
    },
    Ping(Ping),
    Error {
        code: ErrorCode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        notification_id: Option<String>,
    },
}

/// Frame sent by the daemon on the notification WebSocket.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ClientFrame {
    Hello {
        version: u32,
    },
    Request {
        id: String,
        command: Command,
    },
    Advertise {
        daemon: DaemonAdvertisement,
    },
    PingAck {
        notification_id: String,
    },
    PingFail {
        notification_id: String,
        reason: String,
    },
}

/// Error code of a non-2xx response or of a WebSocket error frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidRequest,
    Unauthenticated,
    Forbidden,
    IdempotencyConflict,
    PayloadTooLarge,
    Internal,
    Unavailable,
    IdentityConflict,
    RateLimited,
    NotFound,
    DeviceExists,
    DeviceBusy,
    DeviceNotActive,
    DeviceRevoked,
    GenerationMismatch,
    UnsupportedVersion,
    DaemonUnavailable,
    UnknownOutcome,
}

/// Body of every non-2xx response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: ErrorDetail,
}

/// Code and public description of an error.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorDetail {
    pub code: ErrorCode,
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Parses one JSON value into a protocol type, panicking on mismatch.
    fn parse<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> T {
        serde_json::from_value(value).expect("valid frame")
    }

    /// Checks the version handshake frames.
    #[test]
    fn hello_and_welcome_round_trip() {
        let hello: ClientFrame = parse(json!({"type": "hello", "version": PROTOCOL_VERSION}));
        assert!(matches!(
            hello,
            ClientFrame::Hello {
                version: PROTOCOL_VERSION
            }
        ));

        let welcome = ServerFrame::Welcome {
            version: PROTOCOL_VERSION,
            mode: AdmissionMode::Bootstrap,
        };
        let value = serde_json::to_value(&welcome).unwrap();
        assert_eq!(
            value,
            json!({"type": "welcome", "version": 1, "mode": "bootstrap"})
        );
    }

    /// Checks request correlation and operation decoding.
    #[test]
    fn request_frame_carries_id_and_operation() {
        let frame: ClientFrame = parse(json!({
            "type": "request",
            "id": "r-1",
            "command": {"op": "commit", "actor": {"id": "a"}, "ack": [{"room": "x", "position": 3}]}
        }));
        let ClientFrame::Request { id, command } = frame else {
            panic!("request frame expected");
        };
        assert_eq!(id, "r-1");
        assert!(matches!(command, Command::Commit { ref ack, .. } if ack.len() == 1));
        assert!(!command.is_bootstrap());
    }

    /// Checks that unknown operations and fields are refused.
    #[test]
    fn unknown_operation_and_fields_are_refused() {
        let unknown = serde_json::from_value::<Command>(json!({"op": "mcp_tool"}));
        assert!(unknown.is_err());

        let extra = serde_json::from_value::<Command>(json!({"op": "health", "x": 1}));
        assert!(extra.is_err());
    }

    /// Checks the pre-credential operation allowlist.
    #[test]
    fn bootstrap_permits_only_pairing_and_health() {
        let allowed = [
            json!({"op": "health"}),
            json!({"op": "ready"}),
            json!({"op": "enroll", "code": "abc123", "device_id": "mac"}),
            json!({"op": "revoke", "code": "abc123", "device_id": "mac", "disconnect_key": "k"}),
        ];
        for value in allowed {
            assert!(parse::<Command>(value).is_bootstrap());
        }

        let denied = [
            json!({"op": "directory"}),
            json!({"op": "fetch", "actor": {"id": "a"}}),
            json!({"op": "join", "actor": {"id": "a"}, "name": "n"}),
            json!({"op": "send", "actor": {"id": "a"}, "to": {"id": "b"}, "message_id": "m", "body": "x"}),
        ];
        for value in denied {
            assert!(!parse::<Command>(value).is_bootstrap());
        }
    }

    /// Checks the result and error response shapes.
    #[test]
    fn response_outcome_is_result_or_error() {
        let ok = ServerFrame::Response {
            id: "r-1".into(),
            outcome: Outcome::Ok(json!({"status": "ok"})),
        };
        assert_eq!(
            serde_json::to_value(&ok).unwrap(),
            json!({"type": "response", "id": "r-1", "ok": {"status": "ok"}})
        );

        let failed: ServerFrame = parse(json!({
            "type": "response",
            "id": "r-2",
            "error": {"code": "idempotency_conflict", "message": "changed payload"}
        }));
        assert!(matches!(
            failed,
            ServerFrame::Response {
                outcome: Outcome::Error(ErrorDetail {
                    code: ErrorCode::IdempotencyConflict,
                    ..
                }),
                ..
            }
        ));
    }

    /// Checks the wire spelling of transport error codes.
    #[test]
    fn new_error_codes_use_snake_case() {
        for (code, text) in [
            (ErrorCode::UnsupportedVersion, "unsupported_version"),
            (ErrorCode::DaemonUnavailable, "daemon_unavailable"),
            (ErrorCode::UnknownOutcome, "unknown_outcome"),
        ] {
            assert_eq!(serde_json::to_value(code).unwrap(), json!(text));
        }
    }

    /// Checks local socket request and response shapes.
    #[test]
    fn local_request_wraps_broker_and_daemon_commands() {
        let enroll: LocalRequest = parse(json!({
            "version": 1,
            "id": "c-1",
            "command": {"op": "enroll", "server_url": "wss://h/device/ws", "code": "abc123", "device_id": "mac"}
        }));
        assert!(matches!(enroll.command, LocalCommand::Enroll { .. }));

        let broker: LocalRequest = parse(json!({
            "version": 1,
            "id": "c-2",
            "command": {"op": "fetch", "actor": {"id": "a"}, "limit": 10}
        }));
        assert!(matches!(
            broker.command,
            LocalCommand::Broker(Command::Fetch { .. })
        ));

        let reply = LocalResponse {
            id: "c-2".into(),
            outcome: Outcome::Error(ErrorDetail {
                code: ErrorCode::DaemonUnavailable,
                message: "daemon is not running".into(),
            }),
        };
        assert_eq!(
            serde_json::to_value(&reply).unwrap(),
            json!({"id": "c-2", "error": {"code": "daemon_unavailable", "message": "daemon is not running"}})
        );
    }

    /// Checks request ID validation.
    #[test]
    fn request_ids_are_bounded_tokens() {
        assert!(is_request_id("c-0f3a"));
        assert!(!is_request_id(""));
        assert!(!is_request_id("bad\nid"));
        assert!(!is_request_id(&"x".repeat(limits::TOKEN_FIELD_CHARS + 1)));
    }

    /// Checks that frame and deadline limits are consistent.
    #[test]
    fn frame_limits_cover_largest_inbox_page() {
        assert!(limits::WEBSOCKET_FRAME_BYTES > 6 * limits::INBOX_CONTENT_BYTES);
        assert_eq!(limits::IPC_FRAME_BYTES, limits::WEBSOCKET_FRAME_BYTES);
        assert!(limits::BOOTSTRAP_FRAME_BYTES < limits::REQUEST_BODY_BYTES);
        assert!(limits::IPC_DEADLINE_SECS > limits::REQUEST_DEADLINE_SECS);
    }
}
