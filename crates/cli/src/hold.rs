//! `hold` and `release`: toggle the context-hold flag of one binding owned by this device.

use std::path::Path;

use alter_bridge_protocol::Command;

use crate::{Exit, ipc, message, probe, who};

/// Parses `<actor>`, resolves it among owned bindings, and sends `hold` or `release` to the daemon.
pub(crate) fn run(tool: &str, args: &[String], home: &Path) -> Result<(), Exit> {
    let [reference] = args else {
        return Err(Exit::Usage(format!(
            "usage: alter-bridge {tool} <actor>\n  <actor>: exact ID, name or device::name, optional leading #\n"
        )));
    };
    if reference.starts_with("--") {
        return Err(Exit::Usage(format!("usage: alter-bridge {tool} <actor>\n")));
    }

    let candidates = message::owned(home, tool)?;
    let target = probe::resolve(tool, reference, &candidates).map_err(|error| match error {
        Exit::Failure(message) => Exit::Failure(format!(
            "{message} among chats owned by this device; only its own device can {tool} it"
        )),
        other => other,
    })?;

    let actor = target.identity();
    let command = if tool == "hold" {
        Command::Hold { actor }
    } else {
        Command::Release { actor }
    };
    let result = ipc::broker(home, command, tool)?;
    println!(
        "{} ({}) held: {}",
        who::safe(&target.name),
        who::safe(&target.id),
        result["held"].as_bool().unwrap_or(tool == "hold")
    );

    Ok(())
}
