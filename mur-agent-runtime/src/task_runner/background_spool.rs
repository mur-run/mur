//! #2748 review: a backgrounded turn's reply the channel refused.
//!
//! The runtime told the client it writes the reply, so no client is left to.
//! A reply whose write keeps failing is kept here, raised as an open item so
//! the user learns of it even with murmur closed, and written again — under
//! the same idempotency key, so a write that did land is a no-op — at the
//! next boot and before every later background reply. A successful replay
//! deletes the file and resolves the item.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::TaskRunner;
use super::channel_conversation::AUDIT;
use super::turn_background::ReplyWriter;

/// Under `<mur home>/agents/<agent>/`: replies whose channel write failed.
pub(super) const BACKGROUND_REPLY_SPOOL_DIR: &str = "background-replies";
/// Extension of a spooled reply; anything else in the directory is ignored.
const SPOOL_EXT: &str = "json";

/// One spooled reply: enough to redo the exact append.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Spooled {
    pub channel_id: String,
    pub task_id: String,
    /// The event payload, byte for byte what the first attempt sent.
    pub event: serde_json::Value,
}

pub(super) fn spool_dir(mur_home: &Path, agent: &str) -> PathBuf {
    mur_home
        .join("agents")
        .join(agent)
        .join(BACKGROUND_REPLY_SPOOL_DIR)
}

/// File name of a spooled reply: a digest of the `(channel, task)` pair with
/// each part length-prefixed, so no two pairs share a name whatever
/// characters the ids hold (`a-b`+`c` and `a`+`b-c` used to collide).
fn spool_name(channel_id: &str, task_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for part in [channel_id, task_id] {
        h.update((part.len() as u64).to_le_bytes());
        h.update(part.as_bytes());
    }
    format!("{}.{SPOOL_EXT}", hex::encode(h.finalize()))
}

/// The open item a spooled reply raises. Per channel and task, so resolving
/// one never closes another.
pub(super) fn item_title(channel_id: &str, task_id: &str) -> String {
    format!("Background reply for turn {task_id} not saved to channel {channel_id}")
}

/// Write `s` durably: a uniquely named temp file in the same directory,
/// fsynced, renamed over the final name, and the directory fsynced, so a
/// crash leaves either the whole reply or none of it — and two writers
/// never share a temp file.
pub(super) fn spool(mur_home: &Path, agent: &str, s: &Spooled) -> anyhow::Result<PathBuf> {
    let dir = spool_dir(mur_home, agent);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(spool_name(&s.channel_id, &s.task_id));
    let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
    tmp.write_all(&serde_json::to_vec_pretty(s)?)?;
    tmp.as_file().sync_all()?;
    tmp.persist(&path).map_err(|e| e.error)?;
    sync_dir(&dir)?;
    Ok(path)
}

/// fsync a directory so the rename into it is durable.
#[cfg(unix)]
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::File::open(dir)?.sync_all()
}

/// Windows cannot open a directory as a file (`Access is denied`); NTFS
/// journals the rename itself, so there is nothing to sync.
#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Every readable spooled reply, with its path. An unreadable file is left
/// in place and audited: it may be a reply, so it is never deleted unread.
pub(super) fn list(mur_home: &Path, agent: &str) -> Vec<(PathBuf, Spooled)> {
    let Ok(rd) = std::fs::read_dir(spool_dir(mur_home, agent)) else {
        return Vec::new();
    };
    let mut out: Vec<_> = rd
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == SPOOL_EXT))
        .filter_map(|p| {
            let read = std::fs::read(&p)
                .map_err(anyhow::Error::from)
                .and_then(|b| Ok(serde_json::from_slice::<Spooled>(&b)?));
            match read {
                Ok(s) => Some((p, s)),
                Err(e) => {
                    tracing::warn!(target: AUDIT, path = %p.display(), error = %format_args!("{e:#}"), "spooled background reply unreadable; left in place");
                    None
                }
            }
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

impl ReplyWriter {
    /// The reply could not be written: keep it on disk and raise an open
    /// item. Both failing is said in the audit log with the reply's text,
    /// the last place left for it.
    pub(super) fn spool_unwritten(
        &self,
        channel_id: &str,
        task_id: &str,
        payload: &serde_json::Value,
        write_error: &str,
    ) {
        let s = Spooled {
            channel_id: channel_id.to_string(),
            task_id: task_id.to_string(),
            event: payload.clone(),
        };
        let agent = &self.agent;
        match spool(&self.mur_home, agent, &s) {
            Ok(path) => {
                let next = format!(
                    "the reply is kept in {} and written again when {agent} next starts",
                    path.display()
                );
                let title = item_title(channel_id, task_id);
                if let Err(e) = mur_open_items::report(&self.mur_home, agent, &title, Some(&next)) {
                    tracing::warn!(target: AUDIT, task_id, channel_id, error = %e, "could not raise open item for spooled background reply");
                }
                tracing::warn!(target: AUDIT, task_id, channel_id, spooled = %path.display(), "background reply not written to its channel: {write_error}");
            }
            Err(e) => tracing::error!(
                target: AUDIT,
                task_id,
                channel_id,
                text = payload.get("text").and_then(|t| t.as_str()).unwrap_or_default(),
                spool_error = %format_args!("{e:#}"),
                "background reply LOST: channel write failed ({write_error}) and it could not be spooled"
            ),
        }
    }

    /// Write every spooled reply into its channel again. Each one written is
    /// deleted and its open item resolved; one still refused stays for the
    /// next try. Returns how many remain. Call at boot and before each new
    /// background reply.
    pub(super) fn replay_spooled(&self) -> usize {
        if self.signer.is_none() {
            return list(&self.mur_home, &self.agent).len();
        }
        let mut left = 0;
        for (path, s) in list(&self.mur_home, &self.agent) {
            if let Err(e) = self.append(&s.channel_id, &s.task_id, &s.event) {
                tracing::warn!(target: AUDIT, task_id = %s.task_id, channel_id = %s.channel_id, error = %format_args!("{e:#}"), "spooled background reply still not written");
                left += 1;
                continue;
            }
            if let Err(e) = std::fs::remove_file(&path) {
                // Written: a later replay of it is a keyed no-op.
                tracing::warn!(target: AUDIT, path = %path.display(), error = %e, "written spooled reply not removed");
            }
            let title = item_title(&s.channel_id, &s.task_id);
            if let Err(e) = mur_open_items::resolve(&self.mur_home, &title) {
                tracing::warn!(target: AUDIT, task_id = %s.task_id, error = %e, "could not resolve open item of a written spooled reply");
            }
        }
        left
    }
}

impl TaskRunner {
    /// [`ReplyWriter::replay_spooled`] for this runtime; 0 when it serves no
    /// channel conversations. Blocking file and SQLite I/O.
    pub fn replay_spooled_background_replies(&self) -> usize {
        self.reply_writer().map_or(0, |w| w.replay_spooled())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_do_not_collide_across_dashes() {
        assert_ne!(spool_name("a-b", "c"), spool_name("a", "b-c"));
        assert_eq!(spool_name("a", "b"), spool_name("a", "b"));
    }

    #[test]
    fn a_spooled_reply_reads_back_and_leaves_no_temp_file() {
        let tmp = tempfile::tempdir().unwrap();
        let s = Spooled {
            channel_id: "ch-1".into(),
            task_id: "t-1".into(),
            event: serde_json::json!({"text": "all done"}),
        };
        let path = spool(tmp.path(), "a", &s).unwrap();
        let got = list(tmp.path(), "a");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, path);
        assert_eq!(got[0].1.event["text"], "all done");
        let names: Vec<_> = std::fs::read_dir(spool_dir(tmp.path(), "a"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "only the reply itself: {names:?}");
    }

    #[test]
    fn an_unreadable_file_is_kept_not_listed() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = spool_dir(tmp.path(), "a");
        std::fs::create_dir_all(&dir).unwrap();
        let junk = dir.join("x.json");
        std::fs::write(&junk, "{").unwrap();
        assert!(list(tmp.path(), "a").is_empty());
        assert!(junk.exists());
    }
}
