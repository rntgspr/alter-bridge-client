---
name: abg-connect-context
description: Explicitly join the current native chat to Alter Bridge.
---

# Connect current context

> Prefer the native CLI when it can perform this operation. See the `abg` skill for when a remote MCP equivalent is available.

This is an explicit opt-in operation. Startup, normal prompts, hooks and discovery never authorize joining.

1. Obtain the current exact neutral actor ID from trusted lifecycle/hook context. Never infer it from cwd, names, recent sessions or another chat. Without it, stop and explain that a bare terminal has no native identity. An explicit operator-supplied ID is operator input, not cryptographic model attestation.
2. Determine the native provider, then run `abg connect context --provider <codex|claude|kimi> --id <trusted-id> --status`. Retain inputs for this operation.
3. If device_required/device_pending, invoke the installed `abg-connect-device` skill once, carrying the supplied URL/hexid. Resume only after accepted device connection succeeds. Cancellation, missing input or failure stops this flow; do not recursively invoke skills or loop enrollment.
4. Inspect native configuration. Run `abg config <provider>` only when the status reports it missing and honor its preview, confirmation, ownership and trust gates. Never overwrite unrelated/unowned edits. After setup, return pending with instructions to reopen/reload the provider so its hooks load, and invoke this skill again.
5. Confirm the `alter-bridge` command runs in this chat's shell. If it does not, report pending; do not join.
6. Use a native title already available in trusted metadata or the user's explicit friendly name. If absent, request the name. Never use cwd, guessed model name or the ID as a friendly name. The name becomes the context's `#name` reference (see the `abg` skill); when it has whitespace or collides with another connected name, say that it needs `#device::name` or the ID and let the user keep or change it.
7. Run `abg connect context --provider <provider> --id <trusted-id> --name <friendly-name>`.
8. Report device connection, native configuration and context registration independently. Repeated explicit join may refresh the name. No inbox retrieval, message consumption or send is part of connecting. After a native restart or clear issued a new ID for an already joined chat, use `abg-reconnect-context` instead.

A Codex chat inside ChatGPT.app joins the same way, as provider `codex`; nothing joins it automatically.

The daemon holds the device credential privately. Never request or print a bearer, or place a token in provider config.

