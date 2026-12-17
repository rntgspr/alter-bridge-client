//! Local device lifecycle, daemon-routed messaging, native setup and metadata-only notifications.

mod address;
mod config;
mod connect;
mod daemon;
#[cfg(test)]
mod daemon_tests;
mod doctor;
mod hold;
mod hook;
mod ipc;
mod kimi;
mod launchd;
mod message;
mod notify;
mod opencode;
mod probe;
mod session;
mod setup;
mod transport;
mod trust;
mod who;

use std::path::PathBuf;
use std::process::ExitCode;

use alter_bridge_protocol::{ErrorCode, ErrorDetail};

const USAGE: &str = "usage: alter-bridge <command> [args]
  alter-bridge --version  print the client package version
commands:
  daemon  manage device WebSocket (run | status | stop | restart | install | uninstall)
  send <to> [body|-] [--actor <self>] [--foreign] [--message-id <id>] [--type message|question|result|ack] [--thread <id>] [--in-reply-to <id>]
        body from the argument, or from stdin when absent or '-'; prints {message_id} first, then the result
  inbox [--actor <self>] [--foreign] [--limit <n>]  fetch, print, then consume (--foreign never consumes)
  peek [--actor <self>] [--limit <n>]  fetch and print without consuming
  connect device [url] [--hexid <six lowercase hex>] [--id <device>]
  connect context --provider codex|claude|kimi|opencode --id <native-id> --name <friendly-name> [--status]
  disconnect device --hexid <six lowercase hex> [--id <saved-device>]
  disconnect context --id <native-id>
  reconnect context --provider codex|claude|kimi|opencode --previous-id <old-id> --id <new-native-id> [--name <friendly-name>]
  reconnect context --provider codex|claude|kimi|opencode --id <new-native-id> --name <friendly-name>
        with auto_reconnect (default true): leave this device's other chats with that name, then join
  config codex|claude|kimi [--assets /absolute/package-root]  preview and install native hooks and skills
  config opencode  preview and record daemon-managed OpenCode integration
  config show  print saved local preferences without secrets (offline)
  config auto-reconnect [true|false]  print or set name-based reconnect without confirmation
  doctor  inspect local setup and nonactivating broker state (0 observed healthy, 1 attention, 2 invocation)
  who [--all]  list participating broker sessions (connected devices by default)
  hook codex|claude|kimi [--register-only]  native lifecycle hook
  hold <actor>  hold an owned context (no wake-ups until release)
  release <actor>  release a held owned context
  probe <actor> [message] [--local] [--async]  send a no-reply wake-up test (--local rings this device only, no broker write)
  trust grant|revoke|list --id <self> [--peer <id>] [--name <name>]  local peer trust (7 days)

Every broker operation goes through the local daemon socket; the CLI never starts the daemon.
<self> is an exact ID, name or device::name of a chat owned by this device; it is a caller
assertion. --foreign marks a chat other than the calling one: its reads never consume.
exit: 0 ok, 1 refused or failed, 2 usage, 3 daemon_unavailable, 4 unknown_outcome
";

/// How a command ends when it does not succeed.
pub enum Exit {
    /// Wrong invocation: the text is printed as is and the process exits 2.
    Usage(String),
    /// Refusal or failure: the text is printed after `alter-bridge: ` and the process exits 1.
    Failure(String),
    /// Daemon or broker error under a context: exit 3 for `daemon_unavailable`, 4 for
    /// `unknown_outcome`, 1 otherwise.
    Remote(String, ErrorDetail),
}

impl Exit {
    /// Returns the printable text of any exit, without the program prefix.
    pub fn text(self) -> String {
        match self {
            Exit::Usage(text) | Exit::Failure(text) => text,
            Exit::Remote(context, error) => format!("{context}: {}", describe(&error)),
        }
    }
}

/// Renders a protocol error as `<code>: <message>` with control characters removed.
pub(crate) fn describe(error: &ErrorDetail) -> String {
    let code = serde_json::to_value(error.code)
        .ok()
        .and_then(|code| code.as_str().map(str::to_owned))
        .unwrap_or_else(|| "internal".into());

    format!("{code}: {}", who::safe(&error.message))
}

/// Returns the user's home, the root of the configuration, state, and provider stores.
fn home() -> Result<PathBuf, Exit> {
    match std::env::var_os("HOME") {
        Some(home) if !home.is_empty() && home != "/" => Ok(PathBuf::from(home)),
        _ => Err(Exit::Failure(
            "HOME must name the user's home directory".to_string(),
        )),
    }
}

/// Dispatches operator commands without reading obsolete client credentials.
fn dispatch(args: &[String]) -> Result<(), Exit> {
    let Some((command, rest)) = args.split_first() else {
        return Err(Exit::Usage(USAGE.to_string()));
    };

    if command == "--version" {
        if !rest.is_empty() {
            return Err(Exit::Usage(USAGE.to_string()));
        }

        println!("alter-bridge {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let home = home()?;

    match command.as_str() {
        "daemon" => daemon::run(rest, &home),
        "connect" => match rest.split_first() {
            Some((mode, args)) if mode == "device" => connect::run(args, &home),
            Some((mode, args)) if mode == "context" => connect::context(args, &home, false),
            _ => Err(Exit::Usage(USAGE.into())),
        },
        "disconnect" => match rest.split_first() {
            Some((mode, args)) if mode == "device" => connect::disconnect(args, &home),
            Some((mode, args)) if mode == "context" => connect::context(args, &home, true),
            _ => Err(Exit::Usage(USAGE.into())),
        },
        "reconnect" => match rest.split_first() {
            Some((mode, args)) if mode == "context" => connect::reconnect(args, &home),
            _ => Err(Exit::Usage(USAGE.into())),
        },
        "config" if rest.first().is_some_and(|mode| mode == "auto-reconnect") => {
            config::auto_reconnect(&rest[1..], &home)
        }
        "config" if rest.first().is_some_and(|mode| mode == "show") => {
            config::show(&rest[1..], &home)
        }
        "config" => setup::run(rest, &home),
        "send" => message::send(rest, &home),
        "inbox" => message::read(rest, &home, true),
        "peek" => message::read(rest, &home, false),
        "doctor" => doctor::run(rest, &home),
        "who" => who::run(rest, &home),
        "hook" => hook::run(rest, &home),
        "hold" | "release" => hold::run(command, rest, &home),
        "probe" => probe::run(rest, &home),
        "trust" => trust::run(rest, &home),
        "-h" | "--help" | "help" => {
            print!("{USAGE}");
            Ok(())
        }
        unknown => Err(Exit::Usage(format!(
            "alter-bridge: unknown command {unknown:?}\n{USAGE}"
        ))),
    }
}

/// Runs the requested command and maps its outcome to the process exit code.
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();

    match dispatch(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(Exit::Usage(text)) => {
            eprint!("{text}");
            ExitCode::from(2)
        }
        Err(Exit::Failure(message)) => {
            eprintln!("alter-bridge: {message}");
            ExitCode::FAILURE
        }
        Err(Exit::Remote(context, error)) => {
            eprintln!("alter-bridge: {context}: {}", describe(&error));
            match error.code {
                ErrorCode::DaemonUnavailable => ExitCode::from(3),
                ErrorCode::UnknownOutcome => ExitCode::from(4),
                _ => ExitCode::FAILURE,
            }
        }
    }
}
