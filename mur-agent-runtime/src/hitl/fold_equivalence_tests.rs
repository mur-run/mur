//! The lookup held to the one it replaced ([`reference`]) over random
//! histories of a decision log: honest writes, damage, rewrites, a restored
//! copy, a new channel, and a clock that jumps both ways.

#[path = "fold_reference.rs"]
mod reference;

use std::path::PathBuf;
use std::sync::Arc;

use chrono::Duration;
use mur_channel::head::{Head, HeadFields};
use mur_channel::head_io::{head_path, read_head};
use mur_channel::repair_marker;
use mur_channel::sign::{sign_event, sign_event_v2};
use mur_channel::store::SealInput;
use mur_common::agent::HITL_CHANNEL_FILE;
use mur_common::channel::{ChannelActor, ChannelEvent, EventKind};
use mur_common::hitl::{APPROVAL_TTL_SECS as TTL, HITL_CLOCK_SKEW_SECS as SKEW};
use mur_common::hitl::{HitlResponse, HitlRevocation, RevocationScope};
use mur_common::identity::AgentIdentity;
use rand::{Rng, SeedableRng, rngs::StdRng, seq::SliceRandom};

use super::*;

const AGENT: &str = "qa";
/// Histories to try; `MUR_TEST_FOLD_SEEDS` asks for more.
const SEEDS: u64 = 16;
/// The histories are split over this many tests. One test running them all came
/// close to nextest's CI time limit on Windows.
const PARTS: usize = 4;
const STEPS: usize = 30;
/// Seconds from the start at which decisions are stamped and looked up: both
/// sides of every limit.
const STAMPS: [i64; 6] = [-TTL, -1, 0, SKEW, SKEW + 1, TTL];
const LOOKUPS: [i64; 7] = [-SKEW - 1, -SKEW, 0, SKEW, TTL, TTL + SKEW, TTL + SKEW + 1];
const SURFACES: [&str; 6] = ["hub", "cli", "ios", "test", "auto", "reviewer"];
const JUNK: [&[u8]; 5] = [
    b"",
    b" ",
    b"{\"torn",
    b"\xff",
    br#"{"seq":1,"ts":"2026-01-01T00:00:00Z","actor":{"kind":"system"},"kind":"newer"}"#,
];

struct World {
    home: tempfile::TempDir,
    id: Arc<AgentIdentity>,
    stranger: AgentIdentity,
    store: ChannelDecisionStore,
    start: DateTime<Utc>,
    rng: StdRng,
    /// The log and head of some earlier moment.
    copy: Option<(Vec<u8>, Option<Vec<u8>>)>,
}

impl World {
    fn new(seed: u64) -> Self {
        let home = tempfile::tempdir().unwrap();
        let id = Arc::new(AgentIdentity::generate());
        let store = ChannelDecisionStore::new(home.path().into(), AGENT.into(), id.clone(), 0);
        store.start_channel(false).unwrap();
        std::fs::create_dir_all(integrity::heads_dir(home.path(), AGENT)).unwrap();
        Self {
            home,
            id,
            stranger: AgentIdentity::generate(),
            store,
            start: Utc::now(),
            rng: StdRng::seed_from_u64(seed),
            copy: None,
        }
    }

    fn channel(&self) -> String {
        let pointer = self.home.path().join("agents").join(AGENT);
        std::fs::read_to_string(pointer.join(HITL_CHANNEL_FILE)).unwrap()
    }

    fn log(&self) -> PathBuf {
        let store = mur_channel::ChannelStore::new(self.home.path());
        store.events_path(&self.channel()).unwrap()
    }

    fn head(&self) -> PathBuf {
        let dir = integrity::heads_dir(self.home.path(), AGENT);
        head_path(&dir, &self.channel()).unwrap()
    }

    fn read(&self) -> Vec<u8> {
        std::fs::read(self.log()).unwrap_or_default()
    }

    fn response(&mut self) -> HitlResponse {
        let at = match self.rng.gen_ratio(1, 30) {
            true => DateTime::<Utc>::MAX_UTC,
            false => self.start + Duration::seconds(*STAMPS.choose(&mut self.rng).unwrap()),
        };
        HitlResponse {
            hitl_id: self.rng.gen_range(0..u64::MAX).to_string(),
            action_hash: format!("h{}", self.rng.gen_range(0..3)),
            allow: self.rng.gen_bool(0.5),
            reason: String::new(),
            surface: SURFACES.choose(&mut self.rng).unwrap().to_string(),
            issued_at: self.rng.gen_ratio(15, 16).then_some(at),
            label: Some(self.rng.gen_range(0..100).to_string()),
            reviewer_verdict: None,
        }
    }
}

impl World {
    /// One log line without its end.
    fn line(&mut self) -> Vec<u8> {
        if self.rng.gen_ratio(1, 20) {
            return JUNK.choose(&mut self.rng).unwrap().to_vec();
        }
        serde_json::to_vec(&self.event()).unwrap()
    }

    /// Mostly a signed decision or revocation.
    fn event(&mut self) -> ChannelEvent {
        let r = self.response();
        let revokes = self.rng.gen_ratio(1, 4);
        let mut payload = serde_json::to_value(&r).unwrap();
        if revokes {
            let scope = match self.rng.gen_ratio(1, 4) {
                true => RevocationScope::All,
                false => RevocationScope::One(r.action_hash),
            };
            let issued_at = r.issued_at.unwrap_or(self.start);
            payload = HitlRevocation { scope, issued_at }.to_payload();
        }
        // Now and then under the other one's kind.
        let kind = match revokes != self.rng.gen_ratio(1, 12) {
            true => EventKind::Note,
            false => EventKind::HitlResponse,
        };
        let (ch, actor) = (self.channel(), ChannelActor::System);
        let signer = match self.rng.gen_ratio(1, 10) {
            true => &self.stranger,
            false => &*self.id,
        };
        let prev_hash = self.rng.gen_bool(0.5).then(|| "ab".repeat(32));
        let sig = match &prev_hash {
            Some(prev) => sign_event_v2(signer, &ch, &actor, kind, &payload, None, prev),
            None => sign_event(signer, &ch, &actor, kind, &payload, None),
        };
        if self.rng.gen_ratio(1, 10) {
            payload["allow"] = true.into();
        }
        ChannelEvent {
            seq: 0,
            ts: self.start,
            actor,
            kind,
            payload,
            idempotency_key: None,
            sig: self.rng.gen_ratio(9, 10).then_some(sig),
            key_version: Some(0),
            prev_hash,
        }
    }

    /// Add lines. One in six times the last is cut off before its end, so the
    /// next write carries on in the same line.
    fn append(&mut self) {
        let mut log = self.read();
        for _ in 0..self.rng.gen_range(1..4) {
            log.extend(self.line());
            log.push(b'\n');
        }
        if self.rng.gen_ratio(1, 6) {
            log.pop();
        }
        std::fs::write(self.log(), log).unwrap();
    }

    /// Change what the log already holds.
    fn edit(&mut self) {
        let log = self.read();
        let mut lines: Vec<_> = log.split_inclusive(|&b| b == b'\n').collect();
        let new = [self.line(), b"\n".to_vec()].concat();
        if lines.is_empty() {
            return;
        }
        let (i, j) = (
            self.rng.gen_range(0..lines.len()),
            self.rng.gen_range(0..lines.len()),
        );
        match self.rng.gen_range(0..5) {
            0 => drop(lines.remove(i)),
            1 => lines.truncate(i),
            2 => lines.swap(i, j),
            3 => lines[i] = &new,
            // Joins it to the next line, or leaves the last one unterminated.
            _ => lines[i] = &lines[i][..lines[i].len() - 1],
        }
        std::fs::write(self.log(), lines.concat()).unwrap();
    }

    /// Append one line and run the store's own seal hook on it.
    fn append_and_run_hook(&mut self) {
        let (ch, home, event) = (self.channel(), self.home.path().to_owned(), self.event());
        let record = [serde_json::to_vec(&event).unwrap(), b"\n".to_vec()].concat();
        std::fs::write(self.log(), [self.read(), record.clone()].concat()).unwrap();
        let key = self.id.verifying_key_bytes();
        let want = reference::seal(&home, AGENT, &ch, &key, record.len());
        let hook = integrity::seal_hook(home.clone(), AGENT.into(), self.id.clone(), 0);
        let sealed = hook(&SealInput {
            channel_id: &ch,
            event: &event,
            record: &record,
        });
        let got = sealed.ok().map(|()| {
            let head = read_head(&integrity::heads_dir(&home, AGENT), &ch);
            let head = head.unwrap().unwrap();
            (head.lines, head.chain_hash)
        });
        assert_eq!(got, want, "seal");
    }

    /// Seal whatever the log holds.
    fn seal(&self, signer: &AgentIdentity, channel_id: &str) {
        let log = self.read();
        let lines = log.iter().filter(|&&b| b == b'\n').count() as u64;
        let fields = HeadFields {
            channel_id: channel_id.into(),
            seq: 0,
            lines,
            chain_hash: reference::prefix_hash(&log, lines).unwrap(),
            key_version: Some(0),
            legacy_through: None,
        };
        let head = Head::seal(signer, fields, self.start);
        std::fs::write(self.head(), serde_json::to_vec(&head).unwrap()).unwrap();
    }

    fn write_or_remove(path: PathBuf, content: Option<Vec<u8>>) {
        match content {
            Some(content) => std::fs::write(path, content).unwrap(),
            None => drop(std::fs::remove_file(path)),
        }
    }

    fn step(&mut self) {
        let ch = self.channel();
        match self.rng.gen_range(0..24) {
            0..=3 => self.append_and_run_hook(),
            4..=8 => {
                self.append();
                self.seal(&self.id, &ch);
            }
            // A crash before the seal.
            9 | 10 => self.append(),
            // Rewritten and sealed again, often no shorter than it was.
            11..=14 => {
                self.edit();
                if self.rng.gen_bool(0.5) {
                    self.append();
                }
                self.seal(&self.id, &ch);
            }
            15 => self.edit(),
            // The store's own writes. It may refuse a damaged log.
            16 => {
                let r = self.response();
                drop(self.store.record_checked(&r));
            }
            17 => drop(self.store.forget(None)),
            18 => {
                let now = (self.read(), std::fs::read(self.head()).ok());
                if let Some((log, head)) = self.copy.replace(now) {
                    Self::write_or_remove(self.log(), Some(log));
                    Self::write_or_remove(self.head(), head);
                }
            }
            19 => {
                let log = self.read();
                self.store.start_channel(true).unwrap();
                // The same lines, but their signatures name the old channel.
                if self.rng.gen_bool(0.5) {
                    std::fs::write(self.log(), log).unwrap();
                    self.seal(&self.id, &self.channel());
                }
            }
            20 => match self.rng.gen_range(0..5) {
                0 => Self::write_or_remove(self.head(), None),
                1 => Self::write_or_remove(self.head(), Some(b"{".to_vec())),
                2 => self.seal(&self.stranger, &ch),
                3 => self.seal(&self.id, "another"),
                _ => Self::write_or_remove(self.log(), None),
            },
            21 => repair_marker::mark(self.home.path(), &ch, "now").unwrap(),
            _ => {}
        }
    }

    /// Look up at a random time, both ways.
    fn lookup(&mut self) -> (reference::Answer, reference::Answer) {
        let now = self.start + Duration::seconds(*LOOKUPS.choose(&mut self.rng).unwrap());
        let key = self.id.verifying_key_bytes();
        let want = reference::live_all(self.home.path(), AGENT, &self.channel(), &key, now);
        let got = self.store.live_all_at(|| now).map_err(|e| {
            let refused = e.downcast_ref::<integrity::IntegrityError>();
            refused.map(|e| e.reason.clone())
        });
        (got, want)
    }
}

/// Every [`PARTS`]th history, starting at `part`.
fn every_lookup_answers_as_a_full_fold_would(part: u64) {
    let seeds = std::env::var("MUR_TEST_FOLD_SEEDS").map_or(SEEDS, |n| n.parse().unwrap());
    let (mut live, mut refused) = (0, 0);
    for seed in (part..seeds).step_by(PARTS) {
        let mut world = World::new(seed);
        for step in 0..STEPS {
            world.step();
            for _ in 0..2 {
                let (got, want) = world.lookup();
                live += want.iter().filter(|w| !w.is_empty()).count();
                refused += usize::from(want.is_err());
                assert_eq!(got, want, "seed {seed}, step {step}");
            }
            repair_marker::clear(world.home.path(), &world.channel()).unwrap();
        }
    }
    println!("{live} lookups found decisions, {refused} were refused");
    assert!(live > 0 && refused > 0, "{live} {refused}");
}

#[test]
fn every_lookup_answers_as_a_full_fold_would_part_0() {
    every_lookup_answers_as_a_full_fold_would(0);
}

#[test]
fn every_lookup_answers_as_a_full_fold_would_part_1() {
    every_lookup_answers_as_a_full_fold_would(1);
}

#[test]
fn every_lookup_answers_as_a_full_fold_would_part_2() {
    every_lookup_answers_as_a_full_fold_would(2);
}

#[test]
fn every_lookup_answers_as_a_full_fold_would_part_3() {
    every_lookup_answers_as_a_full_fold_would(3);
}
