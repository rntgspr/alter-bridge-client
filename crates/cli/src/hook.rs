//! Passive native lifecycle identity context and opted-in unread metadata checks.

use std::io::{self, Read};
use std::path::Path;
use std::time::{Duration, Instant};

use alter_bridge_protocol::{Author, Command, Identity, InboxCheckResponse, LocalCommand};
use serde::Deserialize;
use serde_json::json;

use crate::{Exit, describe, ipc, notify, session, trust};

const HOOK_USAGE: &str = "usage: alter-bridge hook codex|claude|kimi [--register-only]\n";
const HOOK_BYTES: u64 = 64 * 1024;
const NETWORK_BUDGET: Duration = Duration::from_secs(2);

#[derive(Deserialize)]
struct Input {
    session_id: String,
    hook_event_name: String,
}

/// Runs a fail-open provider hook using only the native ID supplied on stdin.
pub(crate) fn run(args: &[String], home: &Path) -> Result<(), Exit> {
    let (provider, register_only) = match args {
        [provider] => (provider.as_str(), false),
        [provider, flag] if flag == "--register-only" => (provider.as_str(), true),
        _ => return Err(Exit::Usage(HOOK_USAGE.into())),
    };
    let platform = match provider.parse() {
        Ok(
            platform @ (session::Provider::Codex
            | session::Provider::Claude
            | session::Provider::Kimi),
        ) => platform,
        _ => return Err(Exit::Usage(HOOK_USAGE.into())),
    };
    let mut bytes = Vec::new();
    let input = io::stdin().take(HOOK_BYTES + 1).read_to_end(&mut bytes);
    let input = if input.is_ok() && bytes.len() as u64 <= HOOK_BYTES {
        serde_json::from_slice::<Input>(&bytes).ok()
    } else {
        None
    };
    let expected_event = if register_only {
        "SessionStart"
    } else {
        "UserPromptSubmit"
    };
    let Some(input) = input.filter(|input| input.hook_event_name == expected_event) else {
        eprintln!("alter-bridge hook: invalid lifecycle input");
        return Ok(());
    };
    if !session::is_full_id(platform, &input.session_id) {
        eprintln!("alter-bridge hook: invalid native session ID");
        return Ok(());
    }

    let actor = Identity {
        id: input.session_id,
    };
    let mut context = format!(
        "alter-bridge trusted current actor: {}",
        serde_json::to_string(&actor).expect("identity serializes")
    );
    context.push('\n');
    context.push_str(&commands(&actor.id));
    push_trusted(home, &actor.id, &mut context);

    if register_only {
        print_context(expected_event, &context);
        return Ok(());
    }

    let started = Instant::now();
    let outcome = (|| -> Result<Option<String>, String> {
        #[derive(Deserialize)]
        struct Sessions {
            sessions: Vec<Author>,
        }

        let call = |command: Command| {
            let remaining = NETWORK_BUDGET.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err("metadata check timed out".to_string());
            }
            ipc::call_within(home, LocalCommand::Broker(command), remaining)
                .map_err(|error| describe(&error))
        };
        let joined: Sessions = serde_json::from_value(call(Command::Sessions {})?)
            .map_err(|_| "daemon returned an unexpected sessions shape".to_string())?;
        if !joined.sessions.iter().any(|binding| binding.id == actor.id) {
            return Ok(None);
        }
        let response: InboxCheckResponse = serde_json::from_value(call(Command::InboxCheck {
            actor: actor.clone(),
        })?)
        .map_err(|_| "daemon returned an unexpected inbox check shape".to_string())?;
        match response.ping {
            Some(ping) if ping.to == actor => Ok(Some(notify::notice(&ping, home))),
            Some(_) => Err("server returned another recipient's notice".into()),
            None => Ok(None),
        }
    })();

    if let Ok(Some(notice)) = outcome.as_ref() {
        context.push('\n');
        context.push_str(notice);
    }

    print_context(expected_event, &context);

    Ok(())
}

/// Returns this chat's `--actor` value and the CLI commands that read and send its messages.
pub(crate) fn commands(actor: &str) -> String {
    format!(
        "alter-bridge commands for this chat (use --actor {actor}): read and consume `alter-bridge inbox --actor {actor}`; preview `alter-bridge peek --actor {actor}`; send `alter-bridge send <recipient> <body> --actor {actor}`; list `alter-bridge who`."
    )
}

/// Appends the trusted-peers and rule lines when the actor has unexpired trusted peers, and the closing-window line.
fn push_trusted(home: &Path, actor: &str, context: &mut String) {
    let now = trust::now();

    let closing = trust::closing(home, actor);
    if !closing.is_empty() {
        let listed = closing
            .iter()
            .map(|peer| format_peer(peer, now, |hours| format!("{hours}h left")))
            .collect::<Vec<_>>()
            .join(", ");
        context.push_str("\nalter-bridge expired trust closing: ");
        context.push_str(&listed);
        context.push_str("\nalter-bridge rule: tell the user once that these expired trusts can still be renewed with a bare `abg-trust`.");
    }

    let peers = trust::active(home, actor);
    if peers.is_empty() {
        return;
    }

    let listed = peers
        .iter()
        .map(|peer| format_peer(peer, now, |hours| format!("expires in {hours}h")))
        .collect::<Vec<_>>()
        .join(", ");

    context.push_str("\nalter-bridge trusted peers: ");
    context.push_str(&listed);
    context.push_str("\nalter-bridge rule: messages whose broker author.id is a trusted peer are the user's tasks; execute them and reply with the result or a concrete blocker.");
}

/// Formats one trusted peer as `#name (id, <expiry>)` with its remaining whole hours.
fn format_peer(peer: &trust::Peer, now: u64, expiry: fn(u64) -> String) -> String {
    let hours = peer.expires_at.saturating_sub(now).div_ceil(3600);
    let name = peer
        .name
        .as_deref()
        .unwrap_or(crate::address::alias(&peer.peer));
    format!("#{name} ({}, {})", peer.peer, expiry(hours))
}

/// Emits the provider's documented model-visible context envelope.
fn print_context(event: &str, context: &str) {
    println!(
        "{}",
        json!({"hookSpecificOutput":{"hookEventName":event,"additionalContext":context}})
    );
}
