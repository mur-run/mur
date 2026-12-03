//! `mur compress` / `mur retrieve` — thin CLI over mur-compress.

use std::io::Read;

use mur_compress::{CompressConfig, CompressEngine, RetrieveResult, store_path};

/// The store this process writes to: the agent's own when run from an agent's
/// bash (`MUR_COMPRESS_DIR`), else the shared one.
fn engine() -> anyhow::Result<CompressEngine> {
    let home = crate::cmd::agent::resolve_mur_home()?;
    let mut cfg = CompressConfig::load(&home);
    if store_path::is_agent_scoped() {
        cfg = cfg.for_agent_store();
    }
    Ok(CompressEngine::new(
        store_path::store_dir_from_env(&home),
        cfg,
    )?)
}

fn read_input(file: Option<&str>) -> anyhow::Result<String> {
    match file {
        Some("-") | None => {
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s)?;
            Ok(s)
        }
        Some(path) => Ok(std::fs::read_to_string(path)?),
    }
}

pub fn do_compress(file: Option<&str>, query: Option<&str>) -> anyhow::Result<()> {
    let eng = engine()?;
    let content = read_input(file)?;
    let r = eng.compress(&content, query);
    println!("{}", r.compressed);
    eprintln!(
        "[{} -> {} tokens ({:.1}% saved){}]",
        r.original_tokens,
        r.compressed_tokens,
        r.savings_percent,
        r.hash.map(|h| format!(", hash={h}")).unwrap_or_default()
    );
    Ok(())
}

/// Looks in every store this process may read (see `store_path::retrieve_dirs`):
/// the operator's own `mur retrieve` finds a hash from any agent's transcript.
pub fn do_retrieve(hash: &str, query: Option<&str>) -> anyhow::Result<()> {
    let home = crate::cmd::agent::resolve_mur_home()?;
    let cfg = CompressConfig::load(&home);
    let dirs = store_path::retrieve_dirs(&home);
    match store_path::retrieve_from(&dirs, &cfg, hash, query) {
        RetrieveResult::Full {
            original_content, ..
        } => println!("{original_content}"),
        RetrieveResult::Filtered { results, .. } => {
            for r in results {
                println!("{r}");
            }
        }
        RetrieveResult::NotFound => {
            anyhow::bail!(
                "content not found or expired for hash={hash} (or it is in another agent's store)"
            );
        }
    }
    Ok(())
}
