//! Saves issued device credentials before use and clears them only after acknowledged revocation.

use std::path::Path;

use std::time::{Duration, Instant};

use alter_bridge_protocol::{
    Command, ContextType, DeviceDisconnectResponse, DeviceSessionResponse, DeviceState,
    DeviceStatusResponse, Identity, LocalCommand, limits,
};

use crate::{Exit, config, ipc, session::Provider, setup, trust};

/// How long `connect device` waits for the daemon's accepted device connection.
const PRESENCE_WAIT: Duration = Duration::from_secs(10);

const CONNECT_USAGE: &str = "usage: alter-bridge connect device [url] [--hexid <six lowercase hex>] [--id <device>]\nSaved credentials are reused before issuance. Missing URL/hexid requires the device skill.\n";
const DISCONNECT_USAGE: &str = "usage: alter-bridge disconnect device --hexid <six lowercase hex> [--id <saved-device>]\n--id defaults to the saved device ID. The private disconnect key is read from the saved configuration.\n";

/// Parses one optional URL and nonduplicated named arguments without reflecting private input.
fn arguments(
    args: &[String],
    disconnect: bool,
) -> Result<(Option<&str>, Option<&str>, Option<&str>), Exit> {
    let usage = if disconnect {
        DISCONNECT_USAGE
    } else {
        CONNECT_USAGE
    };
    let (mut url, mut code, mut id) = (None, None, None);
    let mut args = args.iter();

    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--hexid" if code.is_none() => {
                code = Some(
                    args.next()
                        .ok_or_else(|| Exit::Usage(usage.into()))?
                        .as_str(),
                );
            }
            "--id" if id.is_none() => {
                id = Some(
                    args.next()
                        .ok_or_else(|| Exit::Usage(usage.into()))?
                        .as_str(),
                );
            }
            value if !disconnect && !value.starts_with('-') && url.is_none() => url = Some(value),
            _ => return Err(Exit::Usage(usage.into())),
        }
    }
    if code.is_some_and(|code| !limits::is_pairing_code(code)) {
        return Err(Exit::Usage(
            "hexid must contain six lowercase hexadecimal characters\n".into(),
        ));
    }
    if id.is_some_and(|id| !limits::is_device_id(id)) {
        return Err(Exit::Usage(format!(
            "device ID must be {}\n",
            format_args!(
                "lowercase alphanumeric segments separated by single hyphens, at most {} bytes",
                limits::DEVICE_ID_BYTES
            )
        )));
    }
    if disconnect && code.is_none() {
        return Err(Exit::Usage(usage.into()));
    }

    Ok((url, code, id))
}

/// Enrolls through the running daemon, or checks saved credentials, then waits briefly for presence.
pub(crate) fn run(args: &[String], home: &Path) -> Result<(), Exit> {
    if matches!(args, [flag] if flag == "--help" || flag == "-h") {
        print!("{CONNECT_USAGE}");
        return Ok(());
    }
    let (url, code, explicit_id) = arguments(args, false)?;
    let saved = config::preferences(home).map_err(Exit::Failure)?;
    if url.is_none() && saved.url.is_none() || code.is_none() && saved.token.is_none() {
        let mut required = Vec::new();
        if url.is_none() && saved.url.is_none() {
            required.push("server_url");
        }
        if code.is_none() && saved.token.is_none() {
            required.push("current_hexid");
        }
        println!(
            "{}",
            serde_json::json!({"outcome":"missing_input", "required":required, "next":"invoke abg-connect-device with explicit operation inputs"})
        );
        return Ok(());
    }
    let url = url
        .or(saved.url.as_deref())
        .ok_or_else(|| Exit::Usage(CONNECT_USAGE.into()))?;
    let url = config::check_url(url).map_err(Exit::Failure)?;
    let device_id = match explicit_id.or(saved.device_id.as_deref()) {
        Some(id) => id.to_string(),
        None => config::random_device_id().map_err(Exit::Failure)?,
    };
    if saved.token.is_some()
        && (saved.device_id.as_deref() != Some(device_id.as_str())
            || saved.url.as_deref() != Some(url.as_str()))
    {
        return Err(Exit::Failure(
            "connect: disconnect the saved device before choosing a different ID or URL".into(),
        ));
    }

    if let Some(code) = code.filter(|_| saved.token.is_none()) {
        let enrolled = ipc::call(
            home,
            LocalCommand::Enroll {
                server_url: url.clone(),
                code: code.into(),
                device_id: device_id.clone(),
            },
        )
        .map_err(|error| Exit::Remote("connect".into(), error))?;
        if enrolled["saved"] != true {
            return Err(Exit::Failure(
                "connect: the daemon did not confirm a saved credential".into(),
            ));
        }
        println!("configuration saved to {}", config::path(home).display());
        println!("device {device_id}: issued (not activated)");
    } else {
        let status = device_status(home, "connect")?;
        if status.device_id != device_id
            || status.generation == 0
            || status.state == DeviceState::Revoked
            || (status.state == DeviceState::Issued && status.connected)
        {
            return Err(Exit::Failure(
                "connect: inconsistent device status; saved credentials were not changed".into(),
            ));
        }
        let state = match status.state {
            DeviceState::Issued => "issued (not activated)",
            _ => "active",
        };
        println!("device {device_id}: {state}");
    }

    let mut transaction = config::Transaction::open(home).map_err(Exit::Failure)?;
    let mut moved = false;
    for provider in Provider::MANAGED {
        let record = transaction
            .file
            .setup
            .as_mut()
            .and_then(|setup| setup.get_mut(provider.as_str()))
            .and_then(serde_json::Value::as_object_mut);
        if let Some(record) = record.filter(|record| {
            record.get("broker").and_then(serde_json::Value::as_str) != Some(url.as_str())
        }) {
            record.insert("broker".into(), url.clone().into());
            moved = true;
        }
    }
    if moved {
        transaction.save().map_err(|error| {
            Exit::Failure(format!(
                "connect: credentials were saved, but the native setup record was not updated: {}",
                error.message
            ))
        })?;
    }

    let deadline = Instant::now() + PRESENCE_WAIT;
    let connected = loop {
        let connected = device_status(home, "connect").is_ok_and(|status| status.connected);
        if connected || Instant::now() >= deadline {
            break connected;
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    println!(
        "{}",
        serde_json::json!({"outcome":if connected { "connected" } else { "pending" }, "device_connected":connected, "next":if connected { "invoke abg-connect-context to opt in" } else { "inspect alter-bridge daemon status and ~/Library/Logs/alter-bridge.log, then resume" }})
    );

    Ok(())
}

/// Reads this device's broker status through the daemon.
fn device_status(home: &Path, context: &str) -> Result<DeviceStatusResponse, Exit> {
    ipc::broker_as(home, Command::Status {}, context)
}

/// Reads this device's participating owned bindings through the daemon.
fn owned_sessions(home: &Path) -> Result<Vec<alter_bridge_protocol::Author>, Exit> {
    #[derive(serde::Deserialize)]
    struct Sessions {
        sessions: Vec<alter_bridge_protocol::Author>,
    }

    ipc::broker_as::<Sessions>(home, Command::Sessions {}, "sessions").map(|owned| owned.sessions)
}

/// Performs explicit operator/native context control; arguments do not attest model identity.
pub(crate) fn context(args: &[String], home: &Path, leave: bool) -> Result<(), Exit> {
    let usage = "usage: abg connect context --provider codex|claude|kimi|opencode --id <trusted-native-id> --name <friendly-name> [--type cli|app] [--status]\nabg connect context --type assistant --name <assistant-name> [--id <id>]\nabg disconnect context --id <trusted-native-id>\nUse the native connection skill for the current chat; explicit --id is operator input, not identity attestation.\n";
    if matches!(args, [flag] if flag == "--help" || flag == "-h") {
        print!("{usage}");
        return Ok(());
    }
    let (mut id, mut name, mut provider, mut kind) = (None, None, None, None);
    let mut status_only = false;
    let mut values = args.iter();
    while let Some(value) = values.next() {
        match value.as_str() {
            "--id" if id.is_none() => id = values.next().map(String::as_str),
            "--name" if name.is_none() && !leave => name = values.next().map(String::as_str),
            "--provider" if provider.is_none() && !leave => {
                provider = values.next().map(String::as_str)
            }
            "--type" if kind.is_none() && !leave => kind = values.next().map(String::as_str),
            "--status" if !status_only && !leave => status_only = true,
            _ => return Err(Exit::Usage(usage.into())),
        }
    }
    let context = match kind {
        None | Some("cli") => ContextType::Cli,
        Some("app") => ContextType::App,
        Some("assistant") => ContextType::Assistant,
        Some(_) => return Err(Exit::Usage(usage.into())),
    };
    if context == ContextType::Assistant {
        let generated;
        let id = match id {
            Some(id) => id,
            None => {
                generated = format!("asst_{}", crate::message::uuid()?);
                generated.as_str()
            }
        };
        return join_assistant(home, id, name, status_only);
    }
    let Some(id) = id.filter(|id| Identity { id: (*id).into() }.is_valid()) else {
        println!(
            "{}",
            serde_json::json!({"outcome":"missing_input", "required":["trusted_native_id"], "next":"invoke the native context skill; a bare terminal has no current chat identity"})
        );
        return Ok(());
    };
    let preferences = config::preferences(home).map_err(Exit::Failure)?;
    if preferences.token.is_none() {
        println!(
            "{}",
            serde_json::json!({"outcome":"device_required", "next":"invoke abg-connect-device"})
        );
        return Ok(());
    }
    let status = device_status(home, "context")?;
    if status.state != DeviceState::Active || (!leave && !status.connected) {
        println!(
            "{}",
            serde_json::json!({"outcome":"device_pending", "device_connected":false, "next":"invoke abg-connect-device once, then resume"})
        );
        return Ok(());
    }
    let actor = Identity { id: id.into() };
    if leave {
        let outcome = ipc::broker(home, Command::Leave { actor }, "leave")?;
        println!("{outcome}");
        if let Err(error) = trust::clear_actor(home, id) {
            eprintln!("alter-bridge: {error}");
        }
        return Ok(());
    }
    let Some(native) = provider.and_then(|provider| provider.parse::<Provider>().ok()) else {
        println!(
            "{}",
            serde_json::json!({"outcome":"missing_input", "required":["provider"]})
        );
        return Ok(());
    };
    if !crate::session::is_full_id(native, id) {
        return Err(Exit::Failure(format!(
            "context ID does not have the native {} session form",
            native.as_str()
        )));
    }
    let configured = setup::verify_native_setup(native, home);
    let joined = owned_sessions(home)?.iter().any(|binding| binding.id == id);
    if status_only || configured.is_err() {
        println!(
            "{}",
            serde_json::json!({"outcome":if status_only { "status" } else { "pending" }, "device_connected":true, "native_configuration_installed":configured.is_ok(), "context_registered":joined, "diagnostic":configured.err(), "next":"use config only if required; reopen the provider after setup so its hooks load, then join"})
        );
        return Ok(());
    }
    let Some(name) = name.filter(|name| !name.trim().is_empty()) else {
        println!(
            "{}",
            serde_json::json!({"outcome":"missing_input", "required":["friendly_name"]})
        );
        return Ok(());
    };
    let response: DeviceSessionResponse = ipc::broker_as(
        home,
        Command::Join {
            actor: actor.clone(),
            name: name.into(),
            context,
        },
        "join",
    )?;
    if response.actor != actor || response.device_id != status.device_id {
        return Err(Exit::Failure(
            "broker returned a different context identity".into(),
        ));
    }
    println!(
        "{}",
        serde_json::json!({"outcome":"joined", "actor":actor, "device_connected":true, "native_configuration_installed":true, "context_registered":true})
    );

    Ok(())
}

/// Joins a named assistant context; it has no native provider and receives notices by callback.
fn join_assistant(
    home: &Path,
    id: &str,
    name: Option<&str>,
    status_only: bool,
) -> Result<(), Exit> {
    let actor = Identity { id: id.into() };
    if !actor.is_valid() {
        return Err(Exit::Failure("assistant ID is invalid".into()));
    }
    let status = device_status(home, "context")?;
    if status.state != DeviceState::Active || !status.connected {
        println!(
            "{}",
            serde_json::json!({"outcome":"device_pending", "device_connected":false, "next":"invoke abg-connect-device once, then resume"})
        );
        return Ok(());
    }
    if status_only {
        let joined = owned_sessions(home)?.iter().any(|binding| binding.id == id);
        println!(
            "{}",
            serde_json::json!({"outcome":"status", "device_connected":true, "context_registered":joined, "actor":actor})
        );
        return Ok(());
    }
    let Some(name) = name.filter(|name| !name.trim().is_empty()) else {
        println!(
            "{}",
            serde_json::json!({"outcome":"missing_input", "required":["friendly_name"]})
        );
        return Ok(());
    };
    let response: DeviceSessionResponse = ipc::broker_as(
        home,
        Command::Join {
            actor: actor.clone(),
            name: name.into(),
            context: ContextType::Assistant,
        },
        "join",
    )?;
    if response.actor != actor || response.device_id != status.device_id {
        return Err(Exit::Failure(
            "broker returned a different context identity".into(),
        ));
    }
    println!(
        "{}",
        serde_json::json!({"outcome":"joined", "actor":actor, "context":"assistant", "device_connected":true, "context_registered":true})
    );

    Ok(())
}

/// Moves one owned binding to a new native ID by leaving the old one and then joining the new one.
pub(crate) fn reconnect(args: &[String], home: &Path) -> Result<(), Exit> {
    let usage = "usage: abg reconnect context --provider codex|claude|kimi|opencode --previous-id <old-native-id> --id <new-trusted-native-id> [--name <friendly-name>]\n       abg reconnect context --provider codex|claude|kimi|opencode --id <new-trusted-native-id> --name <friendly-name>\nMessages, rooms and cursors stay with the old ID; nothing is migrated.\n";
    if matches!(args, [flag] if flag == "--help" || flag == "-h") {
        print!("{usage}");
        return Ok(());
    }
    let (mut previous, mut id, mut name, mut provider) = (None, None, None, None);
    let mut values = args.iter();
    while let Some(value) = values.next() {
        match value.as_str() {
            "--previous-id" if previous.is_none() => previous = values.next().map(String::as_str),
            "--id" if id.is_none() => id = values.next().map(String::as_str),
            "--name" if name.is_none() => name = values.next().map(String::as_str),
            "--provider" if provider.is_none() => provider = values.next().map(String::as_str),
            _ => return Err(Exit::Usage(usage.into())),
        }
    }
    let valid = |id: &&str| Identity { id: (*id).into() }.is_valid();
    if previous.is_none() {
        let (Some(id), Some(name)) = (
            id.filter(valid),
            name.filter(|name| !name.trim().is_empty()),
        ) else {
            return Err(Exit::Usage(usage.into()));
        };
        return reconnect_by_name(home, provider, id, name);
    }
    let (Some(previous), Some(id)) = (previous.filter(valid), id.filter(valid)) else {
        return Err(Exit::Usage(usage.into()));
    };
    if previous == id {
        return Err(Exit::Failure(
            "reconnect: --previous-id and --id must differ".into(),
        ));
    }
    let Some(native) = provider.and_then(|provider| provider.parse::<Provider>().ok()) else {
        return Err(Exit::Usage(usage.into()));
    };
    if !crate::session::is_full_id(native, id) {
        return Err(Exit::Failure(
            "reconnect: --id does not have the native session form".into(),
        ));
    }
    let preferences = config::preferences(home).map_err(Exit::Failure)?;
    if preferences.token.is_none() {
        println!(
            "{}",
            serde_json::json!({"outcome":"device_required", "next":"invoke abg-connect-device"})
        );
        return Ok(());
    }
    let status = device_status(home, "reconnect")?;
    if status.state != DeviceState::Active || !status.connected {
        println!(
            "{}",
            serde_json::json!({"outcome":"device_pending", "device_connected":false, "next":"invoke abg-connect-device once, then resume"})
        );
        return Ok(());
    }
    if let Err(diagnostic) = setup::verify_native_setup(native, home) {
        println!(
            "{}",
            serde_json::json!({"outcome":"pending", "diagnostic":diagnostic, "next":"run alter-bridge config for this provider, reopen it, then reconnect"})
        );
        return Ok(());
    }

    let result = ipc::broker(
        home,
        Command::Reconnect {
            actor: Identity { id: id.into() },
            previous_id: previous.into(),
            name: name
                .filter(|name| !name.trim().is_empty())
                .map(str::to_string),
        },
        "reconnect",
    )?;
    println!("{result}");

    Ok(())
}

/// Without confirmation (`auto_reconnect`, default true): leaves this device's other participating
/// chats named `name`, then joins `id` under that name; with none, this is a first join.
fn reconnect_by_name(
    home: &Path,
    provider: Option<&str>,
    id: &str,
    name: &str,
) -> Result<(), Exit> {
    let preferences = config::preferences(home).map_err(Exit::Failure)?;
    if !preferences.auto_reconnect.unwrap_or(true) {
        println!(
            "{}",
            serde_json::json!({"outcome":"confirmation_required", "auto_reconnect":false, "next":"resolve the previous ID, confirm with the user, then rerun with --previous-id"})
        );
        return Ok(());
    }
    if preferences.token.is_none() {
        println!(
            "{}",
            serde_json::json!({"outcome":"device_required", "next":"invoke abg-connect-device"})
        );
        return Ok(());
    }
    let Some(native) = provider.and_then(|provider| provider.parse::<Provider>().ok()) else {
        return Err(Exit::Failure("reconnect: --provider is required".into()));
    };
    if !crate::session::is_full_id(native, id) {
        return Err(Exit::Failure(
            "reconnect: --id does not have the native session form".into(),
        ));
    }
    let status = device_status(home, "reconnect")?;
    if status.state != DeviceState::Active || !status.connected {
        println!(
            "{}",
            serde_json::json!({"outcome":"device_pending", "device_connected":false, "next":"invoke abg-connect-device once, then resume"})
        );
        return Ok(());
    }
    if let Err(diagnostic) = setup::verify_native_setup(native, home) {
        println!(
            "{}",
            serde_json::json!({"outcome":"pending", "diagnostic":diagnostic, "next":"run alter-bridge config for this provider, reopen it, then reconnect"})
        );
        return Ok(());
    }

    let mut left = Vec::new();
    for binding in owned_sessions(home)? {
        if binding.name != name || binding.id == id {
            continue;
        }
        ipc::broker(
            home,
            Command::Leave {
                actor: binding.identity(),
            },
            "leave",
        )?;
        if let Err(error) = trust::clear_actor(home, &binding.id) {
            eprintln!("alter-bridge: {error}");
        }
        left.push(binding.id);
    }

    let actor = Identity { id: id.into() };
    let response: DeviceSessionResponse = ipc::broker_as(
        home,
        Command::Join {
            actor: actor.clone(),
            name: name.into(),
            context: ContextType::Cli,
        },
        "join",
    )?;
    if response.actor != actor || response.device_id != status.device_id {
        return Err(Exit::Failure(
            "broker returned a different context identity".into(),
        ));
    }
    println!(
        "{}",
        serde_json::json!({"outcome":"reconnected", "actor":actor, "name":name, "left":left})
    );

    Ok(())
}

/// Revokes through the daemon before clearing credentials; the daemon keeps running for re-enrollment.
pub(crate) fn disconnect(args: &[String], home: &Path) -> Result<(), Exit> {
    if matches!(args, [flag] if flag == "--help" || flag == "-h") {
        print!("{DISCONNECT_USAGE}");
        return Ok(());
    }
    let (_, code, id) = arguments(args, true)?;
    let mut transaction = config::Transaction::open(home).map_err(Exit::Failure)?;
    let saved = transaction.file.connected().map_err(Exit::Failure)?;
    if id.is_some_and(|id| id != saved.device_id) {
        return Err(Exit::Failure(
            "disconnect: --id must match the saved device; credentials and daemon were not changed"
                .into(),
        ));
    }

    let response: DeviceDisconnectResponse = ipc::broker_as(
        home,
        Command::Revoke {
            code: code.expect("disconnect requires code").into(),
            device_id: saved.device_id.clone(),
            disconnect_key: saved.disconnect_key,
        },
        "disconnect",
    )
    .map_err(|error| {
        Exit::Failure(format!(
            "{}; no acknowledgement received, so credentials were retained; revocation may already have completed; retry the same disconnect",
            error.text()
        ))
    })?;
    if response.revoked_generation == 0 {
        return Err(Exit::Failure("disconnect: invalid acknowledgement; credentials were retained and daemon was not changed; retry the same disconnect".into()));
    }

    transaction.file.token = None;
    transaction.file.disconnect_key = None;
    transaction.save().map_err(|error| {
        let state = if error.written {
            "configuration was replaced; durability is unconfirmed"
        } else {
            "configuration was not replaced; saved credentials remain for recovery"
        };
        Exit::Failure(format!(
            "disconnect: server acknowledged revocation; {}; {state}; daemon was not changed",
            error.message
        ))
    })?;
    println!(
        "device {} disconnected; saved URL, ID and setup preferences retained; the daemon stays running to accept a new enrollment",
        saved.device_id
    );
    if let Err(error) = trust::clear_all(home) {
        eprintln!("alter-bridge: {error}");
    }

    Ok(())
}
