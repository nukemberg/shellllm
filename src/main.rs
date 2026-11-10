use std::io::IsTerminal;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};

use shellllm::proto::{self, Request};
use shellllm::{client, daemon, paths};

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

impl From<Shell> for proto::Shell {
    fn from(s: Shell) -> Self {
        match s {
            Shell::Fish => proto::Shell::Fish,
            Shell::Nu => proto::Shell::Nu,
            Shell::Zsh => proto::Shell::Zsh,
            Shell::Bash => proto::Shell::Bash,
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Run the daemon in the foreground.
    Daemon,
    /// Translate a request into a command; prints the command on stdout.
    Ask(AskArgs),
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

#[derive(clap::Args)]
struct AskArgs {
    #[arg(long, value_enum)]
    shell: Shell,
    #[arg(long)]
    shell_version: Option<String>,
    /// Working directory of the shell (default: current directory).
    #[arg(long)]
    cwd: Option<String>,
    #[arg(long, allow_hyphen_values = true)]
    exit_code: Option<i32>,
    #[arg(long)]
    last_cmd: Option<String>,
    /// Shell session id, e.g. fish:$fish_pid.
    #[arg(long)]
    session: Option<String>,
    /// Read NUL-separated history (newest first) from stdin.
    #[arg(long)]
    history_stdin: bool,
    #[arg(long, default_value_t = 10)]
    history_max: usize,
    /// Print the exact provider payload instead of calling the model.
    #[arg(long)]
    dry_run: bool,
    /// Print the full JSON response.
    #[arg(long)]
    json: bool,
    /// Fail instead of starting the daemon when it is not running.
    #[arg(long)]
    no_spawn: bool,
    /// Natural-language request (the shell buffer).
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    buffer: Vec<String>,
}

fn ask(a: AskArgs) -> ExitCode {
    let history = if a.history_stdin && !std::io::stdin().is_terminal() {
        match client::read_history(std::io::stdin().lock(), a.history_max) {
            Ok(h) => h,
            Err(e) => {
                eprintln!("shellllm: reading history: {e}");
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    let cwd = a.cwd.unwrap_or_else(|| {
        std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    });
    let req = Request {
        v: proto::VERSION,
        shell: a.shell.into(),
        shell_version: a.shell_version,
        buffer: a.buffer.join(" "),
        cwd,
        exit_code: a.exit_code,
        last_cmd: a.last_cmd.filter(|s| !s.is_empty()),
        history,
        known_names: None,
        session: a.session,
        dry_run: a.dry_run,
    };
    let resp = match client::ask(&req, &paths::socket_path(), !a.no_spawn) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("shellllm: {e}");
            return ExitCode::FAILURE;
        }
    };
    if a.json || a.dry_run {
        println!(
            "{}",
            serde_json::to_string_pretty(&resp).unwrap_or_default()
        );
        return if resp.error.is_some() {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        };
    }
    if let Some(err) = &resp.error {
        eprintln!("shellllm: {err}");
        return ExitCode::FAILURE;
    }
    if resp.command.is_empty() {
        eprintln!("shellllm: empty answer");
        return ExitCode::FAILURE;
    }
    println!("{}", resp.command);
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Ask(a) => ask(a),
        Command::Daemon => match daemon::run(paths::socket_path()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("shellllm daemon: {e:#}");
                ExitCode::FAILURE
            }
        },
        Command::Init { shell } => match shell {
            Shell::Fish => {
                print!("{}", include_str!("shells/shellllm.fish"));
                ExitCode::SUCCESS
            }
            _ => {
                eprintln!("shellllm: init for this shell is not implemented yet");
                ExitCode::FAILURE
            }
        },
        Command::Log | Command::Doctor => {
            eprintln!("shellllm: not implemented yet");
            ExitCode::FAILURE
        }
    }
}
