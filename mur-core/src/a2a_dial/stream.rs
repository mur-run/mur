use super::*;

/// Dial a *running* agent's `message/send` and stream token deltas to
/// `on_delta` as they arrive, returning the final task result. Requires the
/// agent to be up (uses its unix socket); the runtime emits `message/delta`
/// notifications during generation. Names resolve case-insensitively.
#[allow(dead_code)] // used by workspace-excluded mur-hub-gui
/// Stream a `message/send` turn. `on_delta` receives `(text, thinking,
/// task_id)`, where `task_id` is the turn id the runtime stamps on each
/// `message/delta` (empty string if the agent predates per-connection routing).
/// The runtime already routes deltas to this connection only; the id lets a
/// client defensively drop anything not matching the turn it issued.
/// `on_step` receives tool-step events (`step/started`, `step/completed`).
pub fn dial_message_streaming(
    home: &Path,
    agent_name: &str,
    params: Value,
    on_delta: impl FnMut(&str, bool, &str),
    on_hitl: impl FnMut(Value),
    on_step: impl FnMut(StepEvent),
) -> Result<Value> {
    dial_message_streaming_polled(home, agent_name, params, on_delta, on_hitl, on_step, None)
}

/// A caller-side check run while a streaming turn is in flight (#1758).
/// `check` runs about every `every` — between frames and while the peer is
/// silent — and an error it returns ends the dial with that error (the
/// connection is dropped; cancelling the task is the caller's job, by the
/// id in [`PollState::task_id`]).
pub struct DialPoll<'a> {
    pub every: Duration,
    pub check: &'a mut dyn FnMut(&PollState<'_>) -> Option<anyhow::Error>,
}

/// What a [`DialPoll`] check sees about the turn so far.
#[derive(Debug, Clone, Copy)]
pub struct PollState<'s> {
    /// Wall time since the request, minus time spent inside `on_hitl`
    /// (a human answering an approval is not execution time).
    pub elapsed: Duration,
    /// Time since the last agent-authored frame (anything but a bare
    /// `turn/heartbeat`), or since the request if none arrived yet. An
    /// approval answered in `on_hitl` also counts as activity.
    pub idle: Duration,
    /// The turn's task id, from the first frame that carried one.
    pub task_id: Option<&'s str>,
}

/// [`dial_message_streaming`] with an optional [`DialPoll`]. `None` keeps
/// the plain behaviour: one read timeout equal to the idle timeout.
pub fn dial_message_streaming_polled(
    home: &Path,
    agent_name: &str,
    params: Value,
    mut on_delta: impl FnMut(&str, bool, &str),
    mut on_hitl: impl FnMut(Value),
    mut on_step: impl FnMut(StepEvent),
    mut poll: Option<DialPoll<'_>>,
) -> Result<Value> {
    let agent_name = &canonicalize_agent_name(home, agent_name);
    let lock_path = home.join("agents").join(agent_name).join("running.lock");
    if !lock_path.exists() {
        bail!(
            "agent '{agent_name}' is not running (no {})",
            lock_path.display()
        );
    }
    let request_id = json!(1);
    let request = json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "message/send",
        "params": params,
    });
    let bytes = fs::read(&lock_path).with_context(|| format!("read {}", lock_path.display()))?;
    let lock: LockFile = serde_json::from_slice(&bytes).context("parse running.lock")?;
    let proto = lock.proto_version;
    let sock = lock
        .transports
        .unix_socket
        .ok_or_else(|| anyhow!("agent '{agent_name}' has no unix-socket transport"))?;

    #[cfg(unix)]
    {
        use std::io::{BufRead, BufReader, Write};
        let timeout = dial_io_timeout_for(proto);
        let mut stream = std::os::unix::net::UnixStream::connect(&sock)
            .with_context(|| format!("connect {sock}"))?;
        // Bound both directions — see `dial_socket` for why. This is an idle
        // timeout: each `message/delta`/`step/*` notification during
        // generation resets it, so legitimately long-but-active turns are
        // unaffected; only a genuinely stalled peer trips it.
        deadline::tolerate_hung_up(stream.set_write_timeout(Some(timeout)))
            .context("set write timeout")?;
        deadline::tolerate_hung_up(stream.set_read_timeout(Some(timeout)))
            .context("set read timeout")?;
        let line = format!("{}\n", serde_json::to_string(&request)?);
        stream.write_all(line.as_bytes()).map_err(|e| {
            if is_io_timeout(&e) {
                anyhow!(
                    "agent '{agent_name}' did not accept the request within {}s (write timed out); \
                     check `mur agent logs {agent_name}`",
                    timeout.as_secs()
                )
            } else {
                anyhow!(e).context("write request")
            }
        })?;
        stream.flush().context("flush request")?;
        // With a poll, read in short ticks and track the idle timeout here,
        // so the check also runs while the peer is silent.
        let tick = poll.as_ref().map_or(timeout, |p| p.every.min(timeout));
        deadline::tolerate_hung_up(stream.set_read_timeout(Some(tick)))
            .context("set read timeout")?;
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut last_frame: Option<(String, String)> = None;
        let mut buf: Vec<u8> = Vec::new();
        let started = Instant::now();
        let mut last_read = started;
        let mut last_poll = started;
        let mut last_activity = started;
        let mut hitl_wait = Duration::ZERO;
        let mut task_id: Option<String> = None;
        let mut frame_done = false;
        loop {
            // The idle timeout counts from the end of the last frame's
            // callbacks, as the per-read socket timeout used to.
            if frame_done {
                last_read = Instant::now();
                frame_done = false;
            }
            if let Some(p) = poll.as_mut()
                && last_poll.elapsed() >= p.every
            {
                last_poll = Instant::now();
                let state = PollState {
                    elapsed: started.elapsed().saturating_sub(hitl_wait),
                    idle: last_activity.elapsed(),
                    task_id: task_id.as_deref(),
                };
                if let Some(e) = (p.check)(&state) {
                    return Err(e);
                }
            }
            let before = buf.len();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) => break,
                Ok(_) => last_read = Instant::now(),
                Err(e) if is_io_timeout(&e) => {
                    if buf.len() > before {
                        last_read = Instant::now();
                    }
                    if last_read.elapsed() >= timeout {
                        return Err(timeout_error(
                            agent_name,
                            proto,
                            timeout,
                            last_frame.as_ref(),
                            "went idle for",
                        ));
                    }
                    continue;
                }
                Err(e) if is_peer_gone(&e) => return Err(target_exited(agent_name)),
                Err(e) => return Err(anyhow!(e).context("read response line")),
            }
            let parsed = serde_json::from_slice::<Value>(&buf);
            buf.clear();
            let Ok(v) = parsed else { continue };
            frame_done = true;
            note_frame(&mut last_frame, &v);
            if let Some(m) = v.get("method").and_then(Value::as_str) {
                if m != HEARTBEAT_METHOD {
                    last_activity = Instant::now();
                }
                if task_id.is_none()
                    && m != mur_common::egress_event::DENIED_METHOD
                    && let Some(id) = v
                        .get("params")
                        .and_then(|p| p.get("task_id"))
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                {
                    task_id = Some(id.to_string());
                }
            }
            if v.get("method").and_then(Value::as_str) == Some("message/delta") {
                let params = v.get("params");
                if let Some(t) = params.and_then(|p| p.get("text")).and_then(Value::as_str) {
                    let thinking = params
                        .and_then(|p| p.get("thinking"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let delta_task_id = params
                        .and_then(|p| p.get("task_id"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    on_delta(t, thinking, delta_task_id);
                }
                continue;
            }
            if v.get("method").and_then(Value::as_str) == Some("step/started") {
                if let Some(params) = v.get("params") {
                    on_step(parse_step(params, false));
                }
                continue;
            }
            if v.get("method").and_then(Value::as_str) == Some("step/completed") {
                if let Some(params) = v.get("params") {
                    on_step(parse_step(params, true));
                }
                continue;
            }
            if v.get("method").and_then(Value::as_str) == Some("step/tokens") {
                if let Some(ev) = v.get("params").and_then(parse_step_tokens) {
                    on_step(ev);
                }
                continue;
            }
            if v.get("method").and_then(Value::as_str)
                == Some(mur_common::egress_event::DENIED_METHOD)
            {
                if let Some(ev) = v.get("params").and_then(|p| {
                    serde_json::from_value::<mur_common::egress_event::EgressDenied>(p.clone()).ok()
                }) {
                    // A denial stamped for another turn is that session's
                    // (a pre-routing runtime broadcasts it). Unstamped ones
                    // name no turn and still show. Until this turn's id is
                    // known, a stamped one cannot be ours.
                    let ours = match (&ev.task_id, &task_id) {
                        (None, _) => true,
                        (Some(theirs), Some(mine)) => theirs == mine,
                        (Some(_), None) => false,
                    };
                    if ours {
                        on_step(StepEvent::EgressDenied(ev));
                    }
                }
                continue;
            }
            if v.get("method").and_then(Value::as_str)
                == Some(mur_agent_runtime::hitl::batch::APPROVAL_EXTENDED_METHOD)
            {
                if let Some(ev) = v.get("params").and_then(parse_approval_extended) {
                    on_step(ev);
                }
                continue;
            }
            if v.get("method").and_then(Value::as_str)
                == Some(mur_agent_runtime::tools::guarded::release::REVIEWER_RELEASED_METHOD)
            {
                if let Some(ev) = v.get("params").and_then(parse_reviewer_released) {
                    on_step(ev);
                }
                continue;
            }
            if v.get("method").and_then(Value::as_str)
                == Some(mur_agent_runtime::protocol::turn_queued::TURN_QUEUED_METHOD)
            {
                if let Some(ev) = v.get("params").and_then(parse_turn_queued) {
                    on_step(ev);
                }
                continue;
            }
            if v.get("method").and_then(Value::as_str) == Some("tool/approval_needed") {
                if let Some(params) = v.get("params").cloned() {
                    let asked = Instant::now();
                    on_hitl(params);
                    hitl_wait += asked.elapsed();
                    last_activity = Instant::now();
                }
                continue;
            }
            if v.get("id") == Some(&request_id) {
                if let Some(err) = v.get("error") {
                    bail!("agent '{agent_name}' returned error: {err}");
                }
                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
            }
        }
        Err(target_exited(agent_name))
    }
    #[cfg(not(unix))]
    {
        let _ = (sock, &mut poll);
        bail!("unix socket transport is only supported on unix hosts")
    }
}

/// The runtime's keep-alive frame: proves the peer is up, not that the
/// agent is making progress.
const HEARTBEAT_METHOD: &str = mur_agent_runtime::protocol::heartbeat::HEARTBEAT_METHOD;
