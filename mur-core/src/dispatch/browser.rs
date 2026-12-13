use super::*;

pub(super) async fn run_browser(action: BrowserAction) -> Result<()> {
    match action {
        BrowserAction::Record {
            run,
            profile,
            mode,
            trace,
            extra,
        } => cmd::browser::record(&run, &profile, &mode, trace, &extra).await?,
        BrowserAction::Replay {
            name,
            profile,
            heal,
            max_heal_ratio,
            dry_run,
        } => cmd::browser::replay(&name, profile.as_deref(), heal, max_heal_ratio, dry_run).await?,
        BrowserAction::Auth {
            site,
            url,
            reauth,
            browser,
            allow_domain,
            bind,
            replace,
        } => {
            cmd::browser::auth(
                &site,
                &url,
                reauth,
                browser,
                &allow_domain,
                bind.as_deref(),
                replace,
            )
            .await?
        }
        BrowserAction::Requests { agent } => cmd::browser::request_cmd::requests(agent.as_deref())?,
        BrowserAction::Answer {
            agent,
            site,
            profile,
            login,
            name,
            reauth,
            allow,
            replace,
            open_port,
            dismiss,
        } => {
            cmd::browser::request_cmd::answer(cmd::browser::request_cmd::AnswerArgs {
                agent: &agent,
                site: &site,
                profile: profile.as_deref(),
                login,
                name: name.as_deref(),
                reauth,
                allow,
                replace,
                open_port,
                dismiss,
            })
            .await?
        }
        BrowserAction::Broker => cmd::browser::broker().await?,
        BrowserAction::List {
            json,
            tsv,
            oneline,
            no_header,
            tags,
            profile,
            grep,
            since,
            sort,
        } => {
            use cmd::browser::list::{Format, ListOpts};
            let format = match (json, tsv, oneline) {
                (true, _, _) => Format::Json,
                (_, true, _) => Format::Tsv,
                (_, _, true) => Format::Oneline,
                _ => Format::Table,
            };
            cmd::browser::list::list(ListOpts {
                format,
                no_header,
                tags,
                profile,
                grep,
                since,
                sort,
            })?
        }
        BrowserAction::Show { name } => cmd::browser::show(&name)?,
        BrowserAction::Export { name, out } => cmd::browser::export(&name, out.as_deref())?,
        BrowserAction::Status => cmd::browser::status()?,
        BrowserAction::Doctor { live } => {
            let home = dirs::home_dir();
            let browsers =
                cmd::browser::doctor::browsers_dir(&|k: &str| std::env::var_os(k), home.as_deref());
            let mut out = std::io::stdout();
            cmd::browser::doctor::doctor(
                &mut out,
                // The PATH `playwright_command` spawns `npx` with, not
                // the augmented one — a pass must mean replay finds it.
                &std::env::var_os("PATH").unwrap_or_default(),
                browsers.as_deref(),
                &mut cmd::browser::doctor::system_probe,
            )?;
            if live {
                cmd::browser::doctor::live_check(&mut out).await?;
            } else {
                println!("  (install check only — add --live to launch a headless browser)");
            }
        }
        BrowserAction::Setup { agent, yes } => {
            use std::io::IsTerminal;
            let home = dirs::home_dir();
            let browsers =
                cmd::browser::doctor::browsers_dir(&|k: &str| std::env::var_os(k), home.as_deref());
            let stdin = std::io::stdin();
            let mut out = std::io::stdout();
            let consent =
                cmd::browser::setup::Consent::new(mur_common::presence::human_stdin(), yes);
            cmd::browser::setup::prepare(
                consent,
                &mut stdin.lock(),
                &mut out,
                // Same PATH as doctor and replay: the install must use
                // the `npx` replay will spawn.
                &std::env::var_os("PATH").unwrap_or_default(),
                browsers.as_deref(),
                &mut cmd::browser::doctor::system_probe,
                &mut cmd::browser::setup::system_installer,
            )?;
            // Before the grants: `allow-read` refuses a path that does
            // not exist yet, and the install dir is one of them.
            cmd::browser::server_install::ensure(
                consent,
                &cmd::agent::resolve_mur_home()?,
                &mut stdin.lock(),
                &mut out,
                &mut cmd::browser::server_install::system_installer,
            )?;
            cmd::browser::setup::grant_perms(
                agent.as_deref(),
                consent,
                &mut stdin.lock(),
                &mut out,
            )?;
            cmd::browser::doctor::live_check(&mut out).await?;
            // After the live test: the entry is only useful once rendering
            // was proven, and the probe it runs needs the grants above.
            cmd::browser::setup::register_entry(agent.as_deref(), &mut out)?;
            println!("mur browser is ready.");
        }
        BrowserAction::Prune {
            keep,
            older_than,
            dry_run,
        } => cmd::browser::prune(keep, older_than, dry_run)?,
    }
    Ok(())
}
