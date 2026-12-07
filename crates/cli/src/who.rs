//! Read-only terminal view of the configured broker's shared session directory.

use std::path::Path;

use alter_bridge_protocol::{Command, DirectoryResponse};

use crate::{Exit, ipc};

/// Renders broker-provided data as inert terminal text.
pub(crate) fn safe(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_control() || character == '\u{1b}' {
                ' '
            } else {
                character
            }
        })
        .collect::<String>()
        .replace('\u{2028}', " ")
        .replace('\u{2029}', " ")
}

/// Lists participating sessions through the running daemon, without registering this terminal.
pub(crate) fn run(args: &[String], home: &Path) -> Result<(), Exit> {
    let all = match args {
        [] => false,
        [flag] if flag == "--all" => true,
        _ => return Err(Exit::Usage("usage: alter-bridge who [--all]\n".into())),
    };
    let directory: DirectoryResponse = ipc::broker_as(home, Command::Directory {}, "who")?;
    let sessions: Vec<_> = directory
        .sessions
        .into_iter()
        .filter(|entry| all || entry.connected)
        .collect();
    if sessions.is_empty() {
        println!("No matching sessions.");
        return Ok(());
    }

    if all {
        println!("NAME\tSESSION ID\tDEVICE ID\tACTIVE\tHELD\tCONNECTED");
    } else {
        println!("NAME\tSESSION ID\tDEVICE ID\tACTIVE\tHELD");
    }
    for entry in sessions {
        let name = safe(&entry.binding.name);
        let id = safe(&entry.binding.id);
        let device = safe(&entry.device_id);
        if all {
            println!(
                "{name}\t{id}\t{device}\t{}\t{}\t{}",
                entry.active, entry.held, entry.connected
            );
        } else {
            println!("{name}\t{id}\t{device}\t{}\t{}", entry.active, entry.held);
        }
    }

    Ok(())
}
