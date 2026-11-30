# Plan: make Relay always agentic

Status: **implemented (pending release)** (decided 2026-11-30). This ran before CLI
phase 4 (the shared turn runner).

## Decision

Relay drops the **Chat / Work** interaction-mode toggle and the difference between the two
modes everywhere: the desktop app, the CLI, the daemon and settings. Every conversation is
agentic.

- **Plan / Build stays.** It is a separate setting (`agent_mode`). It remains the way to choose
  between read-only and read-write, and so does the tool approval policy (`tool_approval`).
- **Chat-mode usage becomes agentic conversations.** Conversations don't store a mode; it was
  only a global setting. Existing conversations therefore just continue in the agent loop with
  the full tool set for the current Plan/Build mode. Nothing in the conversation database
  needs migrating.

## What Chat mode does today

| Place | Chat-mode behaviour |
|---|---|
| `relay-core/src/settings.rs` | `interaction_mode: String` (`"chat"` or `"work"`, default `"work"`), normalized in `normalize()`, with a serde default. |
| `relay-core/src/tool.rs` | `chat_tool_specs()` returns only `web_search` and `fetch_url`. |
| `relay-engine/src/agent.rs` | `tools_for()` gives Chat mode only `chat_tool_specs()`; Work mode gets `tool_specs(agent_mode)` plus MCP tools. `prepare_request` adds a Chat-only system-prompt paragraph about web tools. |
| `relay-ui/src/chat.rs` | The Chat/Work toggle buttons (~97-115). `is_chat` (~959) turns off the Plan/Build outline and its controls (~1139, ~1326, ~1488). |
| `relay-ui/src/app.rs` | The mode is logged in tracing (~1176). |
| `relay-cli` | `--mode chat\|work`, `/mode`, `settings set interaction_mode`, `Change::InteractionMode` in `settings_state.rs`, `parse_interaction`, and the "Mode: Chat/Work" lines in `status` and `/status`. |
| `relay-daemon` | Settings JSON carries the field. `tests/ipc.rs` sets `interaction_mode: "chat"`. |
| Docs | README "Chat and Work mode toggles" feature bullet, plus the CLI help text and settings key list. |

## Migration for existing users

1. **One-time settings migration on load.** A saved `interaction_mode` of `"chat"` sets
   `agent_mode = Plan`. Plan is the closest agentic equivalent: tools are read-only, so a former
   Chat user doesn't suddenly get file-writing or command tools. Their next conversation is
   agentic and can read files, search and fetch. `"work"` leaves `agent_mode` unchanged. The
   field is then dropped and no longer written back.
   - Implement it as a serde-tolerant step: read the legacy key into an
     `Option<String>` with `#[serde(default, skip_serializing)]`, apply the mapping in
     `normalize()`, and test it with an old settings JSON blob containing
     `"interaction_mode":"chat"` and another containing `"work"`.
   - Old settings files without the key, or with unknown values, load as they do today.
2. **No conversation migration.** History and resumed conversations simply go through the
   agent loop.
3. **Deprecation in the CLI for one release:**
   - `--mode chat` prints a dim warning and acts as `--plan` for that run.
   - `--mode work` prints a warning and does nothing.
   - `/mode` and `settings set/get interaction_mode` print a short "removed: Relay is always
     agentic; use /plan or /build" message.
   - Remove these aliases entirely in the release after that.
4. **Release notes** say that Chat mode is gone, that former Chat users start in Plan mode, and
   how to switch to Build.

## Work breakdown

Delegated to a Sonnet subagent per `CLAUDE.md`; the main session reviews, verifies and pushes.

1. **Core (`relay-core`, `relay-engine`):**
   - Remove `interaction_mode` from `AppSettings`, keeping the legacy-read migration above.
   - Delete `chat_tool_specs()`.
   - `tools_for()` always returns `tool_specs(agent_mode)` plus MCP tools.
   - `prepare_request` uses a single system-prompt paragraph: the current Work wording, which
     still says to use `web_search` rather than claim there's no internet access.
   - Update the engine tests that construct Chat settings (`agent.rs` ~171, ~207).
2. **Desktop app (`relay-ui`):**
   - Remove the Chat/Work toggle.
   - Delete the `is_chat` branches, so the Plan/Build outline and controls always show.
   - Remove the mode from tracing and from any settings-screen control.
3. **CLI (`relay-cli`):**
   - Remove `Change::InteractionMode`, `parse_interaction` and the `interaction_mode` settings
     key.
   - Remove the `--mode` flag and `/mode` slash command (apart from the deprecation shims in
     step 3 of the migration), the "Mode: Chat/Work" status output, and the related help,
     completion and slash-table entries. The drift test must still pass.
   - `/status` and `status` show `Plan`/`Build` plus approval.
4. **Daemon (`relay-daemon`):** drop the field from settings JSON and the IPC test, and update
   `docs/daemon.md` if it mentions the field.
5. **Docs:** remove the README "Chat and Work mode toggles" bullet, update the CLI help and
   README CLI section, and add a release-notes entry.
6. **Tests:**
   - Settings migration (chat→Plan, work unchanged, missing key, unknown value).
   - `tools_for` always includes file tools in Build and read-only tools in Plan.
   - The CLI deprecation shims (warning text, and `--mode chat` → Plan for that run only,
     not saved).
   - The UI compiles without the toggle. Run the full workspace tests, clippy `-D warnings`
     and `cargo deny`.

## Done when

- Nothing in the workspace references `interaction_mode`, `InteractionMode` or
  `chat_tool_specs`, apart from the legacy-read migration and the one-release CLI shims.
- An old settings file with `"interaction_mode":"chat"` loads as Plan mode. Its existing
  conversations resume and can call read-only tools.
- CI passes on Linux, macOS and Windows.

## Where this sits in the roadmap

1. **This plan:** always agentic.
2. **CLI phase 4:** a shared `TurnRunner` in `relay-engine` that collects stream events, merges
   usage, saves conversations, reads attachments and computes the context meter, used by the
   CLI, the desktop app and the daemon. It also fixes the desktop app overwriting usage instead
   of merging it, and the daemon dropping non-image attachments. Doing this plan first means
   the runner has one code path instead of two.
3. **CLI phase 5:** CLI tests (slash commands, `--json` shape, Markdown rendering, exit codes)
   and documentation.
4. **Later:**
   - Split the large files.
   - Real macOS notarization and Windows signing.
   - A desktop-app control for `max_agent_iterations`.
   - Possibly move off `chrono`.
   - Decide whether `relay-cli` should become a daemon client.
   - Cut a release once the CLI work settles; v0.1.10 predates it.
