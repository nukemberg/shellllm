use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};

/// Natural language to shell command, fast.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum Shell {
    Fish,
    Nu,
    Zsh,
    Bash,
}

#[derive(Subcommand)]
enum Command {
    /// Run the daemon in the foreground.
    Daemon {
        /// Detach from the terminal (used by auto-spawn).
        #[arg(long)]
        detach: bool,
    },
    /// Translate a request into a command; prints the command on stdout.
    Ask {
        #[arg(long, value_enum)]
        shell: Shell,
        /// Natural-language request (the shell buffer).
        #[arg(trailing_var_arg = true)]
        buffer: Vec<String>,
    },
    /// Print the shell integration snippet.
    Init {
        #[arg(value_enum)]
        shell: Shell,
    },
    /// Show or summarize the suggestion log.
    Log,
    /// Check config, API key, socket and installed tools.
    Doctor,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let name = match cli.command {
        Command::Daemon { .. } => "daemon",
        Command::Ask { .. } => "ask",
        Command::Init { .. } => "init",
        Command::Log => "log",
        Command::Doctor => "doctor",
    };
    eprintln!("shellllm {name}: not implemented yet");
    ExitCode::FAILURE
}
