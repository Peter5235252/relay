# Relay daemon and IPC protocol

`relay --daemon` (or `relay --background`) runs Relay headlessly and serves the
same engine, encrypted store, settings, model catalog, tools, and streaming
provider loop that the GPUI desktop app and `relay-cli` use. It is not a second
implementation: native clients connect to the running process instead of
opening the database or reimplementing provider behavior.

The GPUI application remains the default client. The daemon is an additive
transport for native tools, editor integrations, and automation.

## Starting and discovering the daemon

```sh
RELAY_MASTER_KEY=<64 hex characters> relay --daemon
```

Without an OS keyring, set `RELAY_MASTER_KEY` to the 64-hex-character master
key that unlocks the existing database. On a desktop with a keyring, the daemon
uses the same key as the GUI and CLI.

On Unix the daemon creates a private runtime directory:

```
$XDG_RUNTIME_DIR/relay/
├── daemon.sock   # Unix-domain socket (mode 0600)
├── daemon.json   # discovery document (mode 0600)
└── daemon.token  # authentication token (mode 0600)
```

`RELAY_DAEMON_DIR` overrides the directory. On Windows the daemon binds a
loopback TCP port instead of a Unix socket and writes the same discovery and
token files under the Relay data directory (`%APPDATA%\relay\daemon` by
default, or `RELAY_DAEMON_DIR`).

`daemon.json` is written after the listener is ready:

```json
{
  "protocol": 1,
  "version": "0.1.13",
  "pid": 12345,
  "started_at": "2026-11-28T12:00:00+00:00",
  "endpoint": { "transport": "unix", "path": "/run/user/1000/relay/daemon.sock" },
  "data_dir": "/home/user/.local/share/relay"
}
```

On Windows the endpoint is `{ "transport": "tcp", "address": "127.0.0.1:54321" }`.

The token file contains a fresh random token for each daemon run. Clients must
read it (not guess it) and send it in `initialize`. Files are removed on a clean
shutdown; a stale discovery file means the daemon is not running.

## Transport

- JSON-RPC 2.0, one UTF-8 JSON object per line, terminated by `\n`.
- Requests may carry an `id`; notifications omit it. Responses echo the id.
- Server notifications use `"jsonrpc": "2.0"`, a `method`, and `params`, and
  have no `id`.
- Frames larger than 16 MiB are rejected.
- Requests on one connection may be answered out of order. In particular,
  `chat.cancel` and `approval.respond` can be sent while `chat.send` or
  `chat.wait` is still pending.

Every method except `ping` and `initialize` requires a successful
`initialize` on that connection.

### `initialize`

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"token":"...","client":"my-editor/1.0"}}
```

The response describes the server and its capabilities. A wrong token returns
JSON-RPC error `-32001` and leaves the connection unauthenticated.

### `ping`

Always available, even before authentication. Returns the protocol version and
server version.

## Methods

| Method | Params | Result |
| --- | --- | --- |
| `initialize` | `token`, optional `client` | server version, protocol, capabilities |
| `ping` | none | `pong`, version, protocol |
| `daemon.status` | none | endpoint, uptime, client/turn counts, database path, bundled-model status |
| `daemon.shutdown` | none | `stopping: true`; the process exits shortly after |
| `conversations.list` | optional `archived`, `limit` | `conversations` |
| `conversations.get` | `conversation_id` | `conversation`, `messages`, `compactions` |
| `conversations.create` | optional `model` | `conversation` |
| `conversations.rename` | `conversation_id`, `title` | `conversation` |
| `conversations.delete` | `conversation_id` | `deleted: true` |
| `conversations.archive` | `conversation_id`, optional `archived` (default `true`) | `conversation` |
| `conversations.pin` | `conversation_id`, optional `pinned` (default `true`) | `conversation` |
| `conversations.search` | `query` | `conversations` |
| `conversations.export` | `conversation_id` | `markdown` |
| `settings.get` | none | `settings` |
| `settings.update` | `patch` (JSON object) | merged, normalized `settings` |
| `settings.reload` | none | same as `settings.get` |
| `models.list` | none | curated, bundled, Ollama, and local entries; `default` |
| `models.ensure` | `model`, optional `download` | model readiness and updated settings |
| `tools.list` | none | tools available under current settings |
| `presets.list` | none | personality presets |
| `memory.list` | optional `scope`, `include_global`, `query` | `memories` (see Memory below) |
| `memory.add` | `content`, optional `scope`, `kind`, `pinned` | the memory, including `id` (see Memory below) |
| `memory.delete` | `id` | `deleted: true` |
| `memory.undo` | `token` (from `turn.memory_changed`) | `undone: true`, `message` |
| `chat.start` | turn params | `turn_id`, `conversation_id`, `model` |
| `chat.send` | turn params | `TurnResult` after the turn finishes |
| `chat.wait` | `turn_id`, optional `timeout_ms` | `TurnResult` |
| `chat.cancel` | `turn_id` | `cancelling: true` |
| `chat.compact` | `conversation_id` | `compacted`, `compaction` (see Context compaction below) |
| `approval.respond` | `approval_id`, optional `approved` (default `true`) | decision |

Turn params for `chat.start` and `chat.send`:

```json
{
  "conversation_id": "optional existing id",
  "message": "user text",
  "model": "optional model slug",
  "attachments": [
    {
      "type": "image",
      "media_type": "image/png",
      "data": "<base64 without a data: prefix>",
      "name": "diagram.png",
      "width": 1280,
      "height": 720
    }
  ],
  "turn_id": "optional client-supplied id",
  "workspace": "optional absolute folder path"
}
```

`workspace` sets the turn's workspace root: relative paths in file tools resolve
against it and commands run there. The daemon picks the root in this order:

1. `workspace` from the request. It must be an existing directory.
2. The conversation's stored folder (the `workspace` field of the conversation).
3. The daemon process's current directory.

When `workspace` is given and the turn creates a new conversation, the folder is
stored on it. When it is given for an existing conversation whose stored folder
differs, the stored folder is updated, so other clients (the desktop app) see the
same folder. An absent `workspace` never changes the stored value.

A `workspace` that does not exist or is not a directory, or a stored folder that
no longer exists, fails the call with `-32602` and a message naming the folder;
no turn starts and nothing is created or changed. Reading, searching or writing
a path outside the root always emits `approval.requested`, unless the `tool_approval`
setting is `all`.

Conversation payloads (`conversations.list`, `conversations.get`,
`conversations.create`, and the `conversation` in a `TurnResult`) include
`workspace`: the stored folder as a string, or `null` when none was chosen
(older conversations and ones created without a folder use the fallback above).

`attachments` accepts up to 8 content blocks per message. Two kinds are
supported:

- `{"type": "image", ...}` as shown above.
- `{"type": "text", "text": "..."}` for a text file. The daemon stores the text
  as sent, so frame it the way the CLI and desktop app do, as
  `--- name ---\n<contents>`.

Images and text blocks are each limited to 2 MB (decoded image bytes, or text
bytes). Attachments follow the `message` text in the stored user message, in
the order sent. The daemon never reads files by path, so there are no
path-based attachments. Any other block type, an empty block, an oversized
block, or more than 8 blocks is rejected with `-32602` before anything is
created or stored. A request needs a non-blank `message` or at least one
attachment.

Omit `conversation_id` to create a conversation. `model` defaults to the
conversation's model, then to the app default. A conversation can have only one
active turn; a second `chat.start` for it returns error `-32003`.

`settings.update` merges top-level keys into the current settings and writes the
normalized result to SQLCipher. Read the object from `settings.get` before
patching so a structured value such as `mcp_servers` stays complete.

`models.ensure` with `download: true` can download and start the bundled
Nemotron llama-server. Without it, a missing bundled model returns error
`-32004` and the caller decides whether to trigger the download.

### Context compaction

Long conversations are compacted automatically so a turn never exceeds the
model's limit. Before every model call (including between the iterations of the
agent loop) the daemon estimates the prompt: the provider-reported input tokens
of the previous call plus about four characters per token for what was added
since (1,024 tokens per image), or a pure estimate when no figure is known. When
the estimate passes the trigger, the older messages are summarized by the
conversation's own model and replaced, in the request only, by one labeled
context message at the start; the most recent messages (the last user message,
the turn in progress, and roughly the last 22% of the trigger budget) stay
verbatim, and a tool call is never separated from its result.

Nothing is deleted. The summary is stored with the conversation (a `compactions`
table, schema version 6) and the full transcript stays in `messages`, so
`conversations.get` and `conversations.export` still return every message. The
next turn is built from the latest compaction plus the messages after the
message it covers through.

The trigger is the `compaction_trigger_tokens` setting: a token count (default
`200000`, accepted range 8,000 to 2,000,000) or `null` for off. The effective
trigger is the smaller of that value and the model's **hard ceiling**, the most
the daemon ever sends: the model's input limit or its window minus the output it
reserves, whichever is lower, less a 5% safety margin. Compaction therefore
always happens before the model's limit, even with the setting off. Example
ceilings: about 828,000 tokens for Claude, 876,000 for GPT-6.x (input is capped
at 922,000 inside the 1,050,000 window), 934,000 for Gemini 4 (input and output
share the window), and about 23,000 for a local 32,768-token model. Set it with
`settings.update`, for example `{"patch": {"compaction_trigger_tokens": null}}`.

If summarizing fails, the daemon drops the oldest messages from that request
down to the trigger and sends a `turn.notice`; the turn continues and the stored
transcript is unaffected. A turn fails (with an error on `turn.completed`) only
when even the most recent messages cannot fit under the ceiling.

`chat.compact` compacts one conversation now, even below the trigger, as long as
something is older than the most recent messages. It waits for the summary and
answers with `{"conversation_id", "compacted": true, "compaction": {"id",
"before_tokens", "after_tokens", "summarized_messages", "summary",
"covers_through_message_id", "model"}}`, or `"compacted": false` with a
`message` when there is nothing to compact. A successful call also broadcasts
`turn.compacted` (with `turn_id: null` and `automatic: false`) and
`conversations.changed` with action `compacted`. It returns `-32003` while the
conversation has an active turn. Each `compactions` entry in `conversations.get`
has `id`, `summary`, `covers_through_message_id`, `model`, `tokens_before`,
`tokens_after`, `summarized_messages`, `automatic`, and `created_at`.

### Memory

A memory is a short note carried between sessions. `memory.list` and
`memory.add` return memories with these fields:

| Field | Meaning |
| --- | --- |
| `id`, `content` | Identity and text (trimmed, 1 to 2,000 characters) |
| `scope` | `global`, or `workspace:<canonical absolute path>` |
| `kind` | `preference`, `fact`, `project`, or `note` |
| `source` | `user`, `agent`, or `reflection` |
| `pinned` | Pinned memories always go into the prompt |
| `created_at`, `updated_at`, `last_used_at` | RFC 3339; `last_used_at` is `null` until a prompt carries it |

`memory.list` takes optional `scope` (`global` or `workspace:<absolute path>`),
`include_global` (default `false`; with a workspace `scope`, also return global
memories) and `query` (case-insensitive text match). With no params it returns
every memory in every scope, ordered pinned first, then newest update first.

`memory.add` takes `content` and optional `scope` (default `global`), `kind`
(default `note`) and `pinned` (default `false`); the source is always `user`.
Adding text identical to an existing memory in the same scope returns that
memory with a fresh `updated_at` instead of a copy. Empty or over-long content,
an unknown `kind`, or a malformed `scope` fails with `-32602`.

Older clients that send only `content` and read only `id` and `content` keep
working: the new params all have defaults and the new fields are additive.

#### Agent memory tools

Every turn can use four memory tools (`memory_save`, `memory_update`,
`memory_forget`, `memory_search`). They work in Plan and Build mode, never ask
for approval, and only see global memories plus those of the turn's workspace.
Memories saved this way have source `agent`. Text that looks like a secret
(API keys, tokens, private keys) or exceeds 2,000 characters is refused, and
saving text already stored in the same scope (ignoring case and surrounding
whitespace) changes nothing.

Each change is announced with a `turn.memory_changed` event (see Events). Its
`undo` is an opaque, self-contained token: pass it to `memory.undo` to reverse
the change (delete a saved memory, restore an edited one, or bring back a
forgotten one with its original `id` and timestamps). A save that matched an
existing memory carries a token that does nothing. `memory.undo` fails with
`-32602` for a malformed token or when the memory has since changed in a way
that makes the undo unsafe (an edited memory that was deleted, or a forgotten
memory whose id exists again).

Each turn's system prompt includes the global memories plus those whose
workspace is the turn's workspace root, ranked and capped at about 6,000
characters (pinned first), and marks them as used.

## Events

Authenticated connections receive server notifications for all conversations,
not only their own turns. Clients should filter by `conversation_id` or
`turn_id` when needed.

| Event | Payload |
| --- | --- |
| `turn.started` | `turn_id`, `conversation_id`, `model` |
| `turn.text` | `turn_id`, `conversation_id`, `delta` |
| `turn.thinking` | `turn_id`, `conversation_id`, `delta` |
| `turn.usage` | `turn_id`, `conversation_id`, `usage` (merged across every usage report so far in the turn) |
| `turn.tool_call` | `turn_id`, `conversation_id`, `call` |
| `turn.tool_result` | `turn_id`, `conversation_id`, `id`, `name`, `output`, `is_error` (`true` when the tool failed, was denied, or was cancelled) |
| `turn.notice` | `turn_id`, `conversation_id`, `message` (e.g. agent iteration limit reached; not persisted) |
| `turn.compacted` | `turn_id` (`null` for a `chat.compact` call), `conversation_id`, `id`, `before_tokens`, `after_tokens`, `summarized_messages`, `automatic`, `summary`, `covers_through_message_id` (the summary is already stored; see Context compaction) |
| `turn.memory_changed` | `turn_id`, `conversation_id`, `action` (`saved`, `updated`, `forgotten`), `id`, `summary` (the memory text on one line, at most 120 characters), `undo` (token for `memory.undo`; not persisted) |
| `turn.completed` | the full `TurnResult` |
| `approval.requested` | `turn_id`, `conversation_id`, `approval_id`, `call`, `preview`, and `agent` (only when a `delegate` sub-agent asks, e.g. `Sub-agent · <model name>`; absent for the main agent) |
| `approval.expired` | `approval_id` |
| `conversations.changed` | `conversation_id`, `action` (`created`, `renamed`, `deleted`, `archived`, `pinned`, `message`, `compacted`) |
| `settings.changed` | `settings` |

`TurnResult` contains `turn_id`, `conversation_id`, `model`, visible `text`,
`thinking`, optional `usage` and `cost_usd`, `cancelled`, optional `error`,
optional stored `message_id`, and the refreshed conversation summary.

## Turn flow

Streaming with `chat.start`:

```json
{"jsonrpc":"2.0","id":10,"method":"chat.start","params":{"message":"Explain this file"}}
{"jsonrpc":"2.0","method":"turn.started","params":{"turn_id":"...","conversation_id":"...","model":"claude-sonnet-5-5"}}
{"jsonrpc":"2.0","method":"turn.text","params":{"turn_id":"...","conversation_id":"...","delta":"This file "}}
{"jsonrpc":"2.0","method":"turn.completed","params":{"turn_id":"...","text":"This file ..."}}
{"jsonrpc":"2.0","id":10,"result":{"turn_id":"...","conversation_id":"...","model":"claude-sonnet-5-5"}}
```

Call `chat.wait` to block for the final `TurnResult`, or consume
`turn.completed` notifications. `chat.wait` defaults to a 10-minute deadline and
returns error `-32005` if it expires.

Tool approval is opt-in through settings. When the engine needs approval it
emits `approval.requested`; answer with `approval.respond`. If no client answers
within 120 seconds, the daemon denies the call and emits `approval.expired`.
For `edit_file` and `write_file`, `preview` is a unified diff of the proposed
change (capped at 200 lines / 16 KiB), or the error the edit would fail with;
it is `null` for every other tool.

Cancellation is cooperative: `chat.cancel` cancels the provider stream and tool
loop, and the final `TurnResult` has `cancelled: true`.

## Reference client

Release archives and `install.py` include `relay-daemon-client`. From a source
checkout, `cargo relay-build` builds it alongside the desktop and CLI apps, or
build just this binary:

```sh
cargo build --release --locked -p relay-daemon --bin relay-daemon-client

relay-daemon-client ping
relay-daemon-client status
relay-daemon-client models
relay-daemon-client conversations list
relay-daemon-client --model claude-sonnet-5-5 send "write a haiku"
relay-daemon-client --conversation <id> send "continue"
relay-daemon-client --thinking send "why is the sky blue?"
relay-daemon-client approve <approval_id>
relay-daemon-client shutdown
```

Use `--dir` to point at a non-default runtime directory and `--json` for
machine-readable output.

Rust clients can use the library API:

```rust
use relay_daemon::client::Client;
use serde_json::json;

#[tokio::main]
async fn main() -> Result<(), String> {
    let mut client = Client::connect().await?;
    let status = client.call("daemon.status", json!({})).await?;
    println!("{status}");

    let result = client
        .call_with_events(
            "chat.send",
            json!({"message": "Hello", "model": "claude-sonnet-5-5"}),
            |event| println!("{}", event.method),
        )
        .await?;
    println!("{}", result["text"]);
    Ok(())
}
```

`Client::connect_dir(path)` connects to a specific runtime directory.
`Client::connect_info(info, token)` accepts an already-read discovery document,
which is useful for launchers and tests.

## Errors

| Code | Meaning |
| --- | --- |
| `-32700` | invalid JSON |
| `-32600` | invalid request or oversized frame |
| `-32601` | unknown method |
| `-32602` | invalid params or unknown model |
| `-32603` | internal failure |
| `-32001` | authentication required |
| `-32002` | conversation, turn, or approval not found |
| `-32003` | conflicting turn in the same conversation |
| `-32004` | selected model is not ready (missing key, Ollama model, or bundled download) |
| `-32005` | `chat.wait` deadline exceeded |
| `-32010` | encrypted store failure |

## Security notes

- The runtime directory is mode `0700`; the socket, discovery file, and token
  are mode `0600` on Unix.
- The daemon never listens on a public interface. Windows uses `127.0.0.1` with
  an ephemeral port.
- The token is per run and is compared before any state-changing method runs.
- Provider API keys are never returned over IPC. Configure or rotate them with
  the desktop app or `relay-cli keys`.
- `daemon.shutdown` is authenticated but intentionally available to any
  authenticated client. Run the daemon under the user's own session.
