# Verifying Narwhal

Run these checks in the source tree. The ordinary suite and the scripted terminal
check do not call inference providers. Cargo may need network access for dependencies
on first build.

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release
python3 tests/terminal/check.py target/release/narwhal
```

The terminal check needs Python 3 and tmux. It uses a temporary directory,
a private tmux server, and a restricted executable search path containing a
[scripted ACP client](../tests/terminal/agent.py). No real coding client is
started. The test drives the executable from the keyboard, launches the
actual MCP relay and checks the user-visible results.

## What these checks exercise

- [Conversation tests](../tests/conversations.rs) cover membership, sender
  exclusion, DM ordering, image persistence, detach and reattach, session
  locking and recovery with unfinished work. They also
  exercise private tasks, nested delegation through detached ancestors and
  reporting when the next turn starts before the previous completion arrives.
- [MCP tests](../tests/mcp.rs) run an MCP client against the compiled stdio
  bridge. A posted DM must appear in storage under the correct sender.
  Forged senders and posts outside the caller's groups must fail.
- [Terminal unit tests](../src/ui/tests.rs) exercise keyboard navigation,
  isolated drafts, observation rights and scrollback using Ratatui's test backend.
- [The tmux check](../tests/terminal/check.py) cancels setup, starts from
  templates, adds multiple copies and selects a model and effort through the
  scripted client. It verifies the saved profiles in SQLite, the unchanged
  template file and a separate DM from each agent. It covers a private group handoff,
  approvals, cancellation, resize and reopening. It checks the picker and
  continuation against two distinct conversations, verifies mouse reporting
  and scrolls a single long post in both directions with the wheel and by
  dragging the scrollbar, keeping a draft intact. It opens tool output and a
  file edit separately, then resumes with a different display preference.
  The questions scenario checks a blocking batch alongside another agent's
  native approval, an async answer after resume, steering a busy agent, and
  cancellation by both MCP notification and connection loss.
  The worker scenario launches a configured ACP adapter and checks template restrictions, alias permissions, group
  participation, steering and follow-up after resume. It verifies a failed
  launch and a failed turn, private diagnostics and archived activity. It
  rejects a busy worker's dismissal by its parent and an idle worker's
  dismissal by a peer. It also checks that dismissing a worker mid-draft
  preserves the private draft on reattachment, then reads the parent–worker
  DM from SQLite.
  One peer writes a file and exits before acknowledging a turn. The check
  inspects that file after restart and after using the explicit retry command
  shown by the UI.

## Installed clients with local model replies

```sh
python3 tests/terminal/clients.py target/release/narwhal
```

This opt-in check needs tmux, Python 3, `claude-agent-acp` and `opencode`.
It launches real clients in a temporary home with dummy keys and a loopback
HTTP server. The server scripts Claude and OpenCode tool calls. The test
checks both DM senders and stored native session IDs across restart.
It does not test account access or model quality. Native clients may still
perform background network requests. The tested versions are
`@agentclientprotocol/claude-agent-acp` 0.120.1 and OpenCode 2.6.7.

## Checking a new client version

Use a disposable checkout. Inspect the installed protocols with
`codex app-server generate-json-schema --experimental --out PATH` and
`agy acp --help`. Check both an unused and a previously active conversation.

When changing permission handling, use an isolated test profile with a known
read-only default. With explicit approval to run unrestricted, launch once
with `--yolo` and request a harmless file creation. Exit and resume **without**
that flag. Verify the native policy in the agent view, deny a second write in
F2, and check the filesystem. Also verify that the run did not persist project
trust or an unrestricted profile in the test client's settings.
