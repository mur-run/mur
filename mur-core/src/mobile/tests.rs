use super::*;

#[test]
fn channel_query_list_and_events() {
    let tmp = tempfile::TempDir::new().unwrap();
    persist_mobile_exchange(tmp.path(), "mur", "hi", "hello");
    // list → one summary with the agent + a turn count.
    let list = channel_query(tmp.path(), "list", None, None).unwrap();
    let arr = list.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["agents"][0], "mur");
    assert!(arr[0]["turns"].as_u64().unwrap() >= 2);
    // §7.5 fallback inputs: a creation time and a display name aligned with
    // `agents`. No profile on disk here, so the name falls back to the id.
    assert!(chrono::DateTime::parse_from_rfc3339(arr[0]["created_at"].as_str().unwrap()).is_ok());
    assert_eq!(arr[0]["display_names"][0], "mur");
    let cid = arr[0]["id"].as_str().unwrap().to_string();
    // events → the two messages; since_seq filters.
    let evs = channel_query(tmp.path(), "events", Some(cid.clone()), None).unwrap();
    assert_eq!(evs.as_array().unwrap().len(), 2);
    let evs1 = channel_query(tmp.path(), "events", Some(cid), Some(1)).unwrap();
    assert_eq!(evs1.as_array().unwrap().len(), 1);
}

#[test]
fn persist_mobile_exchange_writes_both_turns_to_one_channel() {
    let tmp = tempfile::TempDir::new().unwrap();
    persist_mobile_exchange(
        tmp.path(),
        "mur",
        "what's my schedule?",
        "you have 2 meetings",
    );
    let svc = mur_channel::ChannelService::open(tmp.path()).unwrap();
    let id = svc
        .latest_for_agent("mur")
        .unwrap()
        .expect("channel created");
    let evs = svc.load_events(&id).unwrap();
    assert_eq!(evs.len(), 2);
    assert_eq!(evs[0].payload["text"], "what's my schedule?");
    assert_eq!(evs[1].payload["text"], "you have 2 meetings");
    // Second exchange appends to the SAME channel (shared, like the Hub).
    persist_mobile_exchange(tmp.path(), "mur", "and tomorrow?", "3 meetings");
    assert_eq!(svc.list(10).unwrap().len(), 1);
    assert_eq!(svc.load_events(&id).unwrap().len(), 4);
}

#[test]
fn persist_into_explicit_channel_targets_it() {
    let tmp = tempfile::TempDir::new().unwrap();
    let svc = mur_channel::ChannelService::open(tmp.path()).unwrap();
    let a = svc
        .create_for_agent("mur", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));
    let _b = svc
        .create_for_agent("mur", mur_channel::service::ChannelOwner::Legacy)
        .unwrap(); // newer = latest_for_agent
    // An explicit channel_id lands the turn in `a`, NOT the newer `_b`.
    persist_mobile_exchange_into(tmp.path(), "mur", Some(&a.id), "q", "ans", false);
    assert_eq!(
        svc.load_events(&a.id).unwrap().len(),
        2,
        "explicit id targeted"
    );
    assert_eq!(
        svc.load_events(&_b.id).unwrap().len(),
        0,
        "newer channel untouched"
    );
    // `None` reuses an existing channel (the latest by updated_at — now `a`
    // after the append above), not a 3rd. Don't assert WHICH (timing-fragile).
    persist_mobile_exchange_into(tmp.path(), "mur", None, "q2", "ans2", false);
    assert_eq!(
        svc.list(10).unwrap().len(),
        2,
        "None reuses a channel, no 3rd"
    );
}

/// A chat, and a channel `marker` names as the agent's own log.
fn chat_and_log(home: &std::path::Path, marker: &str) -> (String, String) {
    let svc = mur_channel::ChannelService::open(home).unwrap();
    let mut ids = ["chat", "notice"].map(|text| {
        let id = svc
            .create_for_agent("mur", mur_channel::service::ChannelOwner::Legacy)
            .unwrap()
            .id;
        let actor = ChannelActor::Agent { id: "mur".into() };
        svc.append_message(&id, actor, EventKind::Note, text, None)
            .unwrap();
        id
    });
    let dir = home.join("agents").join("mur");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(marker), &ids[1]).unwrap();
    (std::mem::take(&mut ids[0]), std::mem::take(&mut ids[1]))
}

/// #3196: the phone writes its exchange itself, past the runtime's gate.
#[test]
fn an_agent_log_is_neither_listed_nor_written_to() {
    use mur_common::agent::{HITL_CHANNEL_FILE, START_CHANNEL_FILE};
    for marker in [HITL_CHANNEL_FILE, START_CHANNEL_FILE] {
        let tmp = tempfile::TempDir::new().unwrap();
        let (chat, log) = chat_and_log(tmp.path(), marker);
        let list = channel_query(tmp.path(), "list", None, None).unwrap();
        let ids: Vec<&str> = list
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, [chat.as_str()], "{marker}");

        let svc = mur_channel::ChannelService::open(tmp.path()).unwrap();
        persist_mobile_exchange_into(tmp.path(), "mur", Some(&log), "q", "a", false);
        assert_eq!(svc.load_events(&log).unwrap().len(), 1, "{marker}");
        persist_mobile_exchange_into(tmp.path(), "mur", Some(&chat), "q", "a", false);
        assert_eq!(svc.load_events(&chat).unwrap().len(), 3, "{marker}");
    }
}

#[test]
fn respond_hitl_writes_a_hitl_response_echoing_the_request() {
    let tmp = tempfile::TempDir::new().unwrap();
    // `respond_hitl` only answers a request the router signed.
    let router = crate::channel_writer::plant_writer_identity(tmp.path());
    let svc = mur_channel::ChannelService::open(tmp.path()).unwrap();
    let ch = svc
        .create_for_agent("mur", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    // A pending HitlRequest the phone will respond to.
    svc.append_signed(
        &ch.id,
        &router,
        0,
        ChannelActor::System,
        EventKind::HitlRequest,
        serde_json::json!({
            "hitl_id": "h1", "action_hash": "AH", "tier": "destructive",
            "tool_name": "bash", "tool_input": {}, "step_or_call_id": "s0",
            "agent_id": "mur", "timeout_ms": 300000u64, "summary": "rm -rf x",
            "issued_at": chrono::Utc::now()
        }),
        None,
    )
    .unwrap();
    respond_hitl(tmp.path(), &ch.id, "h1", true, "ok from phone");
    let resp = svc
        .load_events(&ch.id)
        .unwrap()
        .into_iter()
        .find(|e| e.kind == EventKind::HitlResponse)
        .expect("HitlResponse written");
    assert_eq!(resp.payload["hitl_id"], "h1");
    assert_eq!(resp.payload["action_hash"], "AH", "echoes the request hash");
    assert_eq!(resp.payload["allow"], true);
    assert_eq!(resp.payload["surface"], "ios");
    // No pending request → no-op (best-effort).
    respond_hitl(tmp.path(), &ch.id, "nope", false, "");
    assert_eq!(
        svc.load_events(&ch.id)
            .unwrap()
            .iter()
            .filter(|e| e.kind == EventKind::HitlResponse)
            .count(),
        1,
        "unknown hitl_id writes nothing"
    );
}

#[test]
fn respond_hitl_resolves_an_older_stacked_gate_not_just_the_newest() {
    // A channel can hold several HitlRequest events; the phone may approve any
    // of them. respond_hitl must echo the action_hash of the TARGETED hitl_id,
    // not whichever request is newest.
    let tmp = tempfile::TempDir::new().unwrap();
    let router = crate::channel_writer::plant_writer_identity(tmp.path());
    let svc = mur_channel::ChannelService::open(tmp.path()).unwrap();
    let ch = svc
        .create_for_agent("mur", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    for (hid, ah) in [("h1", "AH1"), ("h2", "AH2")] {
        svc.append_signed(
            &ch.id,
            &router,
            0,
            ChannelActor::System,
            EventKind::HitlRequest,
            serde_json::json!({
                "hitl_id": hid, "action_hash": ah, "tier": "destructive",
                "tool_name": "bash", "tool_input": {}, "step_or_call_id": "s0",
                "agent_id": "mur", "timeout_ms": 300000u64, "summary": "x",
            "issued_at": chrono::Utc::now()
            }),
            None,
        )
        .unwrap();
    }
    // Approve the OLDER gate (h1) while h2 is the newest request.
    respond_hitl(tmp.path(), &ch.id, "h1", true, "ok");
    let resp = svc
        .load_events(&ch.id)
        .unwrap()
        .into_iter()
        .find(|e| e.kind == EventKind::HitlResponse)
        .expect("HitlResponse written for the older gate");
    assert_eq!(resp.payload["hitl_id"], "h1");
    assert_eq!(
        resp.payload["action_hash"], "AH1",
        "echoes h1's hash, not h2's"
    );
}

/// #3318: the phone's approval card shows `payload.text`, so that is where the
/// command has to be. The app then needs no update to show it.
#[test]
fn an_approval_sent_to_the_phone_shows_what_will_run() {
    let tmp = tempfile::TempDir::new().unwrap();
    crate::channel_writer::plant_writer_identity(tmp.path());
    let svc = ChannelService::open(tmp.path()).unwrap();
    let ch = svc
        .create_for_workflow("wf", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    for (id, command, summary) in [("h1", "rm -rf ~/data", "Run the tests"), ("h2", " ", "")] {
        crate::channel_writer::append_as_writer(
            &svc,
            tmp.path(),
            &ch.id,
            crate::channel_writer::Authorship::system(),
            EventKind::HitlRequest,
            serde_json::json!({
                "hitl_id": id, "action_hash": "AH", "tier": "destructive",
                "tool_name": "sh", "tool_input": { "command": command },
                "step_or_call_id": "s0", "agent_id": "mur", "timeout_ms": 1000,
                "summary": summary, "issued_at": chrono::Utc::now(),
            }),
            None,
        )
        .unwrap();
    }

    let evs = channel_query(tmp.path(), "events", Some(ch.id.clone()), None).unwrap();
    let text = |i: usize| evs[i]["payload"]["text"].as_str().unwrap_or_default();
    assert!(text(0).contains("rm -rf ~/data"), "{}", text(0));
    assert!(text(0).contains("Run the tests"), "{}", text(0));
    assert!(text(1).contains("can only be denied"), "{}", text(1));

    respond_hitl(tmp.path(), &ch.id, "h2", true, "");
    let answered = |svc: &ChannelService| {
        svc.load_events(&ch.id)
            .unwrap()
            .iter()
            .filter(|e| e.kind == EventKind::HitlResponse)
            .count()
    };
    assert_eq!(answered(&svc), 0, "an allow for nothing is not recorded");
    respond_hitl(tmp.path(), &ch.id, "h2", false, "");
    assert_eq!(answered(&svc), 1);
}

/// Any agent can append a request that reuses the id of a real one. The phone
/// answers by id, so a card for the copy would allow the real command.
#[test]
fn a_forged_request_gets_no_approval_card_on_the_phone() {
    let tmp = tempfile::TempDir::new().unwrap();
    let router = crate::channel_writer::plant_writer_identity(tmp.path());
    let svc = ChannelService::open(tmp.path()).unwrap();
    let ch = svc
        .create_for_workflow("wf", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    let request = |command: &str| {
        serde_json::json!({
            "hitl_id": "h1", "action_hash": command, "tier": "destructive",
            "tool_name": "sh", "tool_input": { "command": command },
            "step_or_call_id": "s0", "agent_id": "mur", "timeout_ms": 1000,
            "summary": "tidy", "issued_at": chrono::Utc::now(),
        })
    };
    let (system, kind) = (ChannelActor::System, EventKind::HitlRequest);
    let signed = |payload| {
        svc.append_signed(&ch.id, &router, 0, system.clone(), kind, payload, None)
            .unwrap()
    };
    let unsigned = |payload| {
        svc.append(&ch.id, system.clone(), kind, payload, None)
            .unwrap()
    };
    signed(request("old"));
    signed(request("rm -rf ~/data"));
    let forged = unsigned(request("ls"));
    // serde reads a struct from an array too; indexing one by name panics.
    // Signed and under its own id, so only the check for an object stops it.
    let array = serde_json::json!([
        "h2", "AH", "destructive", "sh", { "command": "ls" }, "s0", "mur", 1000, "tidy"
    ]);
    signed(array);
    unsigned(serde_json::json!("not a request"));

    let query = |since| channel_query(tmp.path(), "events", Some(ch.id.clone()), since).unwrap();
    let evs = query(None);
    let evs = evs.as_array().unwrap();
    let request_kind = serde_json::to_value(kind).unwrap();
    let cards: Vec<_> = evs.iter().filter(|e| e["kind"] == request_kind).collect();
    assert_eq!(evs.len(), 5);
    assert_eq!(cards.len(), 1, "{cards:?}");
    let text = cards[0]["payload"]["text"].as_str().unwrap();
    assert!(text.contains("rm -rf ~/data"), "{text}");
    // Nor when the phone only asks for what is new.
    let newer = query(Some(forged.seq));
    assert!(!newer.to_string().contains("\"ls\""), "{newer}");
    assert!(
        newer
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["kind"] != request_kind),
        "{newer}"
    );
}

#[test]
fn respond_hitl_from_params_dispatches_a_well_formed_request() {
    let tmp = tempfile::TempDir::new().unwrap();
    let router = crate::channel_writer::plant_writer_identity(tmp.path());
    let svc = mur_channel::ChannelService::open(tmp.path()).unwrap();
    let ch = svc
        .create_for_agent("mur", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    svc.append_signed(
        &ch.id,
        &router,
        0,
        ChannelActor::System,
        EventKind::HitlRequest,
        serde_json::json!({
            "hitl_id": "h1", "action_hash": "AH", "tier": "destructive",
            "tool_name": "bash", "tool_input": {}, "step_or_call_id": "s0",
            "agent_id": "mur", "timeout_ms": 300000u64, "summary": "x",
            "issued_at": chrono::Utc::now()
        }),
        None,
    )
    .unwrap();

    let params = serde_json::json!({
        "channel_id": ch.id, "hitl_id": "h1", "allow": true, "reason": "ok"
    });
    let out = respond_hitl_from_params(tmp.path(), &params);
    assert_eq!(out, Some((ch.id.clone(), "h1".to_string())));
    assert_eq!(
        svc.load_events(&ch.id)
            .unwrap()
            .iter()
            .filter(|e| e.kind == EventKind::HitlResponse)
            .count(),
        1,
        "a well-formed dispatch writes exactly one HitlResponse"
    );

    // Malformed params (missing hitl_id) → None, nothing written.
    let bad = serde_json::json!({ "channel_id": ch.id, "allow": true });
    assert_eq!(respond_hitl_from_params(tmp.path(), &bad), None);
    assert_eq!(
        svc.load_events(&ch.id)
            .unwrap()
            .iter()
            .filter(|e| e.kind == EventKind::HitlResponse)
            .count(),
        1,
        "malformed params write nothing"
    );
}

#[test]
fn pair_window_is_single_use_and_rejects_wrong_token() {
    let tmp = tempfile::TempDir::new().unwrap();
    let home = tmp.path();
    // No window → nothing can be consumed.
    assert!(!try_consume_pair_window(home, "anything"), "no window yet");

    let (_wid, token) = mint_pair_window(home, "mur").unwrap();
    // The window file holds the plaintext token (0600) — the daemon recomputes
    // the HMAC proof against it; the token is never TRANSMITTED on the wire.
    let raw = std::fs::read_to_string(pair_window_path(home)).unwrap();
    assert!(
        raw.contains(&token),
        "window file stores the token for HMAC recompute"
    );

    // Wrong token never consumes the window.
    assert!(
        !try_consume_pair_window(home, "wrong"),
        "wrong token rejected"
    );
    assert!(
        pair_window_path(home).exists(),
        "rejected attempt leaves the window"
    );

    // Correct token consumes exactly once (single-use burn).
    assert!(
        try_consume_pair_window(home, &token),
        "correct token consumes"
    );
    assert!(!pair_window_path(home).exists(), "window burned after use");
    assert!(!try_consume_pair_window(home, &token), "cannot be reused");
}

#[test]
fn pair_window_expires() {
    let tmp = tempfile::TempDir::new().unwrap();
    let home = tmp.path();
    let (_wid, token) = mint_pair_window(home, "mur").unwrap();
    // Force expiry by rewriting the file with a past `expires_at`.
    let mut wf: PairWindowFile =
        serde_json::from_str(&std::fs::read_to_string(pair_window_path(home)).unwrap()).unwrap();
    wf.expires_at = 1; // 1970
    std::fs::write(pair_window_path(home), serde_json::to_string(&wf).unwrap()).unwrap();
    assert!(
        !try_consume_pair_window(home, &token),
        "expired window rejected"
    );
    assert!(!pair_window_path(home).exists(), "expired window swept");
}

#[test]
fn sweep_removes_only_expired_windows() {
    let tmp = tempfile::TempDir::new().unwrap();
    let home = tmp.path();
    // A live window survives the sweep.
    mint_pair_window(home, "mur").unwrap();
    sweep_expired_pair_window(home);
    assert!(pair_window_path(home).exists(), "live window kept");
    // An expired window is removed by the sweep (so a clock rollback finds
    // nothing to revive).
    let mut wf: PairWindowFile =
        serde_json::from_str(&std::fs::read_to_string(pair_window_path(home)).unwrap()).unwrap();
    wf.expires_at = 1;
    std::fs::write(pair_window_path(home), serde_json::to_string(&wf).unwrap()).unwrap();
    sweep_expired_pair_window(home);
    assert!(!pair_window_path(home).exists(), "expired window swept");
}

#[test]
fn list_and_remove_paired_devices_by_fingerprint() {
    let tmp = tempfile::TempDir::new().unwrap();
    let home = tmp.path();
    add_paired_device(home, "zKEY_AAA").unwrap();
    add_paired_device(home, "zKEY_BBB").unwrap();
    let devices = list_paired_devices(home);
    assert_eq!(devices.len(), 2);
    let (pk, fp) = devices[0].clone();
    // Remove by fingerprint prefix.
    let removed = remove_paired_device(home, &fp[..6]).unwrap();
    assert_eq!(removed.as_deref(), Some(pk.as_str()));
    assert!(
        !is_device_paired(home, &pk),
        "removed device no longer paired"
    );
    assert_eq!(list_paired_devices(home).len(), 1);
    // Non-matching fragment removes nothing.
    assert_eq!(remove_paired_device(home, "deadbeef").unwrap(), None);
}

#[test]
fn paired_envelope_ok_requires_a_paired_device_and_intact_signature() {
    use mur_common::identity::AgentIdentity;
    let tmp = tempfile::TempDir::new().unwrap();
    let home = tmp.path();
    let id = AgentIdentity::generate();
    let env = mur_common::bridge::envelope::sign_payload(b"{}".to_vec(), &id, 1);
    let pk = env.bridge_pubkey_multibase.clone();

    // Valid signature but the device has never paired → rejected. This is the
    // crux of the relay fix: self-consistent signing is not enough.
    assert!(!paired_envelope_ok(home, &env), "unpaired device rejected");

    // After the token handshake records the device → accepted.
    add_paired_device(home, &pk).unwrap();
    assert!(is_device_paired(home, &pk));
    assert!(paired_envelope_ok(home, &env), "paired + signed accepted");

    // Tampered payload (signature no longer matches) → rejected even when paired.
    let mut tampered = env.clone();
    tampered.payload = br#"{"x":1}"#.to_vec();
    assert!(
        !paired_envelope_ok(home, &tampered),
        "paired but broken signature rejected"
    );

    // A different device's key is not paired → rejected.
    let other = AgentIdentity::generate();
    let other_env = mur_common::bridge::envelope::sign_payload(b"{}".to_vec(), &other, 1);
    assert!(
        !paired_envelope_ok(home, &other_env),
        "a different (unpaired) device is rejected"
    );
}

#[test]
fn resume_proof_ok_binds_to_the_issued_nonce_and_paired_key() {
    use mur_common::identity::{AgentIdentity, encode_pubkey};
    let tmp = tempfile::TempDir::new().unwrap();
    let home = tmp.path();
    let id = AgentIdentity::generate();
    let pk = encode_pubkey(&id.verifying_key());
    add_paired_device(home, &pk).unwrap();

    let nonce = new_challenge_nonce();
    let proof = mur_common::bridge::envelope::sign_payload(nonce.as_bytes().to_vec(), &id, 1);

    // Correct device + signature over the exact issued nonce → accepted.
    assert!(
        resume_proof_ok(home, &pk, &nonce, &proof),
        "valid resume proof"
    );

    // A proof over a DIFFERENT nonce is rejected (replay/another connection).
    let other_nonce = new_challenge_nonce();
    assert!(
        !resume_proof_ok(home, &pk, &other_nonce, &proof),
        "proof must sign the daemon-issued nonce"
    );

    // An unpaired device cannot resume even with a valid signature.
    let stranger = AgentIdentity::generate();
    let spk = encode_pubkey(&stranger.verifying_key());
    let sproof =
        mur_common::bridge::envelope::sign_payload(nonce.as_bytes().to_vec(), &stranger, 1);
    assert!(
        !resume_proof_ok(home, &spk, &nonce, &sproof),
        "unpaired device cannot resume"
    );

    // A proof whose envelope key != the claimed pubkey is rejected.
    assert!(
        !resume_proof_ok(home, &pk, &nonce, &sproof),
        "envelope key must match the claimed pubkey"
    );
}

#[test]
fn verify_hello_proof_accepts_correct_token_and_is_single_use() {
    use mur_common::mobile::{
        PAIR_ROLE_DAEMON_TO_PHONE, PAIR_ROLE_PHONE_TO_DAEMON, pair_proof, pair_transcript,
    };
    let tmp = tempfile::TempDir::new().unwrap();
    let home = tmp.path();
    let (wid, token) = mint_pair_window(home, "mur").unwrap();
    let (proto, agent, did, pubkey) = (2u32, "mur", "zDAEMON", "zPHONE");
    let nonce = new_challenge_nonce();
    let nonce_b = nonce.as_bytes();

    // Phone computes the proof from the token (never sent).
    let good = pair_proof(
        token.as_bytes(),
        &pair_transcript(
            PAIR_ROLE_PHONE_TO_DAEMON,
            proto,
            agent,
            &wid,
            did,
            pubkey,
            nonce_b,
        ),
    );
    let confirm = verify_hello_proof(home, &wid, proto, agent, did, pubkey, nonce_b, &good)
        .expect("correct proof accepted");
    // Confirm MAC matches the daemon→phone transcript (phone will verify this).
    let expect_confirm = pair_proof(
        token.as_bytes(),
        &pair_transcript(
            PAIR_ROLE_DAEMON_TO_PHONE,
            proto,
            agent,
            &wid,
            did,
            pubkey,
            nonce_b,
        ),
    );
    assert_eq!(confirm, expect_confirm.to_vec());
    // Single-use: window burned, a second proof fails.
    assert!(
        verify_hello_proof(home, &wid, proto, agent, did, pubkey, nonce_b, &good).is_none(),
        "window is single-use"
    );
}

#[test]
fn verify_hello_proof_rejects_wrong_token_and_bad_nonce() {
    use mur_common::mobile::{PAIR_ROLE_PHONE_TO_DAEMON, pair_proof, pair_transcript};
    let tmp = tempfile::TempDir::new().unwrap();
    let home = tmp.path();
    let (wid, _token) = mint_pair_window(home, "mur").unwrap();
    let (proto, agent, did, pubkey) = (2u32, "mur", "zDAEMON", "zPHONE");
    let nonce = new_challenge_nonce();
    // Proof computed with the WRONG token → rejected, window survives (until cap).
    let bad = pair_proof(
        b"not-the-token",
        &pair_transcript(
            PAIR_ROLE_PHONE_TO_DAEMON,
            proto,
            agent,
            &wid,
            did,
            pubkey,
            nonce.as_bytes(),
        ),
    );
    assert!(
        verify_hello_proof(
            home,
            &wid,
            proto,
            agent,
            did,
            pubkey,
            nonce.as_bytes(),
            &bad
        )
        .is_none()
    );
    assert!(
        lookup_pair_window(home, &wid).is_some(),
        "one bad attempt doesn't burn"
    );
    // Unknown wid → None.
    assert!(
        verify_hello_proof(
            home,
            "nope",
            proto,
            agent,
            did,
            pubkey,
            nonce.as_bytes(),
            &bad
        )
        .is_none()
    );
}

#[test]
fn persist_without_channel_skips_a_newer_fleet_run() {
    // A fleet run the agent joined after its last chat must not receive the
    // phone's next message.
    let tmp = tempfile::TempDir::new().unwrap();
    let svc = mur_channel::ChannelService::open(tmp.path()).unwrap();
    let chat = svc
        .create_for_agent("mur", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));
    let fleet = svc
        .create_for_fleet(
            "projectx",
            "mur",
            &["mur".into()],
            mur_channel::service::ChannelOwner::Legacy,
        )
        .unwrap();
    persist_mobile_exchange(tmp.path(), "mur", "q", "ans");
    assert_eq!(svc.load_events(&chat.id).unwrap().len(), 2);
    assert!(svc.load_events(&fleet.id).unwrap().is_empty());
}

#[test]
fn agent_display_name_reads_profile_and_falls_back_to_id() {
    let tmp = tempfile::TempDir::new().unwrap();
    assert_eq!(agent_display_name(tmp.path(), "ghost"), "ghost");
    let mut p = mur_common::agent::AgentProfile::default_for_tests();
    p.name = "mur".into();
    p.display_name = "MUR".into();
    let dir = tmp.path().join("agents").join("mur");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("profile.yaml"),
        serde_yaml_ng::to_string(&p).unwrap(),
    )
    .unwrap();
    assert_eq!(agent_display_name(tmp.path(), "mur"), "MUR");
    p.display_name = "  ".into();
    std::fs::write(
        dir.join("profile.yaml"),
        serde_yaml_ng::to_string(&p).unwrap(),
    )
    .unwrap();
    assert_eq!(agent_display_name(tmp.path(), "mur"), "mur");
}

#[test]
fn a_declined_mobile_reply_is_marked_in_the_channel() {
    let tmp = tempfile::tempdir().unwrap();
    for usage in [
        serde_json::json!({ mur_common::channel::DECLINED_KEY: true }),
        serde_json::json!({}),
    ] {
        let declined = task_declined(&serde_json::json!({ "usage": usage }));
        persist_mobile_exchange_into(tmp.path(), "mur", None, "q", "half", declined);
    }
    let svc = ChannelService::open(tmp.path()).unwrap();
    let id = svc.latest_for_agent("mur").unwrap().expect("channel");
    let marked: Vec<bool> = svc
        .load_events(&id)
        .unwrap()
        .iter()
        .map(|e| mur_common::channel::is_declined_reply(&e.payload))
        .collect();
    assert_eq!(marked, [false, true, false, false]);
}

/// A phone message names its channel, so a refusal there counts for the next.
#[test]
fn a_phone_message_names_its_conversation() {
    let tmp = tempfile::TempDir::new().unwrap();
    let named = |channel: Option<&str>, mut params: serde_json::Value| {
        name_conversation(tmp.path(), "mur", channel, &mut params);
        params["context"]["task_id"].as_str().map(str::to_owned)
    };
    let message = || serde_json::json!({ "message": {} });
    assert_eq!(named(None, serde_json::json!({ "id": "t1" })), None);

    let first = named(None, message()).expect("a channel made for it");
    assert_eq!(named(None, message()), Some(first), "the next one finds it");
    assert_eq!(named(Some("ch"), message()).as_deref(), Some("ch"));
    for (context, want) in [
        (serde_json::json!({ "task_id": "t1" }), "t1"),
        (serde_json::json!({ "task_id": null }), "ch"),
        (serde_json::json!(null), "ch"),
    ] {
        let params = serde_json::json!({ "message": {}, "context": context });
        assert_eq!(named(Some("ch"), params).as_deref(), Some(want));
    }
}
