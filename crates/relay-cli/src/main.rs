//! Relay command-line client.

mod approvals;
mod args;
mod chat;
mod commands;
mod error;
mod input;
mod output;
mod settings_state;
mod slash;

use std::process::ExitCode;

use crate::args::Command;
use commands::CliContext;
use error::CliError;
use relay_store::Store;

#[cfg(unix)]
fn restrict_umask() {
    let _ = rustix::process::umask(rustix::fs::Mode::from_bits_truncate(0o077));
}

#[cfg(not(unix))]
fn restrict_umask() {}

fn main() -> ExitCode {
    // First, so the line editor's panic hook (installed later) wraps it and
    // restores the terminal before this one exits on a closed stdout.
    relay_core::pipe::install_quiet_exit();
    #[cfg(windows)]
    {
        // Windows 11 consoles need virtual-terminal processing enabled before
        // ANSI colors and cursor control render correctly.
        let _ = enable_ansi_support::enable_ansi_support();
    }
    // clap prints help, version and usage errors itself (exit 0 / 2) before
    // any keyring, database, or MCP work happens.
    let command = match args::parse() {
        Ok(command) => command,
        Err(code) => return code,
    };
    // A failing one-shot with --json still answers with a JSON object.
    let json_options = match &command {
        Command::Prompt(options, _) if options.json => Some(options.clone()),
        _ => None,
    };
    let fail = |error: CliError| -> ExitCode {
        if let Some(options) = &json_options {
            let _ = output::json(&chat::json_error(&error.message, options));
        }
        eprintln!("{}", error.message);
        ExitCode::from(error.exit_code())
    };

    restrict_umask();

    // Informational commands must work without a keyring, database, or MCP
    // servers, including on headless CI and servers.
    match &command {
        Command::Clear => {
            output::clear_screen();
            return ExitCode::SUCCESS;
        }
        Command::Version => {
            println!("relay-cli {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Command::Help(topic) => {
            print!("{}", args::help_for(topic));
            return ExitCode::SUCCESS;
        }
        Command::Completions { shell } => {
            print!("{}", args::completions(*shell));
            return ExitCode::SUCCESS;
        }
        _ => {}
    }

    let filter =
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("relay-cli")
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            return fail(CliError::from(format!(
                "Relay could not start its runtime: {error}"
            )));
        }
    };
    let handle = runtime.handle().clone();

    let vault = match relay_engine::vault::Vault::init() {
        Ok(vault) => vault,
        Err(error) => {
            return fail(CliError::auth(format!(
                "Relay could not unlock its encryption key: {error}"
            )));
        }
    };
    let database_key = match vault.database_key() {
        Ok(key) => key,
        Err(error) => {
            return fail(CliError::auth(format!(
                "Relay could not derive its database key: {error}"
            )));
        }
    };
    let store = match Store::open_default(&database_key) {
        Ok(store) => store,
        Err(error) => {
            return fail(CliError::from(format!(
                "Relay could not open its database: {error}"
            )));
        }
    };

    let settings = store.load_settings().unwrap_or_default();
    // Only commands that can call tools pay for (and report failures of)
    // starting the configured MCP servers.
    if commands::needs_mcp(&command) {
        relay_engine::mcp::init_global(&settings.mcp_servers);
    }

    let mut ctx = CliContext::new(store, settings, handle);

    let result = runtime.block_on(commands::dispatch(command, &mut ctx));
    ctx.shutdown();
    let exit_code = ctx.exit_code;

    match result {
        Ok(()) => ExitCode::from(exit_code),
        Err(error) => {
            // An empty message was already reported (e.g. Ctrl-C's "cancelled").
            if !error.message.is_empty() {
                eprintln!(
                    "{}",
                    crate::output::err::red(&format!("error: {}", error.message))
                );
            }
            ExitCode::from(error.exit_code())
        }
    }
}
