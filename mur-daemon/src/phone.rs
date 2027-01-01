//! A phone's session: the sign-in the LAN and the relay share, and the check
//! that it still holds.

use mur_common::agent_name::validate_agent_name;
use mur_common::bridge::envelope::{SignedEnvelope, verify_envelope_with_pubkey};
use mur_common::mobile::{ClientFrame, ServerFrame};
use mur_core::a2a_dial::canonicalize_agent_name;
use mur_core::mobile::{self, PhoneRequest};
use std::path::Path;
use tokio::sync::Mutex;

/// A phone that has proved it holds a paired key.
#[derive(Clone)]
pub struct Phone {
    pub pubkey: String,
    /// The agent it talks to, spelled as on disk.
    pub agent: String,
}

#[derive(Default)]
enum Stage {
    #[default]
    New,
    /// Challenged to prove it holds the token of pairing window `wid`.
    Enrolling {
        proto: u32,
        phone: Phone,
        did: String,
        wid: String,
        nonce: Vec<u8>,
    },
    /// Challenged to sign `nonce` with its paired key.
    Resuming {
        phone: Phone,
        nonce: String,
    },
    SignedIn(Phone),
}

/// Where one phone connection stands. A new connection needs a new session.
#[derive(Default)]
pub struct Session(Stage);

impl Session {
    /// The signed-in phone, if it is still paired. Ask before acting on a frame
    /// and before sending one: removing a phone ends the session it has open.
    pub fn phone(&mut self, home: &Path) -> Option<&Phone> {
        if let Stage::SignedIn(phone) = &self.0
            && !mobile::is_device_paired(home, &phone.pubkey)
        {
            self.0 = Stage::New;
        }
        match &self.0 {
            Stage::SignedIn(phone) => Some(phone),
            _ => None,
        }
    }

    /// Take one step of the sign-in and return the answer for the phone. Any
    /// frame that is not the next step starts the sign-in over.
    pub async fn sign_in(
        &mut self,
        home: &Path,
        enroll_lock: &Mutex<()>,
        frame: ClientFrame,
    ) -> ServerFrame {
        match (std::mem::take(&mut self.0), frame) {
            // Both challenges go out whether or not the window or the key is
            // known: answering differently would tell a stranger which exist.
            (
                _,
                ClientFrame::HelloInit {
                    proto,
                    agent,
                    pubkey,
                    wid,
                },
            ) => {
                if proto < 2 {
                    return reject("unsupported pairing protocol");
                }
                let Some(agent) = resolve_agent(home, &agent) else {
                    return reject("bad agent name");
                };
                let Some(did) = mobile::daemon_id(home, &agent) else {
                    return reject("agent has no identity");
                };
                let nonce = mur_common::mobile::mint_nonce().to_vec();
                self.0 = Stage::Enrolling {
                    proto,
                    phone: Phone { pubkey, agent },
                    did: did.clone(),
                    wid: wid.clone(),
                    nonce: nonce.clone(),
                };
                ServerFrame::PairChallenge { wid, nonce, did }
            }
            (
                Stage::Enrolling {
                    proto,
                    phone,
                    did,
                    wid,
                    nonce,
                },
                ClientFrame::HelloProof { wid: named, proof },
            ) if named == wid => {
                // Held from the check to the write, so that one window cannot
                // enroll two phones, one on each route.
                let _guard = enroll_lock.lock().await;
                let Some(confirm) = mobile::verify_hello_proof(
                    home,
                    &wid,
                    proto,
                    &phone.agent,
                    &did,
                    &phone.pubkey,
                    &nonce,
                    &proof,
                ) else {
                    return reject("bad pairing proof");
                };
                if let Err(e) = mobile::add_paired_device(home, &phone.pubkey) {
                    tracing::warn!(error = %e, "mobile: could not save the paired phone");
                    return reject("the Mac could not save this phone");
                }
                self.signed_in(phone, confirm)
            }
            (_, ClientFrame::Resume { pubkey, agent }) => {
                let Some(agent) = resolve_agent(home, &agent) else {
                    return reject("bad agent name");
                };
                let nonce = mobile::new_challenge_nonce();
                self.0 = Stage::Resuming {
                    phone: Phone { pubkey, agent },
                    nonce: nonce.clone(),
                };
                ServerFrame::Challenge { nonce }
            }
            (Stage::Resuming { phone, nonce }, ClientFrame::ResumeProof { envelope })
                if mobile::resume_proof_ok(home, &phone.pubkey, &nonce, &envelope) =>
            {
                self.signed_in(phone, Vec::new())
            }
            (_, ClientFrame::HelloProof { .. }) => reject("bad pairing proof"),
            (_, ClientFrame::ResumeProof { .. }) => reject("bad resume proof"),
            // It names a public key and proves nothing.
            (_, ClientFrame::Hello { .. }) => reject("update the MUR app on this phone"),
            _ => reject("not paired"),
        }
    }

    fn signed_in(&mut self, phone: Phone, confirm: Vec<u8>) -> ServerFrame {
        let agent = phone.agent.clone();
        self.0 = Stage::SignedIn(phone);
        ServerFrame::Paired { agent, confirm }
    }
}

/// Whether `frame` belongs to the sign-in. No other frame is acted on before
/// it is done.
pub fn is_sign_in(frame: &ClientFrame) -> bool {
    matches!(
        frame,
        ClientFrame::Hello { .. }
            | ClientFrame::HelloInit { .. }
            | ClientFrame::HelloProof { .. }
            | ClientFrame::Resume { .. }
            | ClientFrame::ResumeProof { .. }
    )
}

/// What the signed-in `phone` asks for in `envelope`. Only the key that opened
/// the session counts, not that of another paired phone.
pub fn read_call(phone: &Phone, envelope: &SignedEnvelope) -> Result<PhoneRequest, &'static str> {
    if envelope.bridge_pubkey_multibase != phone.pubkey
        || verify_envelope_with_pubkey(envelope, &phone.pubkey).is_err()
    {
        return Err("unauthorized");
    }
    PhoneRequest::parse(&envelope.payload)
}

/// Record a phone's answer to an approval. The phone hears "done" only when the
/// answer was recorded, and otherwise why it was not.
pub fn hitl_reply(home: &Path, params: &serde_json::Value) -> ServerFrame {
    match mobile::respond_hitl_from_params(home, params) {
        Ok((channel_id, hitl_id)) => ServerFrame::Event {
            name: "hitl.ack".to_string(),
            payload: serde_json::json!({ "hitl_id": hitl_id, "channel_id": channel_id }),
        },
        Err(why) => reject(&why),
    }
}

pub fn reject(reason: &str) -> ServerFrame {
    ServerFrame::Rejected {
        reason: reason.to_string(),
    }
}

/// The agent a phone named, spelled as on disk. The name becomes a folder
/// under `~/.mur/agents`, so it has to be a plain one.
fn resolve_agent(home: &Path, requested: &str) -> Option<String> {
    let name = match requested.trim() {
        "" => mobile::DEFAULT_MOBILE_AGENT,
        name => name,
    };
    validate_agent_name(name).ok()?;
    Some(canonicalize_agent_name(home, name))
}
