import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { HitlRequest, PermissionsView } from "../types";
import { useT } from "../i18n";
import { InboxIcon } from "./home/InboxIcon";
import { alwaysRuleFor, grantHintFor, settledElsewhere, type SettledElsewhere } from "./hitlModel";

interface Props {
  request: HitlRequest;
  /** P1 permissions view, for the grant hint. `null` = unknown, no hint. */
  perms: PermissionsView | null;
  /** Whether a profile write needs a restart to land (it always does while running). */
  isRunning: boolean;
  /** Set when the call was answered somewhere else: whether it was allowed. */
  answeredElsewhere?: boolean;
  /** Another card in the log still waits. An answered card then keeps its size:
   *  shrinking would move the next card's Allow under a double click. */
  othersWaiting?: boolean;
  /** Called when this card no longer waits, however it ended. */
  onSettled?: (hitlId: string) => void;
  /** Called before paint when a line or a form came or went, which moves the
   *  cards below. */
  onResized?: (hitlId: string) => void;
}

export function HitlCard({ request, perms, isRunning, answeredElsewhere, othersWaiting, onSettled, onResized }: Props) {
  const { t } = useT();
  const shown = request.shown_text ?? "";
  // A name or path that had to be escaped above would look different on a
  // button than it is, so no lasting rule or grant is offered for it.
  const rule = alwaysRuleFor(request.tool_name);
  const always = rule && shown.includes(rule.pattern) ? rule : null;
  const hint = grantHintFor(request.tool_name, request.tool_input, perms);
  const grant = hint && shown.includes(hint.path) ? hint : null;
  const [ruleWritten, setRuleWritten] = useState(false);
  const [granted, setGranted] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const timeoutSecs = Math.floor(request.timeout_ms / 1000);
  const [remaining, setRemaining] = useState(timeoutSecs);
  const [responded, setResponded] = useState<"allowed" | "denied" | "timeout" | SettledElsewhere | null>(null);
  const [busy, setBusy] = useState(false);
  const [showReasonInput, setShowReasonInput] = useState(false);
  const [reason, setReason] = useState("");
  const intervalRef = useRef<ReturnType<typeof setInterval> | null>(null);

  useEffect(() => {
    // Already answered by a session grant: nothing to count down to.
    if (request.auto_allowed) return;
    intervalRef.current = setInterval(() => {
      setRemaining((r) => {
        if (r <= 1) {
          clearInterval(intervalRef.current!);
          setResponded("timeout");
          return 0;
        }
        return r - 1;
      });
    }, 1000);
    return () => clearInterval(intervalRef.current!);
  }, [request.auto_allowed]);

  // This window's own answer is reported back too; it is already on the card, or
  // on its way (`busy`). Time running out here is only this card's own guess.
  useEffect(() => {
    if (answeredElsewhere === undefined || busy || (responded && responded !== "timeout")) return;
    clearInterval(intervalRef.current!);
    setResponded(answeredElsewhere ? "allowedElsewhere" : "deniedElsewhere");
  }, [answeredElsewhere, responded, busy]);

  useEffect(() => {
    if (responded) onSettled?.(request.hitl_id);
  }, [responded, onSettled, request.hitl_id]);

  // Everything that changes the height of a card while others may wait.
  const extras = JSON.stringify([ruleWritten, granted, error, showReasonInput, grant !== null]);
  const drawnExtras = useRef(extras);
  useLayoutEffect(() => {
    if (drawnExtras.current === extras) return;
    drawnExtras.current = extras;
    onResized?.(request.hitl_id);
  }, [extras, onResized, request.hitl_id]);

  // State, because a card that has shrunk stays so, whatever is asked later.
  const [compact, setCompact] = useState(false);
  if (responded && !othersWaiting && !compact) setCompact(true);

  // "Don't ask again this session" = the one-time allow, then remember the
  // key the Rust side computed. The next batch it fully covers is allowed
  // there and shown here as an info card.
  async function respondSession() {
    const sg = request.session_grant;
    if (!sg || !request.channel_id || responded || busy) return;
    if (!(await respond(true))) return;
    try {
      await invoke("hitl_session_allow", { name: request.agent, channelId: request.channel_id, key: sg.key });
    } catch (e) {
      setError(String(e));
    }
  }

  /** Whether the agent took the answer. A refused answer leaves the card open
   *  with the reason: showing it as settled would claim a decision that did
   *  not land, and hide that the call is still waiting. The exception is a
   *  call that no longer waits: the card then closes with how it ended. */
  async function respond(allow: boolean, denyReason?: string): Promise<boolean> {
    if (responded || busy) return false;
    setBusy(true);
    setError(null);
    try {
      await invoke("agent_hitl_respond", {
        name: request.agent,
        hitlId: request.hitl_id,
        allow,
        reason: denyReason ?? null,
        shownHash: request.shown_hash ?? null,
      });
      clearInterval(intervalRef.current!);
      setResponded(allow ? "allowed" : "denied");
      return true;
    } catch (e) {
      const settled = settledElsewhere(String(e));
      if (settled) {
        clearInterval(intervalRef.current!);
        setResponded(settled);
      } else {
        setError(String(e));
      }
      return false;
    } finally {
      setBusy(false);
    }
  }

  // "Always" = the one-time allow (releases the open gate now) THEN the exact
  // rule (takes effect on restart). Never the other way round: a rule write
  // cannot release a gate that is open now.
  async function respondAlways() {
    if (!always || responded || busy) return;
    if (!(await respond(true))) return;
    try {
      await invoke("agent_perm_set_tool", {
        name: request.agent,
        pattern: always.pattern,
        policy: always.policy,
      });
      setRuleWritten(true);
    } catch (e) {
      setError(String(e));
    }
  }

  // The grant is a separate control: it changes what the agent can reach,
  // not whether this call may run. Never bundled into "always".
  async function doGrant() {
    if (!grant || busy) return;
    setBusy(true);
    try {
      await invoke("agent_perm_grant_path", { name: request.agent, verb: grant.verb, path: grant.path });
      setGranted(true);
      setRuleWritten(true);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }

  const restartHint = ruleWritten ? (
    <div className="hitl-card__hint">{t(isRunning ? "perm.restartHint" : "perm.saved")}</div>
  ) : null;

  function toolLabel(name: string): string {
    const m = name.match(/^mcp__([^_]+(?:_[^_]+)*)__(.+)$/);
    if (m) return `${m[1].replace(/_/g, "-")} · ${m[2]}`;
    return name;
  }

  if (request.auto_allowed) {
    return (
      <div className="hitl-card hitl-card--resolved hitl-card--allowed">
        <span className="hitl-card__label">
          {t("hitl.autoAllowed", { label: request.session_grant?.label ?? toolLabel(request.tool_name) })}
        </span>
      </div>
    );
  }

  const outcome = responded && {
    timeout: { tone: "timeout", label: t("hitl.timedOut") },
    allowed: { tone: "allowed", label: t("hitl.card.allowed") },
    denied: { tone: "denied", label: t("hitl.card.denied") },
    allowedElsewhere: { tone: "allowed", label: t("hitl.allowedElsewhere") },
    deniedElsewhere: { tone: "denied", label: t("hitl.deniedElsewhere") },
    closed: { tone: "timeout", label: t("hitl.closed") },
  }[responded];
  const failure = error && <div className="hitl-card__error">{error}</div>;

  if (outcome && compact) {
    return (
      <div className={`hitl-card hitl-card--resolved hitl-card--${outcome.tone}`}>
        <span className="hitl-card__label">{outcome.label}</span>
        {responded === "allowed" && restartHint}
        {responded === "allowed" && failure}
      </div>
    );
  }

  const mins = Math.floor(remaining / 60);
  const secs = remaining % 60;
  const countdown = `${mins}:${String(secs).padStart(2, "0")}`;

  return (
    <div className={outcome ? `hitl-card hitl-card--held hitl-card--${outcome.tone}` : "hitl-card"}>
      <div className="hitl-card__header">
        <InboxIcon kind="approval" />
        <span className="hitl-card__title">{t("hitl.gate")}</span>
        <span className="hitl-card__timer">{countdown}</span>
      </div>
      {request.terminal_lines && (
        <pre className="hitl-args">{request.terminal_lines.join("\n")}</pre>
      )}
      {request.session_grant?.terminal && (
        <div className="hitl-card__prompt">
          {t("hitl.terminal.scope", { button: t("hitl.terminal.session"), label: request.session_grant.label })}
        </div>
      )}
      <pre className="hitl-args">{shown}</pre>
      {/* Once answered, the outcome lies over the buttons and takes their room. */}
      <div className="hitl-card__foot">
        {showReasonInput ? (
          <div className="hitl-card__reason-form">
            <label className="hitl-card__reason-label">{t("hitl.denyReason")}</label>
            <textarea
              className="input"
              placeholder={t("hitl.reasonPlaceholder")}
              value={reason}
              onChange={(e) => setReason(e.target.value)}
              rows={3}
              disabled={busy}
            />
            <div className="hitl-card__actions">
              <button
                className="btn btn--danger hitl-card__btn--deny"
                onClick={() => respond(false, reason || undefined)}
                disabled={busy}
              >
                {t("hitl.confirmDeny")}
              </button>
              <button
                className="btn btn--secondary"
                onClick={() => { setShowReasonInput(false); setReason(""); }}
                disabled={busy}
              >
                {t("hitl.card.cancel")}
              </button>
            </div>
          </div>
        ) : (
          <div className="hitl-card__actions">
            <button
              className="btn btn--primary hitl-card__btn--allow"
              onClick={() => respond(true)}
              disabled={busy || !shown}
            >
              {t("hitl.allowOnce")}
            </button>
            {request.session_grant && request.channel_id && (
              <button
                className="btn btn--secondary hitl-card__btn--always"
                title={t("hitl.sessionHint", { label: request.session_grant.label })}
                onClick={() => respondSession()}
                disabled={busy || !shown}
              >
                {t(request.session_grant.terminal ? "hitl.terminal.session" : "hitl.session")}
              </button>
            )}
            {always && (
              <button
                className="btn btn--secondary hitl-card__btn--always"
                title={t("hitl.alwaysHint", { tool: request.tool_name })}
                onClick={() => respondAlways()}
                disabled={busy}
              >
                {t("hitl.always")}
              </button>
            )}
            <button
              className="btn btn--danger hitl-card__btn--deny"
              onClick={() => respond(false)}
              disabled={busy}
            >
              {t("hitl.deny")}
            </button>
            <button
              className="btn btn--secondary hitl-card__btn--deny-reason"
              onClick={() => setShowReasonInput(true)}
              disabled={busy}
            >
              {t("hitl.denyWithReason")}
            </button>
          </div>
        )}
        {outcome && <span className="hitl-card__label">{outcome.label}</span>}
      </div>
      {grant && (
        <div className="hitl-card__grant">
          <span>{t("hitl.grantHint")}</span>
          <button className="btn btn--secondary" onClick={() => doGrant()} disabled={busy || granted}>
            {granted ? "✓" : t("hitl.grant", { verb: grant.verb, path: grant.path })}
          </button>
        </div>
      )}
      {restartHint}
      {failure}
    </div>
  );
}
