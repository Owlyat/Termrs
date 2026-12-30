# Termrs
![Termrs](./termrs.png)

Termrs is a split-pane terminal emulator in its own window, with per-pane MCP
control and P2P sharing. It is written in Rust, needs no external terminal,
renders with [`ratatui`](https://github.com/ratatui/ratatui) on top of `winit`
+ `wgpu`, and emulates each pane with `vt100`.

> Termrs is under active development. Windows is the tested platform today;
> Linux/macOS support exists but is less battle-tested.

## Features

- **Panes and workspaces** — split horizontally/vertically, zoom a pane, and
  keep several workspaces (tabs) with their own layouts. The layout is saved
  and restored on the next run.
- **Keyboard navigation** — Helix-style motions for directional pane focus,
  resizing, and workspace switching.
- **Scrollback and select mode** — browse and yank previous output.
- **Image preview** — Kitty and iTerm2 inline image protocols, so tools such
  as `yazi` can show previews inside a pane.
- **Saved commands** — a SQLite-backed command database with a fuzzy picker,
  plus optional `cheat.sh` import.
- **AI command assist** — ask any local/remote CLI (ollama, `llm`, `aichat`,
  `sgpt`, …) for a command; the answer is typed into the pane for you to
  confirm, never executed silently.
- **Environment variable editor** — palette "Environment variables" opens a
  vim-style editor for a per-user overlay (`env.toml`) applied to new panes on
  Windows, macOS and Linux.
- **MCP server (per pane)** — expose one pane to an MCP client so an AI agent
  can run commands, press keys, click, read the screen, and take screenshots.
  Useful for TUI debugging.
- **P2P terminal sharing** — share a pane through an iroh link rendered by a
  browser (xterm.js) share page.
- **HTTP remote control** — optional local HTTP endpoint for keys, commands,
  status, and screenshots.
- **Theme, font, and window customization** — colors, background image,
  window opacity, fonts and font fallbacks.

## Requirements

- A recent Rust toolchain (edition 2024; `rustup` recommended).
- A GPU/window stack supported by `wgpu` (Vulkan, Metal, DX12, or GL).
- Windows: build tools for the MSVC target.

## Install

```sh
cargo install termrs-term --locked
```

This installs the `termrs` command.

## Build from source

```sh
# Build the terminal and all companion tools
cargo build --release --workspace

# Run the terminal
cargo run --release
# or
target/release/termrs        # termrs.exe on Windows
```

On first run Termrs creates `~/.config/termrs/config.toml`
(`%USERPROFILE%\.config\termrs\config.toml` on Windows) with the built-in
defaults. Print those defaults without starting the UI:

```sh
termrs --print-default-config
```

## Command line

| Flag / subcommand | Meaning |
|-------------------|---------|
| `-c, --config <PATH>` | Use this `config.toml` instead of the default search. |
| `--layout <PATH>` | Use this layout file (default: `layout.toml` next to the config). |
| `--print-default-config` | Print the default config and exit. |
| `--fast [DIR\|COMMAND]` | One shell only; saved workspaces are neither loaded nor overwritten. |
| `--selftest` | Boot the window, draw one frame, exit (smoke test). |
| `--debug` | Write `termrs.log` next to the config. |
| `--debug-dir <DIR>` | Write the log there instead; implies debug logging. |
| `--server <ADDR>` | Start the HTTP remote-control server (e.g. `127.0.0.1:12345`). |
| `split-pane [--dir <DIR>] <CMD...>` | IPC: split the focused pane and run a command. |
| `list` | IPC: print every pane as JSON. |

## Default keybindings

All keys are configurable in `[keys]` (a key spec is a string such as
`"ctrl+shift+left"`, or a list of alternatives).

| Action | Key |
|--------|-----|
| Split horizontally / vertically | `ctrl+s` / `ctrl+v` |
| Close pane | `ctrl+w` |
| Focus next / previous pane | `alt+j` / `alt+k` |
| Focus left / right / up / down | `ctrl+shift+<arrow>` |
| Resize left / right / up / down | `ctrl+shift+alt+<arrow>` |
| Zoom pane (maximize) | `ctrl+shift+z` |
| Zoom in / out / reset | `ctrl+plus` / `ctrl+minus` / `ctrl+0` |
| New workspace | `ctrl+t` |
| Next / previous workspace | `alt+l` / `alt+h` |
| Inbox / workspace menu | `ctrl+o` |
| Scrollback viewer | `ctrl+shift+up` |
| Image viewer | `ctrl+i` |
| Select mode | `ctrl+shift+space` |
| Yank last output | `ctrl+y` |
| Paste | `ctrl+shift+v` |
| Command palette | `ctrl+p` |
| Saved commands picker | `ctrl+r` |
| Save command | `ctrl+shift+r` |
| Edit config | `ctrl+e` |
| Help | `f1` |
| Quit | `ctrl+q` |

## Configuration

The config is TOML. Important sections:

- `[general]` — `shell`, `scrollback`, `font`, `font_size`, `font_fallback`,
  and `mcp_port`.
- `[window]` — `background_image`, `opacity`, `decorations`, and `transparent`.
- `[theme]` — terminal colors, cursor, selection, and UI accents.
- `[keys]` — every binding listed above.
- `[ai]` — the AI CLI `command`, its `prompt`, `use_command_db`, and `timeout_s`.
- `[commands]` — saved-command database path (`db`).
- `[share]` — `page_url`, `allow_control`, and `code_len`.
- `[fx]` — transitions for `open`, `close`, `focus` and `workspace`, each with a
  `_ms` duration (0 = off): `dissolve`, `fade`, `flash`, `coalesce`, `sweep`,
  `slide`, `evolve`, `rainbow`, `metalheart` (Y2K chrome ASCII) or `none`. `border = false` drops the border glow.
- `[mouse]`, `[pane]` — mouse and pane tuning.
- `[[macros]]` — typed-text macros.
- `[[startup]]` — commands typed into chosen panes at startup.

```toml
[[startup]]
workspace = "main"    # workspace name; omit for the first one
pane = 2              # counted from 1, left/top first; omit for 1
command = "cargo watch -x check"
enter = true          # false leaves the command at the prompt
```

The workspace and pane must already exist in the saved layout (use **Save
layout**); otherwise the entry is skipped with a status message. `[[startup]]`
is ignored with `--fast` and `--server`.

Paths: `layout.toml`, `commands.db`, and `termrs.log` live next to the config
unless overridden.

## Theme colors

Choose **Edit theme colors...** in the command palette (`ctrl+p`). `tab` picks
foreground, background, cursor or accent; `up`/`down` picks a channel;
`left`/`right` changes it (with `shift`, by 16); `del` returns the cursor or
accent to automatic. `enter` applies and writes `[theme]` in the config,
`esc` discards.

## Profiles

Open the menu (`ctrl+o`) and go to **Profiles**:

- **Save profile…** saves every workspace (splits and directories) under a name.
- **Load** replaces the current workspaces with a saved profile, closing the
  running shells, and runs the profile's startup commands.
- **Remove** deletes a saved profile.

Each profile is `profiles/<name>.toml` next to the config. A new profile copies
the current `[[startup]]` entries (from the config, or from the profile you
loaded). Edit them in the file; saving over that profile keeps your edits.

## MCP server (control one pane)

Open the command palette (`ctrl+p`) and choose one of:

- **Open MCP server in current pane**
- **Open MCP server splith**
- **Open MCP server splitv**

The pane title shows the server status and the URL is
`http://127.0.0.1:<mcp_port>/mcp` (default port `7331`; set
`[general] mcp_port = 0` to pick a free port each time). Stop the server on the
focused pane from the palette with **Stop MCP server in current pane**; it is
a no-op when that pane has no server.

The MCP server implements the standard `initialize` handshake over Streamable
HTTP, so clients such as opencode and the MCP Inspector can connect directly.
Available tools:

| Tool | What it does |
|------|--------------|
| `termrs_run_command` | Type a command and press Enter. Returns the screen, or waits as `wait_for` asks. |
| `termrs_press_key` | Send a key (Enter, Escape, arrows, F1–F12, a character) with optional modifiers and repeats. |
| `termrs_mouse_click` | Click a zero-based cell in the pane. |
| `termrs_mouse_drag` | Drag between two cells. |
| `termrs_interrupt` | Send Ctrl+C. |
| `termrs_get_screen` | Read the visible screen (plain or `format: "ansi"`). |
| `termrs_screenshot` | Return a PNG of the pane. |
| `termrs_pane_info` | JSON describing the pane (id, title, cwd, shell, liveness). |

`termrs_run_command`, `termrs_press_key`, `termrs_mouse_click` and
`termrs_mouse_drag` accept `wait_for`, which holds the call until there is
something to report:

- `"output"`: the shell command finishes; returns only its output.
- `"change"`: the screen (text, colors or cursor) changes and then stays still
  for `settle_ms` (default 500); returns the screen. Use it for TUIs.

Both give up after `timeout_ms` (default 15000, max 120000). A TUI that is slow
to draw may need a larger `settle_ms`.

```json
{ "name": "termrs_run_command", "arguments": { "command": "cargo test", "wait_for": "output" } }
{ "name": "termrs_press_key", "arguments": { "key": "Down", "wait_for": "change" } }
```

There is deliberately no MCP tool that quits the application.

## Terminal sharing

Use **Share terminal (iroh link)** from the palette to publish the focused
pane. The share page is served at <https://Owlyat.github.io/Termrs/>
(configurable with `[share] page_url`); the generated link looks like
`https://Owlyat.github.io/Termrs/#ticket=<ticket>&code=<code>`. Starting a
share also copies the link and opens a modal QR card so a phone can scan it
directly; `c` re-copies the link, and **Show share QR code** from the palette
reopens the card after closing it with `esc`/`q`. It speaks the same protocol
through the `termrs-share-proto` crate and an iroh QUIC connection (with relay
fallback). **Stop sharing this terminal** ends the session and invalidates the
link.

## Companion tools

The repository also has three small CLI utilities meant to be typed into a
pane. `cargo install termrs-term` does not include them; build them from a
clone.

- **`kalk`** — stdin/args calculator with shell-style booleans
  (`kalk "1 + 1 * 2"`, `echo 1+1 | kalk`).
- **`lp`** — a tiny loop engine for Windows
  (`lp --for x --in 5 {echo $x}`).
- **`piper`** — pipe stdin words into a command template
  (`cat file | piper echo %1%`).

## Development

```sh
# Type-check / lint
cargo clippy --workspace --all-targets

# Run the test suite
cargo test --workspace
```

Unit tests are consolidated per crate under `crates/test/<crate>/test.rs`
(e.g. `crates/test/termrs/test.rs`). Black-box CLI tests stay in
`tests/cli_smoke.rs`.

## Status

Termrs is a work in progress. Expect rough edges, especially outside Windows.
Contributions and issue reports are welcome.
