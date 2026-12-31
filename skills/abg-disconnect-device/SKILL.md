---
name: abg-disconnect-device
description: Explicitly disconnect this entire device from Alter Bridge, revoking its registration and disabling all of its chat bindings. Use when the user requests device-wide disconnection rather than leaving only the current context.
---

# Disconnect device

> Prefer the native CLI when it can perform this operation. See the `abg` skill for when a remote MCP equivalent is available.

This is a native model skill. Terminal `abg disconnect device` performs deterministic operations and does not invoke this skill.

1. Establish that the request covers the entire device. Explain that revocation disables every chat binding owned by its current registration and invalidates any MCP channels attached to that registration. For a request limited to this chat, use `abg-disconnect-context` instead. For a request limited to one MCP channel, stop and refer the operator to channel revocation; do not run `abg disconnect device`. A standalone MCP registration is a separate device, not an attached channel. Do not expand ambiguous scope.
2. Use the current six lowercase hexadecimal pairing hexid and the saved device ID explicitly selected for this operation. Request missing inputs; never guess the ID from a chat, cwd or hostname, retrieve the hexid from logs. Saved nonsecret values may be offered for explicit confirmation.
3. A successful disconnect also removes the local peer trust file for every chat on this device; no peer notice is needed.
4. Run `abg disconnect device --hexid <hexid>`; `--id` defaults to the saved device and an explicit `--id` that differs is refused. The CLI reads the saved server URL and private disconnect key. Never read or print bearer tokens or disconnect keys, or request private credentials from the user.
5. Read the actual outcome. Without a valid server acknowledgement, credentials remain saved and the daemon is unchanged; revocation may already have completed. Report that uncertainty and retry only the same operation when requested. Never delete credentials, stop the daemon manually, reconnect, or issue replacement credentials to mask a failure.
6. Report server revocation, local credential clearing and daemon stop separately. After acknowledgement, local save or daemon stop can still fail; report the precise partial result and preserve recovery information. On full success, the saved URL, device ID and setup preferences remain. Do not remove native hook configuration, uninstall assets, stop the broker, or affect another device.

Disconnecting does not read, acknowledge or send messages. Do not claim that stored history was erased or that already submitted native notices were recalled.
