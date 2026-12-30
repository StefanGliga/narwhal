# Architecture

One Narwhal process owns a conversation and one SQLite connection. Each attached
agent gets a native subprocess, a private event stream, and an MCP endpoint.
Agents run concurrently in the same working directory. No agent is the leader.

```text
    terminal input ─────┐
                         ▼
                  Session ─────── Store ───── session.sqlite3
                    │  ▲
              input │  │ events, including tool calls
                    ▼  │
              per-agent runtime
                │          ▲
      JSON-RPC  │          │  private Unix socket
                ▼          │
           native CLI ── stdio MCP relay
```

## Starting a session

The [setup screens](../src/ui/startup/) and chat share a terminal and one
input stream. For a new conversation, the configured profiles are reusable
templates. The working list starts empty and lives in memory until Start.
Only the selected profiles go to SQLite. Each unique handle gets its own
runtime, even when several profiles use the same model.

The [model browser](../src/runtime/models.rs) queries `codex debug models`,
`agy models` or `opencode --standalone models` on demand. These commands can
contact the provider without creating a coding thread. Claude Code offers
local aliases and custom ACP entries use the models in your config. The editor accepts manual input when the list is
unavailable. The native client still checks the selection at launch.

The [catalog](../src/store/catalog.rs) reads summaries for the canonical
checkout. The picker acquires the session lock only after confirmation.
Resuming skips setup and uses the saved profiles. Display settings, permission
overrides, the spawn depth limit and the pool of templates for future workers
come from the current launch.

## Follow a message

1. The composer parses user commands in [ui/commands.rs](../src/ui/commands.rs).
   Native tools enter through [mcp.rs](../src/mcp.rs). Agent messages cannot
   invoke local slash commands.
2. [chat.rs](../src/chat.rs) resolves the destination and computes the recipients.
   A DM has a canonical pair of handles for storage and a different addressee in
   each direction. Agents can address only a single handle or a subscribed
   channel. The operator's read access is independent of chat membership.
3. [store.rs](../src/store.rs) commits the message, attachments and one delivery
   per other attached agent in a single transaction. The SQLite message ID
   determines order, even when timestamps are identical. A send receipt confirms
   this commit. It makes no claim about when peers will finish.
4. [session.rs](../src/session.rs) dispatches pending work to connected agents.
   The first input of a fresh session includes the roster and
   [harness instructions](../src/introduction.txt), followed by a JSON envelope
   with sender, destination, message, time and ID. This is ordinary user input.
   Further deliveries are new envelopes in the same conversation.
5. The native adapter starts or steers a turn. Tool events, summaries supplied by
   the client, and ordinary assistant text feed private activity. The agent
   posts through `send_message` or asks the operator through `ask_question`.

The sender already has the tool receipt. Echoing the post as another user input
would cause an unnecessary wake-up. There are no other turn limits or filters.

## Narwhal MCP tools

| Tool | Contract |
| --- | --- |
| `send_message(to, message)` | Publish to a subscribed channel or one `@handle`. Returns a message ID. |
| `ask_question(questions, async)` | Ask the human in a private DM. The boolean is required. |
| `spawn_agent(template, task, name?)` | Start a fresh worker. Returns a queued task receipt. |
| `dismiss_agent(agent)` | Detach your idle or offline worker. Its history remains available. |
| `create_chat(name, participants)` | Create a unique `#name` with the sender and at least one other attached participant. |
| `list_chats()` | Return identity, participants and status, accessible chats, depth, maximum depth and available templates. |

The CLI launches the same executable in hidden `mcp-bridge` mode. The relay
copies stdio to a socket inside a private temporary directory. The parent uses
the event stream's handle as the sender. Tool input never chooses the speaker.
Removing a stream also prevents late events from a retired runtime from being
applied to its replacement.

No remote listener or global MCP installation is needed. This is a single-user
tool. Processes running as the same OS user with unrestricted shell access
could access other session files or sockets. Treat all attached agents as trusted.

## Delegating a task

Use the `narwhal` MCP server to distinguish these calls from a native client's
own subagent facilities. `list_chats().spawn_templates` lists the permitted
template handles, backends, models, efforts and permissions for the caller.
Pass a self-contained assignment to `spawn_agent`.

```json
{"template":"@neon","name":"@reviewer","task":"Review the diff for missing tests. Leave files unchanged."}
```

The receipt `{"agent":"@reviewer","task_id":12,"status":"queued"}` means
the [store](../src/store/delegations.rs) committed the new profile, its
parent and template, the assignment DM and its pending delivery together.
Startup runs asynchronously. Omitting `name` allocates a numbered handle.
Detached names remain reserved. The parent cannot override the profile or
permission settings. The worker starts with its own native thread and the
usual introduction, including the identity of the parent and the reporting
rule. No parent transcript is copied.

The [directory](../src/chat.rs) excludes workers from `#common` for reading,
posting and delivery. They can still exchange DMs, use `ask_question` and
participate in groups. Even at maximum depth they may use existing chats and
manage their own workers. The store checks the current policy on every spawn.
Depth comes from the chain of assignments, including detached ancestors.

At the end of each successful worker turn, nonblank final assistant text
becomes a DM to the immediate parent. The parent can be idle or working.
This applies regardless of who sent the input. The report has two extra fields
in both the incoming envelope and history, `"report_for":12` referencing the
original task and `"report_kind":"final"`. A launch or turn failure produces
a fixed notice with `"report_kind":"failure"`. Native errors and partial
output stay in private activity. Silent successes and interrupts produce no
report. The worker can continue to receive follow-ups.

Delivery acknowledgements, the report and its delivery to the parent commit
in one transaction. Only a turn with running deliveries can publish a result.
An unexpected client exit marks running work uncertain. A failed launch
leaves the task queued for an operator restart. Shutting down the harness
does not send a failure message.

The parent can dismiss its own worker once it is idle or offline and has no
open questions. The operator can use the usual stop, detach and attach
commands. Detaching one agent leaves its descendants alone. A report to a
detached parent stays in DM history without scheduling a delivery.

## Questions

The `narwhal` server advertises `ask_question` through MCP. Native JSON-RPC
questions and approvals keep their original names, request IDs and response
handlers. The first user input directs agents to prefer Narwhal for human
decisions. A question tool has no approval operation and no destination field.

Send a nonempty array of questions, preferably one to three per batch.
Each question needs text. Suggested answers are optional strings.

```json
{
  "async": false,
  "questions": [
    {"question": "Which target?", "options": ["Linux", "macOS"]},
    {"question": "What build label?"}
  ]
}
```

The [session](../src/session.rs) assigns the asking DM's message ID to the
batch. Only the MCP call waits for a blocking answer. Other connections, the
UI and the native process can keep working. The answer is also recorded in
the DM, without creating a duplicate delivery to the agent.

```json
{
  "question_id": 12,
  "from": "@user",
  "status": "answered",
  "answers": [
    {"question": "Which target?", "answer": "Linux"},
    {"question": "What build label?", "answer": "nightly"}
  ]
}
```

Declining returns `"status": "declined"` with the same ID and sender.
Interrupting the turn, cancelling the request or losing the MCP connection
closes a blocking question without inventing a human reply. Narwhal sets a
one-hour [Codex MCP tool timeout](https://developers.openai.com/codex/mcp/)
on its private server to allow time to respond. Antigravity keeps its
[native timeouts](https://antigravity.google/docs/mcp/).

With `"async": true`, the same call returns
`{"question_id":12,"status":"pending"}` after writing the question and its
inbox entry in one transaction. Answering or declining removes the entry,
records the human DM referring to question 12 and queues one ordinary
delivery, also in one transaction. The operator can reopen an unanswered
batch after a restart. Detaching hides that agent's pending batches until
reattachment. Unsubmitted text lives only in the UI.

## Native adapters

All clients share newline-delimited JSON-RPC framing and request review in
[runtime/rpc.rs](../src/runtime/rpc.rs) and [runtime/request.rs](../src/runtime/request.rs).
Their turn lifecycles differ.

- [Codex](../src/runtime/codex.rs) starts `codex app-server --stdio` with a
  process-specific MCP definition. Its [App Server protocol](https://developers.openai.com/codex/app-server/)
  acknowledges `turn/start` separately from `turn/completed`. Many message
  IDs can map to the same native turn. A steering request that explicitly
  reports the absence of an active turn is safe to start as a new turn.
  Other errors leave work uncertain. The adapter associates completed answer
  items with their turn ID, independently of streamed activity. Commentary,
  partial answers and native questions stay private.
- [ACP](../src/runtime/acp.rs) passes a private stdio MCP server to each
  native session. It prefers `session/resume` when advertised. A client with
  only `session/load` can replay its history during startup. The adapter
  ignores replayed activity before the first live prompt. It selects model
  and effort through config options, with support for the older ACP model API.
- Antigravity and Claude Code clients advertising prompt queueing can receive
  overlapping `session/prompt` requests. Each request has its own ID. An
  early `end_turn` can acknowledge one while others remain outstanding. The
  adapter waits for the last response and reports only the trailing assistant
  message, grouping chunks by message ID. Tools, plans, reasoning and new
  input clear a pending answer.
- OpenCode advertises `_session/steering`. An injected message joins the
  current turn. A `promptRequired` response leaves it waiting for the
  previous acknowledgement before the next prompt. OpenCode servers in one
  Narwhal process initialize one at a time to avoid simultaneous database
  migrations on first use. Generation remains concurrent.
- Other ACP clients default to serial delivery unless they advertise steering
  or their config enables overlapping prompts. The [configuration](../src/config.rs)
  supplies the executable and arguments. Every client uses the same
  [process lifecycle](../src/runtime/mod.rs), routing and persistence.

The native clients manage authentication, tools, context compaction and
private history. Narwhal stores their session identifiers. It cannot reconstruct
a deleted native context from public chat alone. After confirmation, `/fresh`
records the old native ID in activity, clears the binding and sends the introduction
again with the new session’s first input.

### Permission lifetime

The global and per-handle settings are resolved from the current launch.
Workers use the original template handle for this lookup, including after
reattachment and resume. An agent-chosen name cannot change permissions.
A requested unrestricted run uses `--dangerously-skip-permissions` in
Antigravity, `bypassPermissions` in Claude Code and turn-level `dangerFullAccess`
with `never` approvals in Codex. The Claude adapter gets an allow rule for
Narwhal's own MCP tools. OpenCode and custom ACP clients get one-time
approvals for tool requests when running unrestricted. Custom launch flags
come from `yolo_args` in the active config.

Two observed Codex behaviors affect the implementation. Setting a sandbox on
thread creation can record project trust in the user's config. A resumed thread
can inherit its last turn's permission settings. Consequently the adapter applies
YOLO only at turn start. When resuming, it obtains the current checkout policy
from an ephemeral, prompt-free thread and unsubscribes from it. It supplies the
policy on resume and checks the response before sending any work. Named permission
profiles require Codex's experimental API capability. Account or organization
policy can still restrict the native client.

## Storage and recovery

Each conversation has its own [base schema](../src/schema.sql),
[question inbox](../src/store/questions.sql) and
[worker assignments](../src/store/delegations.sql). Opening an older session
applies the remaining migrations in order in one transaction, after checking
the workspace. Browsing the catalog is read-only. Session directories are
private to the user. A file lock excludes a second owner of the same session.
Each delivery goes through these states.

| State | Meaning | Recovery |
| --- | --- | --- |
| pending | Committed, waiting for the runtime | Dispatch when connected |
| running | Released to the runtime, outcome unknown | Mark uncertain after a crash |
| done | Native turn completed | No automatic action |
| cancelled | User or runtime interrupted it | Explicit retry only |
| uncertain | Runtime failed or disappeared mid-turn | Inspect the checkout before retrying |

SQLite and an external CLI cannot participate in one atomic transaction.
A crash between dispatch and acknowledgement can leave a completed operation
marked uncertain. Avoid replaying it automatically. Retry reuses the original
message and stored attachments for just that recipient.

Detaching preserves the participant, session identifier and group membership.
It excludes the participant from new deliveries. Reattaching restores the same
identity. The operator can always inspect stored DMs.
