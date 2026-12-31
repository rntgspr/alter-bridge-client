---
name: abg-reconnect-context
description: Explicitly move the current native chat's Alter Bridge binding from its previous native ID to its new one after a restart or clear.
---

# Reconnect current context

> Prefer the native CLI when it can perform this operation. See the `abg` skill for when a remote MCP equivalent is available.

This is an explicit operation. Startup, hooks, prompts and discovery never authorize reconnecting.

1. Take the new exact actor ID only from trusted lifecycle/hook context of this chat. Never infer it from cwd, names, recent sessions or another chat. Without it, stop.
2. Take the friendly name from the user's `#name` (without `#`). Without it, stop and ask for it.
3. Run `abg reconnect context --provider <codex|claude|kimi> --id <new-id> --name <friendly-name>` without asking first. With `auto_reconnect` on (the default), it leaves every other chat of this device with that name, then joins the new ID; with no previous chat it is a first join. Report `left` and the joined actor from its `reconnected` outcome.
4. Only on `confirmation_required` (`auto_reconnect` is false; `alter-bridge config auto-reconnect` shows or sets it), use the confirmed flow:
   1. Resolve the previous ID with the `abg` skill's who-only directory procedure from the user's `#name`, `#device::name` or explicit ID. An ambiguous name stops with a request for `#device::name` or the exact ID. The previous ID must be a binding of this device and must differ from the new ID.
   2. Apply the `abg-connect-context` readiness gates: device connected, native configuration installed and the `alter-bridge` command available in this chat's shell. Missing input, cancellation or failure stops this flow.
   3. Show `#name previous-id -> new-id` (and a new name when the user gave one) and wait for the user's explicit confirmation. Run nothing before it.
   4. Run `abg reconnect context --provider <codex|claude|kimi> --previous-id <previous-id> --id <new-id> [--name <friendly-name>]`.
   5. Report leave and join outcomes independently. On `old_left_new_not_joined`, report that the old binding was left and the new one was not joined, with the returned retry.
5. Other outcomes (`device_required`, `device_pending`, `pending`) stop with their `next` step. Messages, rooms and cursors stay with each previous ID; nothing is migrated, and peers keep the old thread.

Reconnecting never reads, acknowledges or sends messages.
