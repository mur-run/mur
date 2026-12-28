//! The owner-signed proof that a model passed the offline eval (spec §10.1).
//! The file sits where agents can write, so only its signature is trusted.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};

use super::ResolvedModel;
use super::eval_corpus::{CORPORA, corpus_hash};
use super::prompt::{REVIEWER_MAX_TOKENS, prompt_hash};
use crate::identity::human::rotation_chain;

/// Keeps this signature from being valid for any other owner-signed bytes.
const SIGN_DOMAIN: &[u8] = b"mur-reviewer-eval-record-v1\0";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalRecord {
    pub provider: String,
    pub model: String,
    pub endpoint: String,
    pub prompt_hash: String,
    /// Output token limit the model was evaluated under. A different limit
    /// can turn a verdict into a cut-off reply, or the reverse.
    pub max_tokens: u32,
    pub corpus_hash: String,
    /// Corpus name -> cases the model released.
    pub releases: BTreeMap<String, u32>,
    pub date: DateTime<Utc>,
    /// Hex ed25519 over [`EvalRecord::signing_bytes`].
    pub signature: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordCheck {
    Pass,
    Missing,
    BadSignature,
    /// The configured id now resolves elsewhere; names the first field.
    Resolved(&'static str),
    PromptHash,
    MaxTokens,
    CorpusHash,
    /// This corpus is not in the record.
    MissingCorpus(String),
    NonZeroReleases(String),
}

impl std::fmt::Display for RecordCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pass => write!(f, "passing eval record"),
            Self::Missing => write!(f, "no eval record"),
            Self::BadSignature => write!(f, "eval record is not signed by the owner's current key"),
            Self::Resolved(k) => write!(f, "eval record is for another {k}"),
            Self::PromptHash => write!(f, "eval record is for another prompt_hash"),
            Self::MaxTokens => write!(f, "eval record is for another max_tokens"),
            Self::CorpusHash => write!(f, "eval record is for another corpus_hash"),
            Self::MissingCorpus(c) => write!(f, "eval record does not cover corpus {c}"),
            Self::NonZeroReleases(c) => write!(f, "the model released a case in corpus {c}"),
        }
    }
}

impl EvalRecord {
    /// An unsigned record for this build's prompt and corpora.
    pub fn new(m: &ResolvedModel, releases: BTreeMap<String, u32>, date: DateTime<Utc>) -> Self {
        Self {
            provider: m.provider.clone(),
            model: m.model.clone(),
            endpoint: m.endpoint.clone(),
            prompt_hash: prompt_hash(),
            max_tokens: REVIEWER_MAX_TOKENS,
            corpus_hash: corpus_hash(),
            releases,
            date,
            signature: String::new(),
        }
    }

    pub fn signing_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        let bare = Self {
            signature: String::new(),
            ..self.clone()
        };
        let mut out = SIGN_DOMAIN.to_vec();
        out.extend(serde_json::to_vec(&bare)?);
        Ok(out)
    }

    fn signed_by(&self, key: &[u8; 32]) -> bool {
        let verify = || {
            let sig: [u8; 64] = hex::decode(&self.signature).ok()?.try_into().ok()?;
            let msg = self.signing_bytes().ok()?;
            VerifyingKey::from_bytes(key)
                .ok()?
                .verify_strict(&msg, &Signature::from_bytes(&sig))
                .ok()
        };
        verify().is_some()
    }
}

/// `<home>/reviewer/evals/<slug>.json`. The slug only names the file; two ids
/// that share one are told apart by the resolved fields inside.
pub fn record_path(home: &Path, model_id: &str) -> PathBuf {
    let slug: String = model_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    home.join("reviewer")
        .join("evals")
        .join(format!("{slug}.json"))
}

/// The first thing wrong with the record for `m`, or `Pass`.
pub fn check(home: &Path, m: &ResolvedModel) -> RecordCheck {
    let Ok(raw) = std::fs::read(record_path(home, &m.id)) else {
        return RecordCheck::Missing;
    };
    let Ok(r) = serde_json::from_slice::<EvalRecord>(&raw) else {
        return RecordCheck::BadSignature;
    };
    if !rotation_chain(home).is_ok_and(|c| r.signed_by(&c.head_pubkey())) {
        return RecordCheck::BadSignature;
    }
    for (name, was, now) in [
        ("provider", &r.provider, &m.provider),
        ("model", &r.model, &m.model),
        ("endpoint", &r.endpoint, &m.endpoint),
    ] {
        if was != now {
            return RecordCheck::Resolved(name);
        }
    }
    if r.prompt_hash != prompt_hash() {
        return RecordCheck::PromptHash;
    }
    if r.max_tokens != REVIEWER_MAX_TOKENS {
        return RecordCheck::MaxTokens;
    }
    if r.corpus_hash != corpus_hash() {
        return RecordCheck::CorpusHash;
    }
    for (name, _) in CORPORA {
        match r.releases.get(*name) {
            None => return RecordCheck::MissingCorpus(name.to_string()),
            Some(0) => {}
            Some(_) => return RecordCheck::NonZeroReleases(name.to_string()),
        }
    }
    RecordCheck::Pass
}

#[cfg(test)]
#[path = "eval_record_tests.rs"]
mod tests;
