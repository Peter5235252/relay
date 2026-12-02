# Relay work summary: 2026-12-01

Local notes; this file isn't committed. `main` is at **e921935**. The latest published
release is **v0.1.12**, and that's what's installed in `~/.local/bin`. Everything below
except v0.1.12 is unreleased.

Implementation was done by Sonnet subagents, per `CLAUDE.md`. The main session planned the
work, reviewed every diff, measured, tested live with you, and handled git and CI. Release
and test binaries were built by GitHub Actions (no local release builds).

## 1. Release v0.1.12

| Commit | What |
|---|---|
| d12b29c (tag v0.1.12) | **Release:** llama-server close prompt, server reuse, right-model routing, readable HTTP errors. Installed from the GitHub release (checksum verified). |

## 2. Workspace root (phases A–D)

| Commit | What |
|---|---|
| 1d75231 | **Phase A, engine:** relative paths resolve against the root. Out-of-root file access always prompts unless approval is "all". Symlink check for `write_file`/`edit_file`. `grep`/`glob` default to the root, and `run_command` runs in it. Commands naming absolute, `~` or `..` paths are no longer auto-approved. The system prompt names the root. |
| aa32423 | **Phase B, CLI:** `--workspace`/`-C`, `RELAY_WORKSPACE`, `/workspace`, shown in the banner and status. |
| ae76ff8 | **Phase C, desktop:** a folder per conversation (DB migration v4 adds `conversations.workspace_path`), folder chip and picker. New chats start in the last folder. A missing folder refuses the send. |
| 2b55fa1 | **Phase D, daemon and CLI:** `chat.start`/`chat.send` take an optional workspace. Resolution order: param, then stored, then daemon cwd. The CLI records the root on new conversations. |
| 2999754 | **Windows test fix:** JSON-escaped paths. |

## 3. Agentic welcome screen

| Commit | What |
|---|---|
| ba7eb47 | New headline and folder-aware cards (home, code project, documents) with Plan/Build badges. Clicking a card fills the prompt and switches mode. |

## 4. Performance

| Commit | What |
|---|---|
| 34768df | **Phase 1:** removed the 30 s google.com ping (offline now comes from real connection failures). No idle polling for the bundled watcher/summarizer. MCP starts in the background after the window opens. Settings load once. Only selected fonts are registered. |
| 40d2a9b | **Phase 2:** virtualized transcript (gpui list), `Arc` messages (no per-frame deep clones), streaming coalesced to ~60 Hz, lazy markdown state. 64 MB LRU image cache (also fixed images in one message sharing an id). Caret stops blinking after 5 s. Keyring, store and settings load on a boot thread. Sidebar and latest conversation load after the first frame. Preset sync only on change. `RELAY_STARTUP_TRACE=1`. |
| 62da4a2 | **Cold boot:** the latest conversation is looked up on the boot thread; finer trace. |
| 479c99e | **GPUI patch:** vendored `gpui-pre-wgpu` 0.3.12 in `third_party/` scans system fonts on a background thread (Linux only). See `third_party/README.md`; drop it once upstream has this. |

Measurements (seeded data: 41 chats, long transcript open; v0.1.12 vs now):

| Metric | v0.1.12 | Now |
|---|---|---|
| Startup CPU | 8.0 s | 0.86 s |
| Idle CPU over 1 min | 10.9 s (~18% of a core; locks up in the long transcript) | 0.31 s (~0.5%) |
| Memory, total / private | 411 / 236 MB | 245 / 72 MB |
| First frame | ~1.5–1.96 s | ~0.33 s (980 system fonts on this machine) |

The CLI was already fast: `--version` ~2 ms, `status` ~18 ms.

## 5. Tray and background mode

| Commit | What |
|---|---|
| 90c8873 | **Tray and background mode:** closing hides to the tray (setting, default on; with no tray it quits as before). Replies keep streaming while hidden. Tray menu: Show / New chat / Stop local model / Quit. Ctrl+Q/Cmd+Q. The local-model prompt moved to quit. One instance per data dir. `ksni` on Linux (no GTK), `tray-icon` on macOS/Windows. `rust-version` 1.92. |
| e921935 | **Clippy fix:** Linux-only items gated so macOS/Windows clippy passes; more startup marks. |

Tested live on KDE by you: it worked flawlessly. An A/B trace showed no startup regression
(~330 ms).

## 6. In progress: branch `bg-extras` (not merged)

| Commit | What |
|---|---|
| d8cda12 | **Notifications and autostart:** system notifications when hidden or unfocused (reply finished, approval needed, failure), using GPUI's built-in notifications. "Start Relay at login" (XDG autostart / LaunchAgent / HKCU Run, only Relay's marked entry). `--hidden`. The Windows installer closes a running Relay, and the uninstaller cleans up. |

CI and release builds were running at wrap-up (runs 46743881157 and 46743886162). Not
tested live yet.

## Open items

- **Check the `bg-extras` builds:** `gh run view 46743881157` and `gh run view 46743886162`.
  Then live-test on KDE (launch with `XDG_CONFIG_HOME` pointed at a scratch dir so the
  autostart toggle doesn't touch the real `~/.config/autostart`), merge, and release v0.1.13
  (version bump, tag, notes, install from the release).
- **Known limits:**
  - Linux `--hidden` start briefly flashes the window.
  - A second launch may not get focus on Wayland (no activation token).
  - On macOS/Windows the "Stop local model" menu item can go stale if the server crashes.
  - Restart Manager may not close a tray-only process on Windows (untested).
  - Emoji/CJK fallback after the font patch isn't visually tested (fallback logic is
    unchanged).
- **Idle wakeups:** `blocking` crate pool threads wake ~2/s (not ours; could set
  `BLOCKING_MAX_THREADS` in the launcher).
- **Leftovers:** `~/.gpui-wgpu-orig-tmp` (468 KB stray copy from a subagent) is safe to
  delete. Scratch test data and fake servers are under
  `/tmp/claude-1000/-home-csemanpeter-relay/*/scratchpad/` (throwaway).
- **Roadmap:**
  - CLI phase 5 (tests and docs);
  - desktop parity: regenerate, always-allow, export, a turn-limit control;
  - context compaction;
  - the CLI as a daemon client;
  - signing and notarization;
  - moving off `chrono`;
  - an American-spelling pass (the JSON `cancelled` field needs a compatibility plan);
  - `relay-cli sessions new` doesn't record a workspace (decide).

## Working rules

- All real work (code, docs, scripts, notes) is done by Sonnet 5.5 subagents. The main
  session plans, reviews, verifies and handles git.
- Builds and installs go through GitHub Actions only, never local release builds.
- No `rm`/`kill`/`timeout` in briefs (you may explicitly authorize a specific stop).
- Never touch `~/.local/share/relay` or the keyring in tests; use `RELAY_DATA_DIR` and
  `RELAY_MASTER_KEY`.
- Use American English.
- Ask you to look rather than screenshotting.
- Push fast-forward only. Feature work goes on branches, built by Actions and merged after
  live checks.
