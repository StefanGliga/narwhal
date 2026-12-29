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

The [model browser](../src/runtime/models.rs) queries `codex debug models`
or `agy models` on demand. These commands can contact the provider without
creating a coding thread. The editor accepts manual input when the list is
unavailable. The native client still checks the selection at launch.

The [catalog](../src/store/catalog.rs) reads summaries for the canonical
checkout. The picker acquires the session lock only after confirmation.
Resuming skips setup and uses the saved profiles. Display and permission
settings come from the current launch.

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
| `send_message(to, message)` | Publish to `#common`, a group, or one `@handle`. Returns a message ID. |
| `ask_question(questions, async)` | Ask the human in a private DM. The boolean is required. |
| `create_chat(name, participants)` | Create a unique `#name` with the sender and at least one other attached participant. |
| `list_chats()` | Return the caller, human, attached agents, common chat and accessible groups. |
| `read_history(chat, before?, limit?)` | Return the latest page before an exclusive message ID, oldest first. Default 20, maximum 100. Includes image names. |

The CLI launches the same executable in hidden `mcp-bridge` mode. The relay
copies stdio to a socket inside a private temporary directory. The parent uses
the event stream's handle as the sender. Tool input never chooses the speaker.
Removing a stream also prevents late events from a retired runtime from being
applied to its replacement.

No remote listener or global MCP installation is needed. This is a single-user
tool. Processes running as the same OS user with unrestricted shell access
could access other session files or sockets. Treat all attached agents as trusted.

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

The two clients share newline-delimited JSON-RPC framing and request review in
[runtime/rpc.rs](../src/runtime/rpc.rs) and [runtime/request.rs](../src/runtime/request.rs).
Their turn lifecycles differ.

- [Codex](../src/runtime/codex.rs) starts `codex app-server --stdio` with a
  process-specific MCP definition. Its [App Server protocol](https://developers.openai.com/codex/app-server/)
  acknowledges `turn/start` separately from `turn/completed`. Many message
  IDs can map to the same native turn. A steering request that explicitly
  reports the absence of an active turn is safe to start as a new turn.
  Other errors leave work uncertain.
- [Antigravity](../src/runtime/agy.rs) starts `agy acp` and passes the MCP
  server when creating or resuming the session. Each
  [ACP prompt](https://antigravity.google/docs/ide/extensions/acp/) has its own
  request ID. Further prompts steer an active turn. The event loop continues
  handling tool calls and human decisions while responses are outstanding.

The native clients manage authentication, tools, context compaction and
private history. Narwhal stores their session identifiers. It cannot reconstruct
a deleted native context from public chat alone. After confirmation, `/fresh`
records the old native ID in activity, clears the binding and sends the introduction
again with the new session’s first input.

### Permission lifetime

The global and per-handle settings are resolved from the current launch.
A requested unrestricted run uses `--dangerously-skip-permissions` in
Antigravity and turn-level `dangerFullAccess` with `never` approvals in Codex.

Two observed Codex behaviors affect the implementation. Setting a sandbox on
thread creation can record project trust in the user's config. A resumed thread
can inherit its last turn's permission settings. Consequently the adapter applies
YOLO only at turn start. When resuming, it obtains the current checkout policy
from an ephemeral, prompt-free thread and unsubscribes from it. It supplies the
policy on resume and checks the response before sending any work. Named permission
profiles require Codex's experimental API capability. Account or organization
policy can still restrict the native client.

## Storage and recovery

The [base schema](../src/schema.sql) and [question inbox](../src/store/questions.sql)
are per conversation. Opening a version 1 session adds the inbox transactionally.
Session directories are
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
