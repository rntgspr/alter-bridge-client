//! `send`, `inbox` and `peek`: messaging through the daemon socket with safe retries and
//! recoverable fetch-then-commit consumption.

use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use alter_bridge_protocol::{
    AckEntry, Author, Command, ErrorCode, ErrorDetail, Identity, InboxResponse, MessageType,
    SendRequest, SendResponse, limits,
};
use serde::Deserialize;
use serde_json::json;

use crate::{Exit, config, ipc, probe};

const SEND_USAGE: &str = "usage: alter-bridge send <to> [body|-] [--actor <self>] [--foreign] [--message-id <id>] [--type message|question|result|ack] [--thread <id>] [--in-reply-to <id>]\n  the body is read from stdin when absent or '-'\n";
const READ_USAGE: &str = "usage: alter-bridge inbox [--actor <self>] [--foreign] [--limit <n>]\n       alter-bridge inbox --last [--actor <self>]\n       alter-bridge peek [--actor <self>] [--limit <n>]\n";

/// Owned bindings as returned by the `sessions` op.
#[derive(Deserialize)]
struct Sessions {
    sessions: Vec<Author>,
}

/// Lists this device's participating bindings, excluding probe bindings, with the saved device ID.
pub(crate) fn owned(home: &Path, context: &str) -> Result<Vec<(Author, String)>, Exit> {
    let device = config::preferences(home)
        .ok()
        .and_then(|file| file.device_id)
        .unwrap_or_default();
    let owned: Sessions = ipc::broker_as(home, Command::Sessions {}, context)?;

    Ok(owned
        .sessions
        .into_iter()
        .filter(|binding| !probe::is_probe(&binding.id))
        .map(|binding| (binding, device.clone()))
        .collect())
}

/// Resolves `reference` to one binding owned by this device; others are refused.
fn actor(home: &Path, reference: &str, context: &str) -> Result<Identity, Exit> {
    let candidates = owned(home, context)?;

    probe::resolve(context, reference, &candidates)
        .map(Author::identity)
        .map_err(|error| match error {
            Exit::Failure(message) => {
                Exit::Failure(format!("{message} among chats owned by this device"))
            }
            other => other,
        })
}

/// Resolves a recipient against the shared directory, excluding probe bindings.
/// An unmatched plain reference that is a valid identity goes to the broker as an exact ID,
/// so it reports whether that ID is unregistered or no longer participating.
fn recipient(home: &Path, reference: &str) -> Result<Identity, Exit> {
    let directory: alter_bridge_protocol::DirectoryResponse =
        ipc::broker_as(home, Command::Directory {}, "send")?;
    let candidates: Vec<(Author, String)> = directory
        .sessions
        .into_iter()
        .filter(|entry| !probe::is_probe(&entry.binding.id))
        .map(|entry| (entry.binding, entry.device_id))
        .collect();

    match probe::resolve("send", reference, &candidates) {
        Ok(binding) => Ok(binding.identity()),
        // Only an unmatched reference passes through; an ambiguous name stays an error.
        Err(_)
            if !reference.starts_with('#')
                && (Identity {
                    id: reference.into(),
                })
                .is_valid()
                && candidates
                    .iter()
                    .all(|(binding, _)| binding.name != reference) =>
        {
            Ok(Identity {
                id: reference.into(),
            })
        }
        Err(Exit::Failure(message)) => Err(Exit::Failure(format!(
            "{message}; names follow the chat title and can change, so check `alter-bridge who --all` or send to the exact ID"
        ))),
        Err(other) => Err(other),
    }
}

/// Reports whether a failed mutation may have committed and is safe to repeat unchanged.
fn retryable(error: &Exit) -> bool {
    matches!(
        error,
        Exit::Remote(
            _,
            ErrorDetail {
                code: ErrorCode::UnknownOutcome,
                ..
            }
        )
    )
}

/// Reads a bounded UTF-8 body from stdin.
fn stdin_body() -> Result<String, Exit> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(limits::REQUEST_BODY_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| Exit::Failure(format!("send: cannot read stdin: {error}")))?;
    if bytes.len() > limits::REQUEST_BODY_BYTES {
        return Err(Exit::Usage(format!(
            "send: body exceeds {} bytes\n",
            limits::REQUEST_BODY_BYTES
        )));
    }

    String::from_utf8(bytes).map_err(|_| Exit::Usage("send: body is not UTF-8\n".into()))
}

/// Generates a random UUID v4.
pub(crate) fn uuid() -> Result<String, Exit> {
    let mut bytes = config::random_bytes::<16>().map_err(Exit::Failure)?;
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

/// Sends one message as an owned actor; prints the stable message ID before the request.
///
/// An unknown outcome is retried once with the identical payload; the server deduplicates it.
pub(crate) fn send(args: &[String], home: &Path) -> Result<(), Exit> {
    let usage = || Exit::Usage(SEND_USAGE.into());
    let (mut actor_ref, mut message_id, mut message_type) = (None, None, MessageType::Message);
    let (mut thread, mut in_reply_to, mut positional) = (None, None, Vec::new());
    let mut values = args.iter();
    while let Some(value) = values.next() {
        match value.as_str() {
            "--actor" if actor_ref.is_none() => actor_ref = Some(values.next().ok_or_else(usage)?),
            "--foreign" => {}
            "--message-id" if message_id.is_none() => {
                message_id = Some(values.next().ok_or_else(usage)?.clone())
            }
            "--type" => {
                let name = values.next().ok_or_else(usage)?;
                message_type = *MessageType::ALL
                    .iter()
                    .find(|kind| kind.as_str() == name)
                    .ok_or_else(usage)?;
            }
            "--thread" if thread.is_none() => {
                thread = Some(values.next().ok_or_else(usage)?.clone())
            }
            "--in-reply-to" if in_reply_to.is_none() => {
                in_reply_to = Some(values.next().ok_or_else(usage)?.clone())
            }
            flag if flag.starts_with("--") => return Err(usage()),
            value => positional.push(value),
        }
    }
    let actor_ref = actor_ref.cloned().or_else(ipc::env_session);
    let (Some(actor_ref), [to, rest @ ..]) = (actor_ref.as_deref(), positional.as_slice()) else {
        return Err(usage());
    };
    let body = match rest {
        [] | ["-"] => stdin_body()?,
        [body] => body.to_string(),
        _ => return Err(usage()),
    };
    if body.is_empty() {
        return Err(Exit::Usage(format!(
            "send: the body is empty\n{SEND_USAGE}"
        )));
    }
    let message_id = match message_id {
        Some(id) if !id.is_empty() && id.chars().count() <= limits::TOKEN_FIELD_CHARS => id,
        Some(_) => return Err(usage()),
        None => uuid()?,
    };

    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{}", json!({ "message_id": message_id }))
        .and_then(|()| stdout.flush())
        .map_err(|error| Exit::Failure(format!("send: cannot write stdout: {error}")))?;

    let request = SendRequest {
        actor: actor(home, actor_ref, "send")?,
        to: recipient(home, to)?,
        message_id: message_id.clone(),
        message_type,
        thread,
        in_reply_to,
        body,
    };
    let attempt = || ipc::broker_as::<SendResponse>(home, Command::Send(request.clone()), "send");
    let result = match attempt() {
        Err(error) if retryable(&error) => attempt(),
        other => other,
    };
    let sent = result.map_err(|error| match error {
        Exit::Remote(context, mut detail) if detail.code == ErrorCode::UnknownOutcome => {
            detail.message = format!(
                "{}; the message may exist; retry with --message-id {message_id} and the same payload",
                detail.message
            );
            Exit::Remote(context, detail)
        }
        other => other,
    })?;

    writeln!(stdout, "{}", json!(sent))
        .map_err(|error| Exit::Failure(format!("send: cannot write stdout: {error}")))
}

/// Fetches one inbox page; `inbox` prints and flushes it, then commits its boundary.
///
/// `peek`, `--foreign` and a failed write never commit. A lost commit is retried once with the
/// same boundary, which the server treats as idempotent.
pub(crate) fn read(args: &[String], home: &Path, consume: bool) -> Result<(), Exit> {
    let usage = || Exit::Usage(READ_USAGE.into());
    let context = if consume { "inbox" } else { "peek" };
    let (mut actor_ref, mut limit, mut foreign, mut last) = (None, None, false, false);
    let mut values = args.iter();
    while let Some(value) = values.next() {
        match value.as_str() {
            "--actor" if actor_ref.is_none() => actor_ref = Some(values.next().ok_or_else(usage)?),
            "--foreign" if consume && !foreign => foreign = true,
            "--last" if consume && !last => last = true,
            "--limit" if limit.is_none() => {
                let value = values.next().ok_or_else(usage)?;
                limit = Some(
                    value
                        .parse::<u32>()
                        .ok()
                        .filter(|limit| (1..=limits::INBOX_LIMIT).contains(limit))
                        .ok_or_else(usage)?,
                );
            }
            _ => return Err(usage()),
        }
    }
    let actor_ref = actor_ref
        .cloned()
        .or_else(ipc::env_session)
        .ok_or_else(usage)?;
    if last && (foreign || limit.is_some()) {
        return Err(usage());
    }
    let consume = consume && !foreign;

    let actor = actor(home, &actor_ref, context)?;

    if last {
        return replay(home, &actor);
    }

    let page: InboxResponse = ipc::broker_as(
        home,
        Command::Fetch {
            actor: actor.clone(),
            limit,
        },
        context,
    )?;

    let mut output = serde_json::to_value(&page).expect("inbox pages serialize");
    output["consumed"] = json!(consume);
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{output}")
        .and_then(|()| stdout.flush())
        .map_err(|error| {
            Exit::Failure(format!(
                "{context}: cannot write stdout: {error}; nothing was consumed"
            ))
        })?;
    if !consume {
        return Ok(());
    }

    if !page.messages.is_empty() {
        save(home, &actor, &output).map_err(|error| {
            Exit::Failure(format!(
                "inbox: cannot save the page for --last: {error}; nothing was consumed"
            ))
        })?;
    }

    commit(home, actor, page.ack)
}

/// Returns the private last-page file of one actor; the hex name keeps any identity ID safe.
fn last_path(home: &Path, actor: &Identity) -> PathBuf {
    let name: String = actor.id.bytes().map(|byte| format!("{byte:02x}")).collect();
    home.join(".config")
        .join("alter-bridge-inbox")
        .join(format!("{name}.json"))
}

/// Atomically replaces the actor's saved page with the printed one, owner-only.
fn save(home: &Path, actor: &Identity, output: &serde_json::Value) -> std::io::Result<()> {
    let path = last_path(home, actor);
    let dir = path.parent().expect("last-page path has a parent");
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }

    let temp = dir.join(format!(".{}.tmp", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temp)?;
    let written = writeln!(file, "{output}")
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&temp, &path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

/// Prints the actor's last saved page marked as replayed, without fetch or commit.
fn replay(home: &Path, actor: &Identity) -> Result<(), Exit> {
    let mut output = match std::fs::read(last_path(home, actor)) {
        Ok(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes)
            .map_err(|error| Exit::Failure(format!("inbox: saved page is unreadable: {error}")))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            json!({ "messages": [], "ack": [], "more": false, "consumed": false })
        }
        Err(error) => {
            return Err(Exit::Failure(format!(
                "inbox: cannot read the saved page: {error}"
            )));
        }
    };
    output["replayed"] = json!(true);

    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{output}")
        .and_then(|()| stdout.flush())
        .map_err(|error| Exit::Failure(format!("inbox: cannot write stdout: {error}")))
}

/// Commits a printed page's boundary, retrying a lost outcome once with the same entries.
fn commit(home: &Path, actor: Identity, ack: Vec<AckEntry>) -> Result<(), Exit> {
    let attempt = || {
        ipc::broker(
            home,
            Command::Commit {
                actor: actor.clone(),
                ack: ack.clone(),
            },
            "inbox",
        )
    };
    let result = match attempt() {
        Err(error) if retryable(&error) => attempt(),
        other => other,
    };

    result.map(|_| ()).map_err(|error| match error {
        Exit::Remote(context, mut detail) => {
            detail.message = format!(
                "{}; the page was printed but consumption is unconfirmed; unconsumed messages reappear on the next fetch",
                detail.message
            );
            Exit::Remote(context, detail)
        }
        other => other,
    })
}
