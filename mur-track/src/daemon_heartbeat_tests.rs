use super::*;

const STALE: u64 = 60;

fn body(v: serde_json::Value) -> String {
    v.to_string()
}

fn classify(b: Option<&str>, now: DateTime<Utc>) -> DaemonState {
    DaemonHeartbeat::classify(b, STALE, now)
}

#[test]
fn no_file_or_garbage_is_absent() {
    let now = Utc::now();
    assert_eq!(classify(None, now), DaemonState::Absent);
    assert_eq!(classify(Some("not json"), now), DaemonState::Absent);
    assert_eq!(classify(Some("{}"), now), DaemonState::Absent);
}

#[test]
fn stale_beat_is_stale() {
    let now = Utc::now();
    let hb = DaemonHeartbeat::current(1, now - chrono::Duration::seconds(90), Some(now));
    let b = serde_json::to_string(&hb).unwrap();
    assert_eq!(classify(Some(&b), now), DaemonState::Stale { age_secs: 90 });
}

#[test]
fn future_dated_beat_is_rejected() {
    let now = Utc::now();
    let ahead = now + chrono::Duration::seconds(3600);
    let b = serde_json::to_string(&DaemonHeartbeat::current(1, ahead, Some(ahead))).unwrap();
    assert_eq!(
        classify(Some(&b), now),
        DaemonState::FutureDated { ahead_secs: 3600 }
    );
}

#[test]
fn pre_versioning_heartbeat_is_too_old() {
    // Byte-for-byte what a pre-#2547 daemon writes.
    let now = Utc::now();
    let b = body(serde_json::json!({"pid": 1, "heartbeat_at": now.to_rfc3339()}));
    assert_eq!(
        classify(Some(&b), now),
        DaemonState::TooOld { protocol: None }
    );
}

#[test]
fn unsupported_protocol_is_too_old_or_too_new() {
    let now = Utc::now();
    let with = |p: u32| {
        body(serde_json::json!({
            "pid": 1, "protocol": p, "heartbeat_at": now, "last_sweep_ok_at": now,
        }))
    };
    if MIN_DAEMON_PROTOCOL > 0 {
        let old = MIN_DAEMON_PROTOCOL - 1;
        assert_eq!(
            classify(Some(&with(old)), now),
            DaemonState::TooOld {
                protocol: Some(old)
            }
        );
    }
    let new = DAEMON_PROTOCOL + 1;
    assert_eq!(
        classify(Some(&with(new)), now),
        DaemonState::TooNew { protocol: new }
    );
}

#[test]
fn current_daemon_without_a_recent_sweep_is_not_serving() {
    let now = Utc::now();
    let never = serde_json::to_string(&DaemonHeartbeat::current(1, now, None)).unwrap();
    assert_eq!(classify(Some(&never), now), DaemonState::NotServing);
    let long_ago = now - chrono::Duration::seconds(600);
    let old = serde_json::to_string(&DaemonHeartbeat::current(1, now, Some(long_ago))).unwrap();
    assert_eq!(classify(Some(&old), now), DaemonState::NotServing);
}

#[test]
fn current_serving_daemon_is_serving() {
    let now = Utc::now();
    let at = now - chrono::Duration::seconds(5);
    let b = serde_json::to_string(&DaemonHeartbeat::current(1, at, Some(at))).unwrap();
    assert_eq!(classify(Some(&b), now), DaemonState::Serving);
}

#[test]
fn unknown_fields_are_ignored() {
    let now = Utc::now();
    let b = body(serde_json::json!({
        "pid": 1, "protocol": DAEMON_PROTOCOL, "heartbeat_at": now,
        "last_sweep_ok_at": now, "started_at": now, "future_field": [1, 2],
    }));
    assert_eq!(classify(Some(&b), now), DaemonState::Serving);
}

#[test]
fn only_a_daemon_that_says_so_takes_a_jobs_deadline() {
    let now = Utc::now();
    let current = serde_json::to_string(&DaemonHeartbeat::current(1, now, Some(now))).unwrap();
    assert!(DaemonHeartbeat::takes_jobs_deadline(Some(&current)));
    // What a daemon from before the field writes. It still serves the rest.
    let older = body(serde_json::json!({
        "pid": 1, "protocol": DAEMON_PROTOCOL, "heartbeat_at": now, "last_sweep_ok_at": now,
    }));
    assert!(!DaemonHeartbeat::takes_jobs_deadline(Some(&older)));
    assert_eq!(classify(Some(&older), now), DaemonState::Serving);
    assert!(!DaemonHeartbeat::takes_jobs_deadline(None));
}
