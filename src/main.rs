use std::io::IsTerminal;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};

use shellllm::proto::{self, Request};
use shellllm::{client, daemon, install, paths};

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
    /// Print candidate commands as they are found: `source<TAB>command` lines.
    Suggest {
        /// Ask the remote tiers instead of the local ones.
        #[arg(long)]
        remote: bool,
        /// Say what the given command line does instead, using this machine only.
        #[arg(long, conflicts_with = "remote")]
        explain: bool,
        #[command(flatten)]
        ask: AskArgs,
    },
    /// Record that a suggestion was used, so later ones can learn from it.
    Accept {
        #[arg(long, value_enum)]
        shell: Shell,
        #[arg(long)]
        request: String,
        #[arg(allow_hyphen_values = true)]
        command: String,
    },
    /// Print the shell integration snippet.
    Init {
        #[arg(value_enum)]
        shell: Shell,
    },
    /// Install the shell integration so it loads in every new shell.
    Install {
        #[arg(value_enum)]
        shell: Shell,
        /// Write here instead of the shell's default location.
        #[arg(long)]
        path: Option<std::path::PathBuf>,
        /// Overwrite a file that shellllm did not write.
        #[arg(long)]
        force: bool,
        /// Print what would be written and where, change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show or summarize the suggestion log.
    Log(LogArgs),
    /// Check config, API key, socket and installed tools.
    Doctor,
}

#[derive(clap::Args)]
struct LogArgs {
    /// Only entries newer than this: 30m, 12h, 7d.
    #[arg(long, default_value = "30d")]
    since: String,
    /// Also list the N most recent requests.
    #[arg(long, default_value_t = 0)]
    recent: u32,
    /// Delete every logged request.
    #[arg(long)]
    purge: bool,
}

fn parse_age(s: &str) -> Option<i64> {
    let (n, unit) = s.split_at(s.len().checked_sub(1)?);
    let n: i64 = n.parse().ok()?;
    let mult = match unit {
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        "w" => 7 * 86400,
        _ => return None,
    };
    Some(n * mult)
}

fn log_cmd(a: LogArgs) -> anyhow::Result<()> {
    use shellllm::log;
    let path = paths::log_db();
    if !path.exists() {
        println!("no log yet at {}", path.display());
        return Ok(());
    }
    let c = log::open(&path)?;
    if a.purge {
        println!("purged {} requests", log::purge(&c)?);
        return Ok(());
    }
    let age = parse_age(&a.since).ok_or_else(|| anyhow::anyhow!("bad --since {:?}", a.since))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;
    let s = log::summarize(&c, now - age)?;
    let pct = |n: u64| {
        if s.requests == 0 {
            0.0
        } else {
            100.0 * n as f64 / s.requests as f64
        }
    };
    println!("requests (last {}): {}", a.since, s.requests);
    println!("answered: {} ({:.0}%)", s.answered, pct(s.answered));
    for (tier, n) in &s.by_tier {
        println!("  tier {tier}: {n} ({:.0}%)", pct(*n));
    }
    println!("escalated: {} ({:.0}%)", s.escalated, pct(s.escalated));
    println!("latency p50/p95: {} / {} ms", s.p50_ms, s.p95_ms);
    println!(
        "outcome: accepted {} ({:.0}%), edited {} ({:.0}%), discarded {} ({:.0}%), unknown {}",
        s.accepted,
        pct(s.accepted),
        s.edited,
        pct(s.edited),
        s.discarded,
        pct(s.discarded),
        s.unknown
    );
    println!(
        "tokens: in {} out {} cached {}",
        s.tokens_in, s.tokens_out, s.tokens_cached
    );
    if a.recent > 0 {
        println!();
        for r in log::recent(&c, a.recent)? {
            let tier = r.tier.map_or("-".into(), |t| t.to_string());
            println!(
                "[t{tier} {:>5}ms {:<9}] {}  =>  {}",
                r.total_ms, r.outcome, r.request, r.suggestion
            );
        }
    }
    Ok(())
}

fn install_cmd(
    shell: Shell,
    path: Option<std::path::PathBuf>,
    force: bool,
    dry_run: bool,
) -> anyhow::Result<()> {
    let target = match shell {
        Shell::Fish => install::Target::Fish,
        Shell::Nu => install::Target::Nu,
        Shell::Zsh => install::Target::Zsh,
        Shell::Bash => install::Target::Bash,
    };
    let path = match path {
        Some(p) => p,
        None => install::default_path(target)?,
    };
    let body = install::contents(target);
    if dry_run {
        let how = match target {
            install::Target::Zsh | install::Target::Bash => "add to",
            _ => "write",
        };
        println!("would {how} {}:\n", path.display());
        print!("{body}");
        return Ok(());
    }
    let outcome = match target {
        install::Target::Zsh | install::Target::Bash => install::add_to_rc(&path, &body)?,
        _ => install::write(&path, &body, force)?,
    };
    let verb = match outcome {
        install::Outcome::Created => "installed",
        install::Outcome::Updated => "updated",
        install::Outcome::Unchanged => "already installed",
    };
    println!("{verb}: {}", path.display());
    if !install::on_path() {
        eprintln!(
            "warning: `shellllm` is not on $PATH; the integration calls it by name. \
             Put the binary in a $PATH directory (e.g. `cargo install --path .`)."
        );
    }
    println!(
        "open a new shell (or `exec {}`), then press Ctrl-G.",
        target.name()
    );
    if target == install::Target::Bash && cfg!(target_os = "macos") {
        println!(
            "note: needs bash >= 4 (macOS ships 3.2); login shells only read ~/.bashrc \
             if ~/.bash_profile sources it."
        );
    }
    Ok(())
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

fn request(a: AskArgs) -> Request {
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
    Request {
        v: proto::VERSION,
        shell: a.shell.into(),
        shell_version: a.shell_version,
        buffer: a.buffer.join(" "),
        cwd,
        exit_code: a.exit_code,
        last_cmd: a.last_cmd.filter(|s| !s.is_empty()),
        history,
        known_names: std::env::var(paths::NAMES_ENV)
            .ok()
            .map(|s| s.split_whitespace().map(String::from).collect()),
        // Not an argument: definitions may hold secrets, arguments show in `ps`.
        aliases: std::env::var(paths::ALIASES_ENV)
            .map(|s| shellllm::installed::parse_aliases(&s))
            .unwrap_or_default(),
        session: a.session,
        dry_run: a.dry_run,
        suggest: None,
    }
}

fn suggest(who: proto::Suggest, a: AskArgs) -> ExitCode {
    let json = a.json;
    let mut req = request(a);
    req.suggest = Some(who);
    let mut out = std::io::stdout().lock();
    let result = client::suggest(&req, &paths::socket_path(), |s| {
        use std::io::Write;
        let _ = if json {
            writeln!(out, "{}", serde_json::to_string(&s).unwrap_or_default())
        } else if let Some(e) = &s.error {
            let e: String = e.chars().filter(|c| !c.is_control()).collect();
            eprintln!("shellllm: {}: {e}", s.source);
            Ok(())
        } else {
            let risk = if s.tags.iter().any(|t| t == "destructive") {
                "! "
            } else {
                ""
            };
            writeln!(out, "{risk}{}\t{}", s.source, s.command)
        };
        let _ = out.flush();
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("shellllm: {e}");
            ExitCode::FAILURE
        }
    }
}

fn ask(a: AskArgs) -> ExitCode {
    let (spawn, json) = (!a.no_spawn, a.json || a.dry_run);
    let req = request(a);
    let resp = match client::ask(&req, &paths::socket_path(), spawn) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("shellllm: {e}");
            return ExitCode::FAILURE;
        }
    };
    if json {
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
        Command::Suggest {
            remote,
            explain,
            ask,
        } => suggest(
            match (remote, explain) {
                (true, _) => proto::Suggest::Remote,
                (_, true) => proto::Suggest::Explain,
                _ => proto::Suggest::Local,
            },
            ask,
        ),
        Command::Accept {
            shell,
            request,
            command,
        } => {
            let saved = shellllm::log::open(&paths::log_db())
                .and_then(|c| shellllm::log::accept(&c, shell.into(), &request, &command));
            match saved {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("shellllm accept: {e:#}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::Daemon => match daemon::run(paths::socket_path()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("shellllm daemon: {e:#}");
                ExitCode::FAILURE
            }
        },
        Command::Init { shell } => {
            print!(
                "{}",
                match shell {
                    Shell::Fish => install::FISH_SNIPPET,
                    Shell::Nu => install::NU_SNIPPET,
                    Shell::Zsh => install::ZSH_SNIPPET,
                    Shell::Bash => install::BASH_SNIPPET,
                }
            );
            ExitCode::SUCCESS
        }
        Command::Install {
            shell,
            path,
            force,
            dry_run,
        } => match install_cmd(shell, path, force, dry_run) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("shellllm install: {e:#}");
                ExitCode::FAILURE
            }
        },
        Command::Log(a) => match log_cmd(a) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("shellllm log: {e:#}");
                ExitCode::FAILURE
            }
        },
        Command::Doctor => {
            eprintln!("shellllm: not implemented yet");
            ExitCode::FAILURE
        }
    }
}
