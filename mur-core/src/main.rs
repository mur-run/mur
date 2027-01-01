use anyhow::Result;
use clap::Parser;
use tracing_subscriber::EnvFilter;

use mur_core::cli::{self, Cli};
use mur_core::{channel_writer, cmd, dispatch};

/// Load .env file from `~/.mur/.env` (preferred), `~/.mur/commander/.env`, or `./.env` (fallback).
fn load_dotenv() {
    let mur_dir = mur_common::home::try_mur_home();
    if let Some(path) = mur_dir.as_ref().map(|h| h.join(".env"))
        && path.exists()
        && dotenvy::from_path(&path).is_ok()
    {
        return;
    }
    if let Some(path) = mur_dir.as_ref().map(|h| h.join("commander").join(".env"))
        && path.exists()
        && dotenvy::from_path(&path).is_ok()
    {
        return;
    }
    let _ = dotenvy::dotenv();
}

/// Windows has a 1 MB default main-thread stack, vs 8 MB on Unix. Our `async fn
/// async_main` Future is large (many subcommand handler states combined via
/// `match cli.command`), and blew the stack on Windows CI. Move the runtime
/// onto a worker thread with an explicit 8 MB stack to match Unix behavior.
fn main() -> Result<()> {
    std::thread::Builder::new()
        .name("mur-main".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("build tokio runtime")
                .block_on(async_main())
        })
        .expect("spawn main worker thread")
        .join()
        .expect("mur-main thread panicked")
}

/// `mur pty` checks for a variable the runtime sets, and passes its own
/// environment on to the program in the terminal. A `.env` file must neither
/// stand in for the one nor leak into the other.
fn wants_dotenv(mut args: impl Iterator<Item = std::ffi::OsString>) -> bool {
    args.nth(1).is_none_or(|command| command != "pty")
}

async fn async_main() -> Result<()> {
    if wants_dotenv(std::env::args_os()) {
        load_dotenv();
    }
    // Before anything else can touch stdin: a parent runtime may have handed
    // us the signing capability there, because a process sealed inside an
    // agent's sandbox cannot read the key from disk. No-op when no handoff was
    // announced; a hard error when one was announced and could not be honored,
    // which is a parent/child protocol mismatch rather than a missing key.
    // Reported by hand because `tracing` has no subscriber yet on this line.
    if let Err(e) = channel_writer::ingest_signing_handoff() {
        eprintln!("mur: {e:#}");
        std::process::exit(1);
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("warn,lance=warn,lancedb=warn")),
        )
        .with_writer(std::io::stderr)
        .init();
    let cli = parse_cli()?;
    let result = dispatch::run(cli).await;
    if let Err(e) = &result {
        cmd::handover_error::record(e);
    }
    result
}

/// Parse argv, honoring the `murmur` symlink: `murmur <names…>` is
/// rewritten to `mur agent cli <names…>`. `murmur` with no agent name
/// falls back to the concierge agent, or says what to run and exits.
fn parse_cli() -> Result<Cli> {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if cli::murmur::is_murmur_invocation(args.first()) {
        let home = cmd::agent::resolve_mur_home()?;
        let concierge = home
            .join("agents")
            .join("mur")
            .join("profile.yaml")
            .is_file();
        return match cli::murmur::map_args(&args[1..], concierge) {
            Some(argv) => Ok(parse_or_exit(Cli::try_parse_from(argv))),
            None => {
                // `do_list` counts an agent whose profile cannot be read; the
                // listing then says what is wrong with it.
                if cmd::agent::lifecycle::do_list().is_ok_and(|agents| agents.is_empty()) {
                    eprint!("{}", cli::murmur::first_agent_help());
                } else {
                    eprintln!("murmur: which agent? Run `murmur <name>` with one of these:");
                    let _ = cmd::agent::cmd_list(false);
                }
                std::process::exit(2);
            }
        };
    }
    Ok(parse_or_exit(Cli::try_parse()))
}

/// `Cli::parse` with one addition: a usage error is also written to the file
/// murmur named (K6), because the agent-composed command that fails to parse
/// is exactly the case the hand-over used to report as a bare exit status.
fn parse_or_exit(parsed: Result<Cli, clap::Error>) -> Cli {
    parsed.unwrap_or_else(|e| {
        if e.use_stderr() {
            cmd::handover_error::record_text(&e.render().to_string());
        }
        e.exit()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use mur_core::cli::Commands;

    /// Helper: parse a full argv and return the `Commands::Ask` variant fields
    /// we care about. Panics on any other variant.
    fn parse_ask(argv: &[&str]) -> (bool, Option<String>) {
        let cli = Cli::try_parse_from(argv).expect("parse argv");
        match cli.command {
            Commands::Ask {
                no_summarize,
                summarize_model,
                ..
            } => (no_summarize, summarize_model),
            _ => panic!("expected Ask variant"),
        }
    }

    /// `mur-daemon` launches a fleet run with Tier 1 pinned off
    /// (`fleet_dispatch::authorize_and_launch`). That pin holds only while
    /// `.env` loading fills in what is absent and never replaces what is set.
    #[test]
    fn dotenv_does_not_replace_a_variable_the_launcher_set() {
        use cmd::fleet::run::{EXEC_FLAG_ENV, EXEC_FLAG_OFF, parallel_exec_enabled};
        let home = tempfile::TempDir::new().unwrap();
        std::fs::write(home.path().join(".env"), format!("{EXEC_FLAG_ENV}=1\n")).unwrap();
        let mut env = mur_common::test_env::EnvGuard::hold();
        env.set_var(mur_common::home::MUR_HOME_ENV, home.path());

        env.set_var(EXEC_FLAG_ENV, EXEC_FLAG_OFF);
        load_dotenv();
        assert!(!parallel_exec_enabled(false), "the launcher's value wins");

        // The same file does switch it on when nothing was set, which is why
        // the launcher has to set it instead of leaving it out.
        env.unset_var(EXEC_FLAG_ENV);
        load_dotenv();
        assert!(
            parallel_exec_enabled(false),
            "an absent variable is filled in"
        );
    }

    #[test]
    fn only_mur_pty_starts_without_a_dotenv_file() {
        let wants = |argv: &[&str]| wants_dotenv(argv.iter().map(Into::into));
        assert!(!wants(&["mur", "pty", "start", "s", "--", "ssh", "h"]));
        assert!(wants(&["mur", "agent", "list"]));
        assert!(wants(&["mur"]));
    }

    #[test]
    fn ask_parses_no_summarize_flag() {
        let (no_summarize, model) = parse_ask(&["mur", "ask", "q?", "--no-summarize"]);
        assert!(no_summarize);
        assert!(model.is_none());
    }

    #[test]
    fn ask_parses_summarize_model_flag() {
        let (no_summarize, model) =
            parse_ask(&["mur", "ask", "q?", "--summarize-model", "qwen3:4b"]);
        assert!(!no_summarize);
        assert_eq!(model.as_deref(), Some("qwen3:4b"));
    }

    #[test]
    fn ask_rejects_no_summarize_with_summarize_model() {
        // clap `conflicts_with` on --no-summarize guards this.
        let r = Cli::try_parse_from([
            "mur",
            "ask",
            "q?",
            "--no-summarize",
            "--summarize-model",
            "qwen3:4b",
        ]);
        assert!(r.is_err(), "clap must reject the conflict");
        let msg = r.err().unwrap().to_string();
        assert!(
            msg.contains("--summarize-model") || msg.contains("summarize-model"),
            "error should mention the conflicting flag; got: {msg}"
        );
    }
}
