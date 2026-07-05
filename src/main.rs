//! wsl3: an in-progress reimplementation of the Windows Subsystem for Linux 2 CLI/VM control
//! plane, built on the Host Compute System (HCS) API directly instead of `wslservice.exe`.
//!
//! The top-level argument surface intentionally mirrors `wsl.exe` (see `wsl.exe --help`) so this
//! binary can act as a drop-in during development. Most management subcommands (`--install`,
//! `--export`, etc.) are not implemented yet; seeing them fail with "not implemented" is expected.
//!
//! The `rdp-test` subcommand hosts an unrelated, lower-level IronRDP/RAIL test client (see
//! `rdp_test.rs`), kept around to resume that work later.

#[cfg(windows)]
mod agent_client;
#[cfg(windows)]
mod console;
#[cfg(windows)]
mod hcs;
#[cfg(windows)]
mod hvsocket;
#[cfg(windows)]
mod initramfs;
mod rdp_test;
#[cfg(windows)]
mod vm;

use anyhow::Context as _;
use clap::{Parser, Subcommand};

/// Windows Subsystem for Linux (wsl3 reimplementation).
#[derive(Parser, Debug)]
#[command(name = "wsl3", version)]
struct Cli {
    /// Run the specified distribution.
    #[arg(short = 'd', long = "distribution")]
    distribution: Option<String>,

    /// Run as the specified user.
    #[arg(short = 'u', long = "user")]
    user: Option<String>,

    /// Sets the specified directory as the current working directory.
    #[arg(long = "cd")]
    cd: Option<String>,

    /// Execute the specified command line without using the default Linux shell.
    #[arg(short = 'e', long = "exec")]
    exec: Option<String>,

    /// Lists distributions.
    #[arg(short = 'l', long = "list")]
    list: bool,

    /// (with --list) Show detailed information about all distributions.
    #[arg(long = "verbose")]
    verbose: bool,

    /// (with --list) Only show distribution names.
    #[arg(short = 'q', long = "quiet")]
    quiet: bool,

    /// Terminates the specified distribution.
    #[arg(short = 't', long = "terminate")]
    terminate: Option<String>,

    /// Terminates all wsl3-managed VMs.
    #[arg(long = "shutdown")]
    shutdown: bool,

    /// (dev, not part of the real wsl.exe CLI) Path to an ext4 `.vhdx` (e.g. one produced by
    /// `wsl --import`) to boot directly into, with an interactive serial console.
    #[arg(long = "vhdx")]
    vhdx: Option<String>,

    /// (dev) Dump the real `wslservice.exe`-owned VM's live HCS properties for comparison.
    #[arg(long = "dump-wsl-vm-properties")]
    dump_wsl_vm_properties: bool,

    /// Command line to run inside the distribution (after `--`, or trailing positional args).
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,

    #[command(subcommand)]
    dev: Option<DevCommand>,
}

#[derive(Subcommand, Debug)]
enum DevCommand {
    /// IronRDP/RAIL test client, unrelated to VM control (see `rdp_test.rs`).
    RdpTest(rdp_test::RdpTestArgs),
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    setup_logging()?;

    match cli.dev {
        Some(DevCommand::RdpTest(args)) => rdp_test::run(args),
        None => run_wsl(cli),
    }
}

fn setup_logging() -> anyhow::Result<()> {
    use tracing::metadata::LevelFilter;
    use tracing_subscriber::EnvFilter;
    use tracing_subscriber::prelude::*;

    let fmt_layer = tracing_subscriber::fmt::layer().compact();

    let env_filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::WARN.into())
        .with_env_var("WSL3_LOG")
        .from_env_lossy();

    tracing_subscriber::registry()
        .with(fmt_layer)
        .with(env_filter)
        .try_init()
        .context("failed to set tracing global subscriber")?;

    Ok(())
}

#[cfg(not(windows))]
fn run_wsl(_cli: Cli) -> anyhow::Result<()> {
    anyhow::bail!("VM control is only implemented on Windows (HCS is a Windows-only API)")
}

#[cfg(windows)]
fn run_wsl(cli: Cli) -> anyhow::Result<()> {
    if cli.dump_wsl_vm_properties {
        let json = vm::dump_wsl_vm_properties().context("dump real WSL VM properties")?;
        println!("{json}");
        return Ok(());
    }

    if let Some(name) = cli.terminate {
        return vm::terminate_by_id(&name).with_context(|| format!("terminate `{name}`"));
    }

    if cli.shutdown {
        for (id, _state) in vm::list().context("list wsl3 VMs")? {
            vm::terminate_by_id(&id).with_context(|| format!("terminate `{id}`"))?;
        }
        return Ok(());
    }

    if cli.list {
        let systems = vm::list().context("list wsl3 VMs")?;
        if systems.is_empty() {
            println!("No wsl3 VMs are registered.");
            return Ok(());
        }
        for (id, state) in systems {
            if cli.quiet {
                println!("{id}");
            } else {
                println!("{id}\t{state}");
            }
        }
        return Ok(());
    }

    let distribution = cli
        .distribution
        .unwrap_or_else(|| "wsl3-default".to_owned());

    let com_pipe = cli
        .vhdx
        .as_ref()
        .map(|_| format!(r"\\.\pipe\wsl3-{distribution}-com1"));

    let vm_config = vm::VmConfig {
        disk_path: cli.vhdx.clone(),
        com_pipe: com_pipe.clone(),
        ..vm::VmConfig::default()
    };

    println!("Creating and starting VM `{distribution}`...");

    let vm = vm::Vm::create_and_start(&distribution, &vm_config).context("create and start VM")?;

    println!("VM `{}` started.", vm.id());

    if cli.user.is_some() {
        println!(
            "Note: --user is not implemented yet (wsl3-agent always runs as root); ignoring it."
        );
    }

    let argv: Vec<String> = if let Some(exec) = &cli.exec {
        exec.split_whitespace().map(str::to_owned).collect()
    } else {
        cli.command.clone()
    };

    if !argv.is_empty() {
        let options = agent_client::ExecOptions {
            argv: &argv,
            cwd: cli.cd.as_deref(),
            uid: None,
        };
        let code = agent_client::exec(vm.id(), options).context("exec in guest")?;
        std::process::exit(code);
    }

    match com_pipe {
        Some(pipe) => {
            println!("Attaching serial console ({pipe})... (Ctrl+D / EOF on stdin to detach)");
            console::interactive(&pipe).context("interactive console")?;
        }
        None => {
            println!(
                "Note: no --vhdx given, so this VM has no root filesystem and will exit shortly (kernel panic)."
            );
        }
    }

    Ok(())
}
