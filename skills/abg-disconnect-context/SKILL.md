---
name: abg-disconnect-context
description: Explicitly leave Alter Bridge for only the current native chat.
---

# Disconnect current context

> Prefer the native CLI when it can perform this operation. See the `abg` skill for when a remote MCP equivalent is available.

Use the current trusted hook/native actor ID, never another chat or an ID guessed from cwd, names, recent sessions. Without a current ID, stop with that limitation; explicit operator input does not attest model identity.

A successful leave also removes every local peer trust entry of this actor; no peer notice is needed.

Run `abg disconnect context --id <trusted-id>`. This disables only this context. Never invoke `abg disconnect device`, stop the daemon, remove native setup, revoke credentials, or disconnect other chats.

Repeated leave is safe. Disabled contexts disappear from the directory including all/disconnected listings, cannot use message tools or receive new notices, and cannot be recipients of new sends. Already submitted notices cannot be recalled. History, room IDs, unread data, consumed positions and ownership remain; explicit rejoin resumes retained unread data without copying it. Hooks/restarts/discovery cannot re-enable participation.

Apart from those revoke notices, connecting/disconnecting does not read, acknowledge or send messages.

