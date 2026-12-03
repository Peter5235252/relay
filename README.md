# Relay

Relay is a memory-safe Rust agentic work and chat client with desktop and terminal
interfaces, unifying Gemini, Claude, GPT, Ollama, and OpenAI-compatible models
behind a single interface. The desktop app is built with
[GPUI](https://github.com/zed-industries/zed).

## Features

- Unified model switcher across Gemini, Claude, GPT, Ollama, and local
  OpenAI-compatible endpoints.
- Conversation history with full-text search, grouped sidebar.
- Per-conversation model selection and app-global reasoning effort.
- Plan/Build agent modes with tool approval policies. Every conversation is
  agentic; Plan/Build alone decides what tools can do. The old Chat/Work toggle
  is gone: former Chat mode users start in Plan mode (read-only tools) and can
  switch to Build.
- Settings, cross-session memory, custom instructions, and personality presets.
- Markdown transcript, usage and cost tracking, Markdown export.
- SQLCipher-encrypted conversation history, local full-text search.
- API keys sealed with ChaCha20-Poly1305 before storage in the OS keyring
  (never stored in the database).

## Security

Relay keeps all conversation data in a single SQLCipher database under the
local data directory. On first launch Relay generates a random 256-bit master
key, stores it in the OS keyring, and derives separate keys with HKDF-SHA256 for
the database and for sealing API keys. Existing plaintext databases and
plaintext keyring entries are migrated automatically.

For headless environments without a keyring, set `RELAY_MASTER_KEY` to 64 hex
characters. Keep that value secret: it unlocks the local database.

## Installation

Relay ships prebuilt binaries for Linux, macOS, and Windows from
[GitHub Releases](https://github.com/Peter5235252/relay/releases).

### Linux (x86_64)

Download `relay-linux-x86_64.tar.gz`, extract it, and run `./relay-linux-x86_64`.
The archive also contains `relay-cli`, `relay-clear`, `relay-daemon-client`, the
`.desktop` entry, and icons for a system-wide install.

### macOS (Apple Silicon and Intel)

Download `Relay-<version>-macos-universal.dmg`, open it, and drag `Relay` into
`Applications`. The DMG also includes `relay-cli`, `relay-clear`, and
`relay-daemon-client` in its `CLI` folder. The app is a universal binary,
ad-hoc signed for both
architectures; on first launch, right-click `Relay` and choose **Open** to get
past Gatekeeper's unidentified-developer warning.

The `.tar.gz` archive is available for scripted installs: it contains
`Relay.app` plus standalone `relay`, `relay-cli`, `relay-clear`, and
`relay-daemon-client` binaries. The CLI binaries are ad-hoc signed. If macOS
quarantines a downloaded copy, clear the flag once with
`xattr -dr com.apple.quarantine Relay.app relay-cli relay-clear relay-daemon-client`.

### Windows 11 (x64)

Download `relay-setup-windows-x64.exe` and run the installer, or use
`relay-windows-x64.zip` for a portable copy. Windows 10 is not supported.

### Build and install from source (Linux, macOS, Windows 11)

The repository includes one cross-platform installer, `install.py`. It installs
native build dependencies where supported, bootstraps the pinned Rust toolchain,
builds the desktop app and CLI, and installs them for the current user. Python
3.10 or newer is required.

```sh
git clone https://github.com/Peter5235252/relay.git
cd relay

# Linux and macOS
python3 install.py
```

On Windows 11, install Python 3.10 or newer first (for example, with
`winget install --id Python.Python.3.13 --exact`). Open a new PowerShell
window, then run:

```powershell
py -3 install.py
```

The Linux installer supports apt-based distributions (Debian, Ubuntu 24.04/26.04
LTS and derivatives), Void, Arch-based distributions, Fedora, RHEL-compatible
systems, openSUSE, Alpine, and Gentoo. It uses `sudo` or `doas` to install
system packages. On RHEL, enable the required AppStream and CodeReady Builder
repositories; some packages may also require EPEL.

On macOS, install Xcode Command Line Tools and Homebrew first. The script uses
Homebrew to install CMake, pkg-config, and the Fontconfig runtime library. On Windows 11, it can install Visual
Studio 2022 Build Tools with the C++ workload and Windows 11 SDK, plus CMake,
through winget.

Use `--skip-system-deps` when the required native packages are already installed,
`--no-install` to build without copying the executables into user install
locations, or `--debug` for a faster debug build. Unrecognized Linux
distributions can use `--skip-system-deps` after installing equivalent GPUI
development packages manually.

## Attachments

Relay accepts image attachments (PNG, JPEG, GIF, WebP) in both the desktop
app and the CLI:

- Desktop: click `+`, drag-and-drop files onto the composer, or paste a path.
- CLI: `relay-cli --image ./photo.png "describe this"` or `/image ./photo.png`
  inside the REPL.

Images are stored inside the encrypted SQLCipher database alongside the
conversation.

## Building from source

For a one-command build and per-user installation, run `python3 install.py`
on Linux/macOS or `py -3 install.py` on Windows 11. The installer handles
supported native dependencies and the Rust toolchain before building both apps.

With prerequisites already installed, build both applications from the
repository root on any supported platform:

```sh
cargo relay-build
```

This creates `relay` (desktop and daemon), `relay-cli` (terminal client),
`relay-clear` (clears the terminal screen and scrollback), and `relay-daemon-client` (IPC reference
client) under `target/release` or `target\\release` on Windows. A plain
`cargo build` also builds every binary in the debug profile.

The repository sets `RUST_FONTCONFIG_DLOPEN` for
`yeslogic-fontconfig-sys`. Fontconfig is loaded at runtime, so builds no longer
need `fontconfig.pc` or the Fontconfig development package at compile time.
The Fontconfig shared library is still required at runtime. The installer supplies it through the
Linux distribution packages or Homebrew on macOS.

To build only one application, select its package:

```sh
cargo build --release --locked -p relay-ui
cargo build --release --locked -p relay-cli
```

Run an application from the checkout with `cargo run -p relay-ui` or
`cargo run -p relay-cli --bin relay-cli`.

To see where desktop startup time goes, launch `relay` with
`RELAY_STARTUP_TRACE=1`: it prints the milliseconds elapsed at each boot step
(keyring, database, window, first frame) to stderr, and nothing otherwise.

## Command line

The terminal client shares the same engine, settings store, history, keys, and
personality presets as the desktop app. Generation controls match the desktop
Settings panel. Chat flags such as `--model`, `--approval` or `--temperature`
apply to that run only and never change your saved settings; add `--save` to
also store them as the defaults, or use `relay-cli settings set` and
`relay-cli model <slug>`.

```sh
cargo relay-build
cargo run --release -p relay-cli --bin relay-cli

relay-cli "explain this repository"
relay-cli chat --reasoning high --temperature 0.3 --max-output 1024
relay-cli -p "write a haiku" --preset concise --json
relay-cli settings set temperature 0.7
relay-cli --approval all --save "run the tests"   # also makes `all` the default
relay-cli --no-save "one-off question"            # nothing is stored
relay-cli models
```

`--max-output 0` uses the model's default output limit. `relay-cli --help`
and `relay-cli <command> --help` (also `relay-cli help <command>`) describe every
command and flag. `relay-cli help chat` lists the chat flags together with the
slash commands such as `/temperature`, `/max-output`, and `/instructions`; `/help`
inside the interactive client prints the same slash-command list.

Words that are not a command are sent as a prompt (`relay-cli explain this`).
A mistyped command such as `relay-cli sesions list` is rejected with a
suggestion instead; quote the prompt or use `relay-cli ask ...` to send it. With
no arguments, `relay-cli` opens the interactive chat on a terminal and answers
once from piped stdin otherwise (`echo "hi" | relay-cli`); `relay-cli chat` always
starts the interactive client. `relay-cli completions <bash|zsh|fish|powershell|elvish>`
prints a completion script generated from the command tree.

In the interactive client the setting commands (`/model`, `/plan`, `/build`,
`/approval`, `/reasoning`, `/temperature`, `/max-output`,
`/instructions`, `/thinking`, `/preset`) change the current session only. End one
with `--save` (for example `/approval all --save`) to keep it as the default.
`/model` always switches the current conversation's model; `sessions model <id>
<slug>` changes only that conversation.

`--no-save` (alias `--ephemeral`) runs a one-shot prompt (`relay-cli "..."`, `ask`,
`-p`, or piped stdin) without creating a conversation or storing messages; with
`--json` the `conversation_id` is `null`. It cannot be combined with `--session`
or `--save`, and the interactive chat does not accept it.

### Workspace root

`--workspace <DIR>` (short `-C`, or the `RELAY_WORKSPACE` environment variable;
the flag wins) sets the workspace root for one run. Without it the root is the
current directory. A missing directory or a plain file is a usage error (exit
code 2). The root is never saved, and `--save` does not store it. In the
interactive client `/workspace` prints the root and `/workspace <dir>` switches
it for the rest of the session (relative paths start at the current root, `~`
works); switching clears the session's per-path "always allow" approvals. The
start banner, `/info`, and `status` show the root, and `status --json` has a
`workspace` field.

The desktop app keeps a folder per conversation (the chip in the composer;
existing conversations use your home folder), and the CLI records its root on
conversations it creates. The daemon's `chat.start`/`chat.send` accept an
optional `workspace` param (see [docs/daemon.md](docs/daemon.md)).

Relative paths in file tools resolve against the root, and commands run there.
Reading, searching or writing a path outside the root (symlinks are followed)
always asks first, unless the approval policy is `all`. Shell commands can still
reach outside the root once you approve them.

Only commands that can use tools (the chat, one-shot prompts, and `mcp ...`) start
the configured MCP servers; `sessions`, `settings`, `keys`, `status` and the other
management commands do not, and `status` only reports how many are configured.

Exit codes:

| Code | Meaning |
| ---- | ------- |
| 0 | Success (a tool call you deny is not a failure) |
| 1 | Other error |
| 2 | Usage error: bad arguments, flags or values |
| 3 | Authentication: missing or rejected API key, keyring or vault locked |
| 4 | Provider: network, HTTP or model API error |
| 5 | Not found: unknown conversation, model or preset |
| 130 | Interrupted: Ctrl-C ended a one-shot answer (or exited the chat prompt) |

With `--json`, a failed one-shot still prints one JSON object (with `error` set)
and then exits with the matching code; a cancelled one has `"cancelled": true`
and exits 130.

On a terminal the interactive client uses a line editor (history, tab
completion, multi-line input). If the terminal cannot enter raw mode the client
notices at startup and falls back to plain line input. To force plain input, run
`relay-cli chat --no-editor` or set `RELAY_NO_EDITOR=1` (any non-empty value
except `0`).

Opening the interactive chat on a terminal clears the screen and scrollback
first, so the session starts clean. Scripts and pipes are never affected (only
when both stdin and stdout are terminals). To keep your existing screen, pass
`--no-clear`, set `RELAY_NO_CLEAR=1` (any non-empty value except `0`), or save
`relay-cli settings set clear_on_start false`.

## Daemon and IPC clients

`relay --daemon` runs the same engine without a window and serves it over local
IPC. Native clients can stream chat turns, manage conversations, settings,
models, tools, presets, and memory without opening the encrypted database or
reimplementing provider behavior. The GPUI app remains the default client.

```sh
RELAY_MASTER_KEY=<64 hex characters> relay --daemon
```

On Unix the daemon listens on a private Unix socket under
`$XDG_RUNTIME_DIR/relay` (override with `RELAY_DAEMON_DIR`); on Windows it binds
a loopback TCP port. Clients read `daemon.json` for the endpoint and
`daemon.token` for authentication. The protocol is newline-delimited JSON-RPC
2.0 with streaming notifications for text, reasoning, usage, tools, and
approvals.

Release archives and `install.py` include `relay-daemon-client`. From a source
checkout, `cargo relay-build` builds it alongside the other binaries; to build
only the client:

```sh
cargo build --release --locked -p relay-daemon --bin relay-daemon-client
relay-daemon-client status
relay-daemon-client --model claude-sonnet-5-5 send "write a haiku"
relay-daemon-client shutdown
```

See [docs/daemon.md](docs/daemon.md) for discovery, the full method and event
list, approval handling, and Rust client examples.

## Platform support

| Platform             | Desktop app | CLI | Daemon IPC | Integrated terminal | Bundled local models |
| -------------------- | ----------- | --- | ---------- | ------------------- | -------------------- |
| Linux x86_64         | ✓           | ✓   | ✓          | bash/zsh            | ✓ (Vulkan)           |
| Linux arm64          | ✓           | ✓   | ✓          | bash/zsh            | ✓ (CPU)              |
| macOS arm64 + x86_64 | ✓           | ✓   | ✓          | zsh                 | ✓ (Metal)            |
| Windows 11 x64       | ✓           | ✓   | ✓          | PowerShell / pwsh   | ✓ (Vulkan)           |
| Windows arm64        | ✓           | ✓   | ✓          | PowerShell / pwsh   | ✓ (CPU)              |

Prebuilt release archives are produced for Linux x86_64, macOS (universal), and
Windows x64. The other rows build from source with the bundled llama.cpp
archive for that target.

On Windows the desktop terminal, `relay-cli shell`, and the model's
`run_command` tool all use PowerShell (`pwsh` when installed, otherwise
Windows PowerShell). On macOS they use zsh. Linux uses bash or the login shell.
Set `RELAY_SHELL` to override the interactive shell.

Linux, macOS, and Windows binaries are built and tested by GitHub Actions.

## License

MIT. See [LICENSE](LICENSE).
