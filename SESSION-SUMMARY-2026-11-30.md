# Relay work summary: 2026-11-30

Local notes; this file isn't committed. `main` is at **b9e2c68**. The latest published
release is **v0.1.11** (c5814e8), and that's what's installed in `~/.local/bin`.

Implementation was done by Sonnet subagents, per `CLAUDE.md`. The main session planned the
work, reviewed every diff, ran the checks, tested in the real desktop app with you, and
handled git and releases.

## 1. Handoff steps 1–4 (morning)

| Commit | What |
|---|---|
| e3fb95f | **Tool limits:** `run_command` gets a 120 s timeout (`timeout_secs` 1–600), honors cancel and caps its output. Every tool result is capped at 64 KiB. `read_file` accepts `offset`/`limit`. |
| ca31ac8 | **Agent loop:** the turn limit is the configurable `max_agent_iterations` (default 25), with a notice when it's hit. Cancel works between tool calls and during approvals. Mock-provider tests. |
| e32462c | **New tools:** `edit_file`, `grep` and `glob`, plus diff previews in approval prompts. **Security fix:** a symlink to a sensitive path can't be read without a prompt. |
| e018db7, 0ba4585 | **CI:** clippy `-D warnings` and a `cargo-deny` audit. Upgraded `zip` 2→9 and `url` to fix 7 advisories. One documented ignore (chrono unmaintained). |

**Release v0.1.10** was published with release notes.

## 2. CLI overhaul (phases 1–3)

| Commit | What |
|---|---|
| 9c6c5ee | **Phase 1:** live Markdown streaming, spinner fixes, Ctrl-C semantics (cancel a turn, deny an approval, exit with 130 at the prompt), color decided per stream. |
| 577f06f, 318a4e7 | **Phase 2:** reedline REPL with history from the encrypted DB (no plaintext history file), Ctrl-R, multi-line paste, Tab completion, and session-scoped "always allow" (sensitive paths always prompt). |
| b915819 | **Editor fallback:** `RELAY_NO_EDITOR=1` / `--no-editor`, plus a raw-mode probe. Under Wine the editor hangs, so use the opt-out there. |
| 68e770f | **Phase 3a:** clap parsing, `--help` everywhere, "did you mean" for typos, full shell completions, errors as JSON with `--json`, piped stdin runs a one-shot. |
| 83a2b8b | **Phase 3b:** flags apply to the current run only (`--save` persists), `--no-save`, lazy MCP start, exit codes (2 usage, 3 auth, 4 provider, 5 not found, 130 canceled). |

## 3. Always agentic

| Commit | What |
|---|---|
| 68aca3c, b77829e, 2529061 | Plan in `docs/always-agentic-plan.md`, plus README wording. |
| 94e7f48 | **Chat/Work removed everywhere.** Plan/Build stays. A saved `"chat"` setting migrates to Plan mode. The CLI keeps deprecation shims for `--mode` and `/mode` for one release. |

## 4. Fixes and polish

| Commit | What |
|---|---|
| 9c99f12 | **Broken pipe:** no crash when output is piped into `head` (exits 141). **MIT license** shown everywhere: About, CLI, Cargo, Windows and macOS metadata, PKGBUILD. |

## 5. Phase 4: shared turn module

| Commit | What |
|---|---|
| 74296b2 | **`relay_engine::turn`:** the accumulator, attachments (8 files / 2 MB), one token estimate and context meter. The CLI moved onto it. |
| e23d07d | **Desktop app and daemon** moved onto it. Fixes: the desktop overwriting usage, the daemon dropping text attachments, mismatched context meters. Failed tools are marked with ✗ or a red icon. |
| 2bc6d30 | **Replies stored chronologically,** with tool cards between the text parts. Verified by you in the desktop app. |

**Release v0.1.11** (c5814e8) was published with full release notes and installed locally from
the GitHub release.

## 6. Local model close prompt (latest, b9e2c68, not released yet)

- **Close prompt:** closing the desktop app while a `llama-server` it started is running asks
  "Shut down the local model server?" (**No** / **Yes**). Esc cancels the close. There's no
  prompt if Relay didn't start the server.
- **Reuse:** after "No", the next launch reuses the running server instead of starting a
  second one.
- **Right model only:** chats go only to a server confirmed to run the requested model
  variant (desktop, CLI and daemon). A refused send keeps your text and attachments.
- **Readable HTTP errors:** "HTTP 501 Not Implemented: …" instead of raw HTML, and the error
  card wraps.
- **Title-bar ✕:** with no server to ask about, it closes immediately again.
- **Tested live with you** using a fake llama-server: the prompt, Yes, No, reuse on the next
  launch, and the title-bar ✕ without a server.

## Open items

- **CI for b9e2c68** was still queued at wrap-up. Check it with
  `gh run list --branch main --limit 1`.
- **Not tested live:** the title-bar ✕ *while* a server is running, on the final build. Unit
  tests cover it.
- **Your installed v0.1.11 has no close prompt yet,** so closing it leaves `llama-server`
  running until the next release (v0.1.12) includes b9e2c68.
- **Roadmap:**
  - CLI phase 5 (tests and docs);
  - a workspace root for file tools;
  - desktop parity: regenerate, always-allow, export, a turn-limit control;
  - automatic context compaction;
  - the CLI as a daemon client;
  - macOS notarization and Windows signing;
  - moving off `chrono`;
  - an American-spelling pass on the repo (the JSON `cancelled` field needs a compatibility
    plan).
- **Temp folders** from testing are under
  `/tmp/claude-1000/-home-csemanpeter-relay/*/scratchpad/` (throwaway data and fake servers).
  They hold no real data and can be deleted.

## Working rules learned today

- Delegate implementation to Sonnet 5.5 subagents. The main session plans, reviews, tests
  and handles git.
- Build releases and installs on GitHub Actions, not locally.
- No `rm -rf` or process killing in briefs. Temp dirs go in the scratchpad and are left in
  place.
- Use American English.
- For desktop UI checks, ask you to look rather than screenshot while you're active.
