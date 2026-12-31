---
name: abg-doctor
description: Diagnose alter-bridge connectivity and native integration step by step, without changing device or chat state. Use when a user asks why the bridge, daemon, CLI, or current chat is not connected.
---

# Connection diagnosis

The local daemon and remote MCP connector are separate paths. For an explicit daemon or CLI diagnosis, follow the native checks below, even if the request comes from an OpenCode chat. For an MCP connector diagnosis, check the connector and its tools directly; a working daemon does not prove MCP works. See the `abg` skill for CLI-first path selection. Report which path each finding describes.

For MCP-only diagnosis, use read-only tools: `health` checks liveness, `status` reports the authenticated device registration and native WS presence, and `sessions` lists owned participating actors. `directory` lists shared actors and does not prove ownership. A connector label does not prove the device or channel ID; if the broker reports an unexpected device, report the mismatch. Do not use `join` or inbox operations to diagnose access. A working MCP tool does not prove callback delivery or an unsolicited turn.

For native diagnosis, first explain the user's two separate choices: operating a local server through Docker/Compose, or connecting this device to an existing server by URL. That existing server may be local, on another computer on the LAN, or online. Installing the CLI or connecting a device does not start a server. A remote-server client does not need Docker or a local server. If the intended role is unknown, report it as unknown rather than assume a local server must be started. Refer local operators to their deployment's Compose instructions; refer clients to `abg connect device <url> --hexid <code>`. Show guidance only: diagnosis never starts a server or connects a device. An unreachable URL alone does not establish whether a server is stopped, the address is wrong, or network/tunnel access failed.

Run the installed `alter-bridge doctor` and preserve its independent `ok`, `attention`, `unknown`, and `unchecked` findings. Use its binary/setup version and installed asset findings, plus command availability, to recognize an older CLI; this skill has no independent version number. Never treat repository source as the installed runtime. If the command is absent, report that prerequisite as attention and continue with safely observable native-tool facts.

Follow these dependency steps, retaining independent findings even when another step is blocked:

1. Read the doctor's local findings for private config validity, masked device credential presence, installed skill and hook hashes, daemon job/lock, daemon socket, and setup version. Do not read or display private credential values, bearer tokens or disconnect keys.
2. Read its bounded daemon socket, broker health/readiness, device status, accepted WebSocket, and owned native binding findings. A `daemon_unavailable` result (exit 3) means the local daemon is not answering; the CLI never starts it. For a separate read-only shared directory check, run `alter-bridge who` only when broker/device prerequisites are ready. If it fails, report the error code; do not issue custom authenticated requests.
3. Check that `alter-bridge` runs in this chat's shell and that the hook context of this chat shows `alter-bridge trusted current actor`. Installed hooks do not prove that the provider loaded them; if the context line is missing, give the specific provider reopen step.
4. Compare the current actor only with an exact trusted native identity and a returned directory entry. Do not infer participation from a title, cwd, PID, name, or ID prefix. If the exact actor is unavailable, report participation unchecked and explain what trusted identity is needed.

Report the intended role and configured target first, then each step as `ok`, `attention`, `unknown`, or `unchecked`, with evidence and one concrete next action for non-ok items. Keep server operation, client connection, device authority, accepted daemon WS, native setup, hook context, and current actor participation separate. A successful doctor's exit code covers only its observed checks; model processing and native execution stay unchecked without direct evidence.

The diagnostic is read-only. Do not pair, activate, join, leave, restart, rewrite config, send messages, or retrieve inbox bodies (which automatically commits consumption). A delivery/read receipt is a separate server fact and does not prove model processing. Stop dependent probes when prerequisites fail; do not hide independent observations. Use the doctor's next actions for repair guidance.
