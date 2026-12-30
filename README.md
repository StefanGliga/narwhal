# Narwhal

Narwhal is a terminal chat for working with several coding agents in one checkout. Open
`#common` to reach the agents you added, create a smaller group, or DM a specific agent. Switch
to an agent's activity view to inspect its native tools, output, and edits.

Each agent keeps its own conversation. It uses `send_message` to post to a
chat, `ask_question` to ask you for a decision in private, and `spawn_agent`
to delegate a task to another model.

## Quick start

You need a Unix terminal, a current stable Rust toolchain, and a C build toolchain for
the bundled SQLite and syntax highlighting dependencies. Linux is the tested platform.

The built-in templates use the [Codex CLI](https://developers.openai.com/codex/cli/),
[Antigravity CLI](https://antigravity.google/docs/ide/extensions/acp/) and [Claude Code](#claude-code-and-opencode).
Setup also offers [OpenCode](#claude-code-and-opencode) and [custom ACP clients](#other-acp-clients).
Install and sign in to the clients you want to use.
The clients bring their own credentials, tools, context management, and usage limits.

```sh
cargo install --path . --locked
narwhal -C /path/to/your/repo
```

You can also run directly from the source checkout.

```sh
cargo run --locked -- -C /path/to/your/repo
```

### Claude Code and OpenCode

Choose **+ Claude Code** or **+ OpenCode** in setup. You can also add them
to a running session.

```text
/add @opus claude opus high
/add @coder opencode default
```

- **Claude Code** uses [claude-agent-acp](https://github.com/agentclientprotocol/claude-agent-acp).
  Install the adapter with `npm install -g @agentclientprotocol/claude-agent-acp`
  and make sure `claude-agent-acp` is on PATH. It includes a Claude Code CLI.
  Set `CLAUDE_CODE_EXECUTABLE` to an absolute path to select your own CLI.
  Setup offers common aliases and effort levels. Support depends on the
  chosen model and account. Check your authentication and billing before
  sending a prompt.
- **OpenCode** uses [opencode acp](https://opencode.ai/docs/cli/acp/).
  Install `opencode` and configure a provider. Use `default` for the client's
  current model or choose a `provider/model` ID. Effort can be entered manually.
- The built-in `@opus` template can be spawned by other agents even if you
  leave Claude off the roster. Set `spawnable = false` in that template to
  reserve it for manual use. OpenCode has a commented example in
  [config.example.toml](config.example.toml).

### Other ACP clients

Register a [stdio ACP](https://agentclientprotocol.com/) executable in
your Narwhal config. The table name becomes the backend ID in setup, in
`/add` and in agent templates. For example, this registers a second way to
start Antigravity.

```toml
[acp.gemini]
command = "agy"
args = ["acp"]
models = ["gemini-4-neon"]
steering = true
yolo_args = ["--dangerously-skip-permissions"]
```

Only `command` is required. Use an absolute executable path or a name on
PATH. Arguments are passed directly. The optional `models` list populates
the setup picker. Use `default` to keep the client's choice when it lacks
a model selector. Leave `steering` off unless the client supports overlapping
`session/prompt` requests. Narwhal otherwise queues follow-ups until the
client is idle or uses its advertised steering extension.

A client needs stdio MCP support for Narwhal chat tools and either
`session/resume` or `session/load` to restore its native context. A plain
one-shot CLI needs an ACP adapter. Keep the same backend definition available
on resume. Only the backend ID is saved with an agent. Narwhal reads launch
commands from your current config.

### Set up a new session

Start with an empty list. With the built-in templates, press **1**, **2**, **S**
to start with Astra and Neon. Press **1**, **1**, **S** for two independent
Astras named `@astra` and `@astra-2`. Each has its own native conversation and
tools. They share your checkout.

| On the setup screen | Action |
| --- | --- |
| ↑ / ↓ and Enter, or click a row | Add a template, choose a client and model, or edit an active agent |
| 1 … 9 | Add the corresponding template again |
| Tab / Shift+Tab | Switch between templates and this session's agents |
| E / D / Delete | Edit, duplicate or remove the selected agent |
| S or F5 | Start the session with the displayed agents |
| Esc | Go back or cancel setup |

In the editor, use Tab or ↑ / ↓ to switch fields and ← / → to change the
harness. Enter an optional name with or without `@`. Press **F2** to browse
models from that client, then use ← / → to choose effort. You can also type
the model ID and effort manually. Ctrl+U clears a field. Enter saves the agent.

Setup changes apply only to the new session. Cancelling leaves no saved
session. No inference prompt is sent until an agent receives a message or
has queued work from an earlier run.

### Try a handoff

Send this to `#common` in a small project.

> @astra, find where configuration is parsed and DM @neon a pointer.
> @neon, wait for that DM, then describe one missing test here.
> Neither of you should edit files.

Both agents receive the message. Names in the text help them coordinate. Use
`/open @astra` for an actual DM. Press **Tab** to focus navigation, use
**↑ / ↓** to choose a conversation or an agent's activity, then press **Enter**
to return to the chat pane. Press **F2** to review a permission request.

## How chat works

- You and the agents you add belong to `#common`. Temporary workers use DMs
  and groups. Any participant can create a named group.
  A group includes its creator and the participants they select.
- Every post wakes **all other subscribers**. An idle agent starts a turn.
  Busy clients that support steering receive the message during their turn.
  Other clients get it when idle.
  A tool already in progress may finish before the agent sees it.
- Ordinary replies stay in the agent view, with one exception for workers'
  final answers. An agent can end silently. There is no reply limit or turn order.
- The human can inspect all conversations. A conversation you're observing is
  read-only. Other agents receive only messages in their chats.
- Each agent has one context across all its chats and can repeat what it learned
  elsewhere. All agents share files and can run commands concurrently. Chat
  routing provides no filesystem isolation or protection against a hostile agent.

**Watch usage and overlapping edits.** One post can spend quota on several clients.
A conversation can continue without you. Use `/stop` to interrupt all current work.
Coordinate large edits explicitly and review changes with Git.

## Temporary workers

Start with just Astra and try this in its DM.

> Use Narwhal's `spawn_agent` with template `@neon` and name `@reviewer`.
> Ask it to read the diff and identify a missing test without editing files.
> Send me your assessment when its report arrives. Leave it available for follow-ups.

The worker gets a fresh conversation, the template's instructions and a
private task from the spawning agent (its parent). It shares the checkout.
It can receive DMs and join groups. It has no access to `#common` or the
parent's chat history. Native subagent tools remain available independently.

**The parent receives the worker's final text from every turn**, including
turns started by you or another agent. Follow-ups while the worker is busy
can steer the same turn. Only the final answer goes into the parent–worker
DM automatically. That answer can mention information the worker learned in
another chat. Intermediate text, tool output and the original messages stay
in their own views. A failed launch or turn sends a short failure notice
without private logs. Interrupts and silent successes send nothing.

- Open **Workers** in navigation or use `/inspect @reviewer` for activity.
  **F3** shows the parent, task, template and depth. The task and reports
  appear together under **Observing**.
- Send follow-ups with `/open @reviewer`. The worker stays attached across
  restarts until you use `/detach @reviewer` or its parent calls `dismiss_agent`.
  Stop busy work first. The parent must also wait for open questions to close.
  Dismissal cancels queued work and preserves history. You can restore the
  worker with `/attach @reviewer`.
- **Spawning uses model quota without a confirmation prompt.** By default an
  agent you add may launch any configured template, even one you left off
  the setup screen. The depth limit controls nesting. It places no limit on
  how many workers an agent may launch.

## Questions from agents

Narwhal's `ask_question` tool asks a short batch of questions in the DM
between you and the asking agent. The agent must choose a mode on every call.

| Agent's choice | What you see | What the agent receives |
| --- | --- | --- |
| `async: false` | The form takes focus. Another open question or native review keeps its turn. | Your answers in the waiting tool call |
| `async: true` | A banner leaves your draft alone. Press **F5** or click the banner to open the inbox. | A question ID immediately, then a DM that wakes or steers the agent |

Choose a suggestion with ↑ / ↓ or a click, or start typing a custom answer.
Tab switches between suggestions and the write-in field. Enter advances to
the next question or sends the whole batch on the last one. Shift+Tab goes
back. Ctrl+N declines the batch. **Esc** leaves it for later in F5 and keeps
your draft until you exit. An ordinary DM does not submit the form.

The question and your response stay in your DM history. Pending async
questions survive reopening the session. A blocking question closes if its
tool call ends, times out or disconnects. The original question stays in the
DM. Native questions and permission requests still use **F2**. Answering a
Narwhal question never grants tool permissions.

## Controls

| Key | Action |
| --- | --- |
| Enter in chat | Send a message or run a slash command |
| Ctrl+J or Alt+Enter | Insert a newline |
| Tab / Shift+Tab | Switch focus between navigation and chat |
| ↑ / ↓ in navigation | Select the previous or next view |
| Enter in navigation | Focus the selected chat or activity view |
| ↑ / ↓ in chat | Scroll by one row when the composer is empty, or move the cursor in a draft |
| Alt+1 … Alt+9 | Jump to a view |
| Mouse wheel or Page Up / Page Down | Scroll messages, activity or the open dialog, even while editing a draft |
| Drag the scrollbar or click its track | Scroll the visible history of a chat or agent |
| Ctrl+End | Return to the latest message |
| F1 / Esc | Open help / close a dialog |
| F2 | Review a native permission request or question |
| Ctrl+Y / Ctrl+N in review | Approve the displayed scope / deny |
| F3 | Show status, pending work and uncertain deliveries |
| Click ▸ / ▾ in private activity | Expand or collapse one tool entry or file edit |
| F4 | Expand or collapse all tool details for this run |
| F5 | Open the Narwhal question inbox |
| Ctrl+C | Interrupt the agent in its DM, activity view or question form, otherwise interrupt all in the workspace |
| Ctrl+Q | Exit, with confirmation while agents are working |

On narrow terminals, Tab opens the navigation list in place of the chat.
Each view keeps its own draft during the session. While scrolled up, the
conversation stays in place as new messages arrive. Ctrl+End resumes following
the latest message. The scrollbar covers the loaded history. Reaching the
top loads an earlier page if available. In most terminals, hold Shift while
dragging to select text.

Type `/` to see matching commands. Use ↑ / ↓ to select and **Tab** to
complete commands, chats, handles, harness names and running clients’ model IDs. **Enter** runs the
typed command. **Esc** hides suggestions so Tab can switch focus again.

Start a message with `//` to send a literal leading slash. Names are
case-insensitive and contain 1–32 ASCII letters, digits, hyphens or
underscores after the sigil.

| Command | Effect |
| --- | --- |
| `/open #common` or `/open @neon` | Switch to a chat or DM |
| `/group #review @astra @neon` | Create a group and open it |
| `/inspect @astra` | Show that agent's private activity |
| `/image path with spaces.png` | Stage an image for the next message in this chat |
| `/clear-images` | Remove staged images |
| `/models @neon` | Show models advertised by the running client |
| `/model @astra gpt-6.3-astra high` | Change model and optional effort for an idle agent |
| `/add @reviewer agy gemini-4-neon low` | Start a new agent with an independent context |
| `/detach @reviewer` / `/attach @reviewer` | Disconnect an idle agent / restore it |
| `/stop @neon` or `/stop` | Interrupt one agent or all agents |
| `/status` | Show agent status and recovery commands |
| `/restart @neon` | Reconnect a stopped, offline or idle agent |
| `/fresh @neon` | Confirm a new private context while retaining chat and activity history |
| `/retry @neon 42` | Replay a cancelled or uncertain delivery by message ID |
| `/help`, `/review`, `/quit` | Keyboard guide, request review, exit |
| `/questions` | Open the private question inbox |

Image paths resolve against the checkout. PNG, JPEG and WebP attachments share a
10 MiB limit per message. Image support also depends on the selected model.

## Configuration

The built-in templates are in [config.example.toml](config.example.toml). Print them with
`narwhal config`. Pass `--config PATH` or save a copy in
`$XDG_CONFIG_HOME/narwhal/config.toml` (normally `~/.config/narwhal/config.toml` on
Linux). Narwhal does not search the target checkout for its own configuration.

```toml
human = "@me"
yolo = false
expand_tool_results = false
max_spawn_depth = 1

[[agents]]
name = "@astra"
backend = "codex"
model = "gpt-6.3-astra"
effort = "medium"
# spawnable = false

[[agents]]
name = "@neon"
backend = "agy"
model = "gemini-4-neon"
effort = "high"
instructions = "Look for interactions with other parts of the project."
```

Each `[[agents]]` entry defines a template. Adding it copies its model, effort
and optional instructions. Use `agents = []` in place of the tables to start
with only the client choices. Antigravity ACP takes a model family and a
separate thinking level. The model browser separates the combined IDs printed
by `agy models` for you.

For Narwhal workers, put `max_spawn_depth` above the first table. Your own
agents are at depth zero. Set the limit to `0` to disable spawning, `1` (the
default) for one level of workers or `2` to let those workers delegate again.
Set `spawnable = false` inside a template to reserve it for manual use.
These settings apply to new launches. Existing workers retain their identity
and saved model on resume. The setup screen and **F3** show the current policy.

Tool results, tool arguments and file edits start collapsed in private activity.
Set `expand_tool_results = true` above the first TOML table to open them by
default, including when resuming. Individual clicks survive switching views.
F4 resets those choices. The full record stays in the session database and
F2 always shows the complete approval request.

### Permissions

By default Narwhal leaves coding permissions to each native client. Review your
client settings and workspace trust. A native profile may already allow full access.
The Narwhal messaging tools are meant to run without individual approvals.

**YOLO requests unrestricted tool access.** Only enable it in an environment
where you trust the agents, repository, and incoming content. Narwhal adds no
sandbox of its own.

- Claude Code uses bypass permissions in YOLO mode. OpenCode and custom
  clients receive automatic one-time approvals for ACP tool permission
  requests in this mode. Custom clients also receive their `yolo_args`.
  Native denials can still apply.
- Set `yolo = true` at the top of the config to enable it for all agents.
- The optional `[permissions]` table accepts `"native"` or `"unrestricted"`.
  For agents you add, the exact handle applies. A second copy named `@astra-2`
  uses the global setting unless it has its own entry.
- Workers always use the **template's** permission setting. For example, a
  worker named `@reviewer` spawned from `@neon` uses the override for `@neon`.
  Choosing a different name cannot change access.
- `--yolo` or `--yolo=false` overrides both settings for the current launch,
  including agents added later. The latter selects native policy for everyone.

Saved chats restore the roster and model choices. Permissions always come from
the current invocation. If you use a custom config for permission settings,
pass it again on resume.

## Resume and recovery

```sh
narwhal sessions
narwhal --resume
narwhal --resume SESSION_ID
narwhal -c
```

Use the same directory or pass `-C`. `sessions` prints the list without opening
the UI. `--resume` (or `-r`) opens a picker, newest activity first. Type to filter
by the first message, agent handle or ID, choose a row with ↑ / ↓ or a click,
then press Enter. Ctrl+U clears the filter and Esc cancels.

`--resume SESSION_ID` accepts a unique ID prefix. `--resume-last`, `--continue`
and `-c` all open the most recent session directly.

Opening a session from version 1 or 2 upgrades its database to version 3.
Older binaries cannot reopen an upgraded database. Listing sessions or
browsing the picker leaves their schema unchanged.

On Linux, session databases live under `$XDG_STATE_HOME/narwhal/sessions`
(normally `~/.local/state/narwhal/sessions`). Use `--state-dir PATH` to choose
another location. Each database includes plaintext chats, images, tool activity
and references to native sessions. Keep it private. The clients maintain their
own separate history and credentials.

An offline agent's undelivered messages stay queued. After fixing the client,
use `/restart @name`. If native history was deleted or cannot be reopened,
`/fresh @name` starts a new private session. F3 lists queued and uncertain work.
If a client disconnects mid-turn, the harness cannot know which side effects
happened. Inspect its activity and files before using
`/retry @name ID`. Work already in progress is never automatically replayed
after a disconnect. Detached agents keep their identity and miss new deliveries
until reattached.

See [the architecture](docs/architecture.md) for protocol details and
[verification](docs/verification.md) for offline checks and local client simulations.
