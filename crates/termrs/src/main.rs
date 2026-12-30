//! `termrs` - a terminal emulator that opens its own native window.
//!
//! Panes spawn your shell in a `portable-pty`, output is parsed with `vt100`,
//! and the whole UI is drawn with ratatui into a `winit` + `wgpu` window via
//! `ratatui-wgpu` (no external terminal required). `kalk`, `lp` and `piper`
//! are ordinary commands you type into a pane.
//!
//! Keybindings come from `config.toml` (see `--print-default-config`), and
//! the workspace/pane layout is saved to `layout.toml` (next to the config)
//! and restored on the next run.

// No console window in release builds on Windows: this is a GUI app and the
// extra conhost window is just clutter. Debug builds keep the console so
// `cargo run` output, logs and CLI flags stay visible while developing.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

// Module layout (physical folders, flat logical names via `#[path]` so
// `crate::app`, `crate::pty`, … keep working—see `Architecture/07-module-map.md`):
//   core/     — app state, input, persistence
//   term/     — terminal emulation
//   render/   — window + GPU draw
//   services/ — background servers/integrations
// Within each file, top→bottom: tunables → public types → entry points /
// main loops / event handling → secondary handlers → private helpers.
#[path = "core/app.rs"]
mod app;
#[path = "core/overlays.rs"]
mod overlays;
#[path = "core/workspace.rs"]
mod workspace;
#[path = "core/layout.rs"]
mod layout;
#[path = "core/theme_picker.rs"]
mod theme_picker;
#[path = "core/profiles.rs"]
mod profiles;
#[path = "core/config.rs"]
mod config;
#[path = "core/keys.rs"]
mod keys;
#[path = "core/mouse.rs"]
mod mouse;
#[path = "core/commands_db.rs"]
mod commands_db;
#[path = "core/envcfg.rs"]
mod envcfg;
#[path = "core/cheatsheet.rs"]
mod cheatsheet;
#[path = "core/clipboard.rs"]
mod clipboard;
#[path = "term/pty.rs"]
mod pty;
#[path = "term/ansi.rs"]
mod ansi;
#[path = "term/kitty.rs"]
mod kitty;
#[path = "term/sixel.rs"]
mod sixel;
#[path = "term/scrollback.rs"]
mod scrollback;
#[path = "render/window.rs"]
mod window;
#[path = "render/icon.rs"]
mod icon;
#[path = "render/ui.rs"]
mod ui;
#[path = "render/image_gpu.rs"]
mod image_gpu;
#[path = "render/image_view.rs"]
mod image_view;
#[path = "render/font.rs"]
mod font;
#[path = "services/mcp.rs"]
mod mcp;
#[path = "services/share.rs"]
mod share;
#[path = "services/server.rs"]
mod server;
#[path = "services/ipc.rs"]
mod ipc;
#[path = "services/ai.rs"]
mod ai;
#[path = "services/logging.rs"]
mod logging;

use clap::Parser;

const LONG_ABOUT: &str = "\
Split-pane terminal emulator that opens its own native window
(winit + wgpu via ratatui-wgpu; no external terminal needed).
Workspaces are tabs shown in the top bar, each with its own split layout;
the layout is saved to layout.toml and restored on the next run.
The inbox menu (ctrl+o) lists every workspace with live status: alive
panes, last finished command, and an unread-output dot.
kalk, lp and piper are run as normal shell commands inside a pane.
Views: shift+pageup scrollback, ctrl+i image, f1 big-text help.
Window: [window] background_image, opacity (0..1 over the image),
decorations = false for a borderless window.
Font: set [general] font to a .ttf path (else auto-detected).
Logging: --debug writes termrs.log next to the config; --debug-dir <dir>
writes it there instead (created if missing). Panics are logged too.
All keys are configurable in [keys] (see --print-default-config).";

/// Command-line interface (parsed with clap).
#[derive(Parser, Debug)]
#[command(
    name = "termrs",
    version,
    about = "Split-pane terminal emulator with its own native window.",
    long_about = LONG_ABOUT
)]
struct Cli {
    /// Config file path (default: ~/.config/termrs/config.toml, created
    /// with built-in defaults on first run; falls back to cwd and next to
    /// the binary for development).
    #[arg(short = 'c', long)]
    config: Option<std::path::PathBuf>,
    /// Layout file path (default: layout.toml next to the config).
    #[arg(long)]
    layout: Option<std::path::PathBuf>,
    /// Print the default config.toml and exit.
    #[arg(long)]
    print_default_config: bool,
    /// Open one shell only: saved workspaces are neither loaded nor
    /// overwritten.
    #[arg(long, conflicts_with = "layout")]
    fast: bool,
    /// Boot the window, render one frame, then exit.
    #[arg(long)]
    selftest: bool,
    /// Debug logging to termrs.log in the config directory
    /// (on by default in debug builds).
    #[arg(long)]
    debug: bool,
    /// Write termrs.log into this directory instead (created if missing).
    /// Implies debug logging.
    #[arg(long, value_name = "DIR")]
    debug_dir: Option<std::path::PathBuf>,
    /// IPC client: send a command to the running termrs instance.
    #[command(subcommand)]
    cli: Option<CliCommand>,
    /// Start an HTTP server for remote control (e.g. --server localhost:12345).
    #[arg(long, value_name = "ADDR")]
    server: Option<String>,
    /// Internal: marks this process as the detached master (skips re-spawn).
    #[arg(long, hide = true)]
    master: bool,
    /// Directory to start in, or a command to run in the first pane.
    ///
    /// A single existing directory (also file:// URIs) becomes the current
    /// working directory. Anything else is typed into the first shell after
    /// it starts, which is how exo-open --launch TerminalEmulator passes the
    /// "open terminal here" directory or a Terminal=true desktop entry.
    #[arg(value_name = "DIR|COMMAND", trailing_var_arg = true)]
    args: Vec<String>,
}

/// IPC subcommands (communicate with the running termrs instance).
#[derive(clap::Subcommand, Debug)]
enum CliCommand {
    /// Split the focused pane and run a command in the new pane.
    SplitPane {
        /// Command arguments (e.g. cargo run --release).
        #[arg(trailing_var_arg = true, required = true)]
        args: Vec<String>,
        /// Working directory for the new pane.
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
    },
    /// List all panes as JSON.
    List,
}

fn main() -> std::process::ExitCode {
    #[cfg(windows)]
    attach_parent_console();
    let cli = Cli::parse();
    if cli.print_default_config {
        print!("{}", config::Config::default_toml());
        return std::process::ExitCode::SUCCESS;
    }

    if let Some(cmd) = cli.cli {
        return run_cli(cmd);
    }

    if cli.server.is_some() && !cli.master {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            use std::process::Command;
            let exe = std::env::current_exe().unwrap_or_else(|_| "termrs.exe".into());
            let mut args: Vec<String> = vec!["--server".into()];
            if let Some(ref addr) = cli.server {
                args.push(addr.clone());
            }
            if let Some(ref cfg) = cli.config {
                args.push("--config".into());
                args.push(cfg.to_string_lossy().to_string());
            }
            if let Some(ref layout) = cli.layout {
                args.push("--layout".into());
                args.push(layout.to_string_lossy().to_string());
            }
            if cli.debug {
                args.push("--debug".into());
            }
            if let Some(ref dir) = cli.debug_dir {
                args.push("--debug-dir".into());
                args.push(dir.to_string_lossy().to_string());
            }
            if cli.fast {
                args.push("--fast".into());
            }
            args.push("--master".into());
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            // No logger yet at this point: failures go to stderr directly.
            if let Err(e) = Command::new(exe)
                .args(&args)
                .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
                .spawn()
            {
                eprintln!("termrs: cannot spawn detached server: {e}");
                return std::process::ExitCode::FAILURE;
            }
            return std::process::ExitCode::SUCCESS;
        }
    }

    let cfg = config::Config::load(cli.config.as_deref());
    logging::install_panic_hook();
    logging::install_console_guard();
    if cli.debug || cfg!(debug_assertions) || cli.debug_dir.is_some() {
        init_file_logger(&cfg, cli.debug_dir.as_deref());
    }
    let initial_command = match resolve_launch_args(&cli.args) {
        Ok(command) => command,
        Err(e) => {
            eprintln!("termrs: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let result = if cli.selftest {
        window::run_selftest(cfg, cli.fast)
    } else {
        window::run(
            cfg,
            cli.layout,
            cli.server.as_deref(),
            initial_command,
            cli.fast,
        )
    };
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("termrs: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// Run an IPC client command (split-pane or list).
fn run_cli(cmd: CliCommand) -> std::process::ExitCode {
    let req = match cmd {
        CliCommand::SplitPane { args, dir } => ipc::Request {
            cmd: "split-pane".into(),
            args,
            dir,
        },
        CliCommand::List => ipc::Request {
            cmd: "list".into(),
            args: vec![],
            dir: None,
        },
    };
    match ipc::send_request(&req) {
        Ok(resp) => {
            if resp.ok {
                if let Some(panes) = resp.panes {
                    match serde_json::to_string_pretty(&panes) {
                        Ok(pretty) => println!("{pretty}"),
                        Err(e) => {
                            log::error!("cli: cannot serialize pane list: {e}");
                            eprintln!("termrs: cannot serialize pane list: {e}");
                            return std::process::ExitCode::FAILURE;
                        }
                    }
                } else if let Some(pane_id) = resp.pane_id {
                    println!("{{\"pane_id\": {pane_id}}}");
                }
                std::process::ExitCode::SUCCESS
            } else {
                eprintln!("termrs: {}", resp.error.unwrap_or("unknown error".into()));
                std::process::ExitCode::FAILURE
            }
        }
        Err(e) => {
            eprintln!("termrs: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// Interpret leftover command-line arguments the way a terminal emulator
/// should when another program launches it:
///
/// - a single existing directory (or `file://` URI) becomes the shell's cwd;
/// - anything else is a command line to type into the first pane.
///
/// `exo-open --launch TerminalEmulator` uses both forms: the directory for
/// "Open Terminal Here", the command for `Terminal=true` desktop entries.
fn resolve_launch_args(args: &[String]) -> Result<Option<String>, String> {
    if args.is_empty() {
        return Ok(None);
    }
    if args.len() == 1
        && let Some(dir) = directory_argument(&args[0]) {
            std::env::set_current_dir(&dir)
                .map_err(|e| format!("cannot enter {}: {e}", dir.display()))?;
            return Ok(None);
        }
    Ok(Some(args.join(" ")))
}

/// Return the argument as a directory path when it names one, stripping a
/// `file://` scheme and percent-encoding first. Non-directories are commands.
fn directory_argument(raw: &str) -> Option<std::path::PathBuf> {
    let without_scheme = raw.strip_prefix("file://").unwrap_or(raw);
    let decoded = percent_decode(without_scheme);
    let path = std::path::PathBuf::from(decoded);
    path.is_dir().then_some(path)
}

/// Decode `%XX` escapes (enough for `file://` URIs); invalid sequences are
/// kept verbatim instead of failing.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Reattach to the parent console in release builds on Windows, where this
/// binary has no console of its own (`windows_subsystem`). Rewires stdout
/// and stderr onto it so `--help`, `--version`, `--print-default-config`,
/// `--selftest` and error messages stay visible when launched from a
/// terminal. No-ops when already attached (debug builds, `cargo run`) or
/// when there is no parent console (Explorer launch): output then simply
/// goes nowhere, same as any GUI app.
#[cfg(windows)]
fn attach_parent_console() {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, SetStdHandle, STD_ERROR_HANDLE,
        STD_OUTPUT_HANDLE,
    };
    // GENERIC_WRITE (0x40000000); kept literal to avoid pulling another module.
    const GENERIC_WRITE: u32 = 0x4000_0000;
    unsafe {
        // Stdout already valid: running with a console, nothing to do.
        if !GetStdHandle(STD_OUTPUT_HANDLE).is_null() {
            return;
        }
        // No parent console to attach to.
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return;
        }
        // Reopen stdout/stderr on the parent console. Rust resolves the std
        // handles per write, so rebinding them here is sufficient.
        let name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
        let handle = CreateFileW(
            name.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE {
            return;
        }
        SetStdHandle(STD_OUTPUT_HANDLE, handle);
        SetStdHandle(STD_ERROR_HANDLE, handle);
    }
}

/// Log to `<config-dir>/termrs.log`, or `<debug-dir>/termrs.log` when
/// `--debug-dir` was given. Failures fall back to stderr only.
fn init_file_logger(cfg: &config::Config, debug_dir: Option<&std::path::Path>) {
    let path = match debug_dir {
        Some(dir) => {
            if let Err(e) = std::fs::create_dir_all(dir) {
                eprintln!("termrs: cannot create {}: {e}", dir.display());
            }
            dir.join("termrs.log")
        }
        None => cfg.log_path(),
    };
    logging::init(&path);
}



#[cfg(test)]
#[path = "../../test/termrs/test.rs"]
mod test;
