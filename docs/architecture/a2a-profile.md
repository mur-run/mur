# MUR A2A Profile

> **Status: DRAFT.** Describes what the `mur-agent-runtime` crate implements today.
> The wire surface is derived from A2A v0.3 (2025-07-30). The current A2A release is
> v1.0.1 (2026-05-26), and MUR has **not** yet been brought up to it. This document is
> a statement of the gap, not a claim of conformance. Do not claim interoperability with
> stock A2A clients on the strength of it.

## 1. Scope and positioning

MUR agents talk to each other (and to local tools such as the `mur` CLI, the Hub GUI and
chat bridges) over JSON-RPC 2.0. The method names and the message/task model follow
A2A v0.3. The transports, discovery and identity model are MUR's own.

A2A v1.0 has a section on custom protocol bindings. As we read it, a custom binding is
permitted if it (a) implements every core operation, (b) keeps a data model equivalent to
the specification, (c) fully documents how service parameters are carried, and (d) documents
how each A2A error is mapped. MUR's `unix-socket`, `stdio` and `tcp+noise` transports are
intended to become such custom bindings. **That is the target positioning, not today's
state:** (a), (b) and (d) are not met until the work in section 8 is done, and (c) is only
partly documented here (section 3).

This document therefore has two jobs:

1. Specify the MUR dialect as it exists now, so third parties can implement a compatible
   client or server.
2. Record, in section 8, every known difference from A2A v1.0.x, so the alignment work is
   a checklist rather than a rediscovery.

Normative keywords (MUST, SHOULD, MAY) are used as in RFC 2119.

## 2. Versioning

A MUR card carries two independent version fields:

| Field | Type | Meaning |
|---|---|---|
| `protocolVersion` | string, currently the literal text a2a/0.3 | The A2A revision the method names and message model are derived from. **Not** the `0.3.0` string the official v0.3 spec used. |
| `proto_version` | integer, currently `9` | MUR method-surface version. Bumped only on an incompatible change to a method (a method is added, or its params/result contract changes). |

A client MUST NOT call a method whose minimum proto version exceeds the `proto_version`
the peer advertises. Features introduced after proto 1 are gated this way (for example
`turn/heartbeat` is emitted from proto 2, `hitl/list` and `hitl/forget` from proto 3).

### 2.1 Relation to A2A v1.0.x

| Aspect | A2A v1.0.x | MUR today |
|---|---|---|
| Version declaration | Per interface: `supportedInterfaces[].protocolVersion` | Single top-level `protocolVersion` string |
| Version negotiation | Client sends an `A2A-Version` header; unsupported versions get VersionNotSupportedError (-32009). An empty value from a 0.3 client is treated as 0.3. | None. `proto_version` is advertised, never negotiated. |

Planned direction: when MUR adopts v1.0, the card advertises the A2A version per interface
and keeps `proto_version` only for MUR extension methods. Until then, treat the a2a/0.3 string as
"v0.3-derived", never as "v0.3 compatible".

### 2.2 Version carrier

A caller declares the A2A version it speaks with an optional top-level `a2a_version` member on
the JSON-RPC request envelope, next to `jsonrpc`, `id`, `method` and `params`:

```json
{"jsonrpc":"2.0","id":1,"method":"tasks/get","a2a_version":"1.0","params":{"id":"t1"}}
```

- The value is `Major.Minor`. Absent or empty means `0.3`, matching A2A spec 3.6.
- It is read once per request, so it works the same on stdio, the unix socket and TCP/Noise.
  The TCP path hands the handler only the decrypted payload, so a per-connection carrier could not
  reach it.
- It is not part of `params`, so it is outside the owner proof.
- A runtime that predates the member ignores it (`JsonRpcRequest` does not deny unknown fields),
  so a new caller can talk to an old runtime and gets 0.3 behaviour.
- A version the runtime does not serve returns VersionNotSupportedError (-32009).

Status: implemented. `Dispatcher::dispatch` (`mur-agent-runtime/src/protocol/a2a_server.rs`) reads it
once into a `WireVersion` (`mur-common/src/a2a.rs`) and passes it to `HandlerError::code(wire)` and
`HandlerError::data(wire)`. The shape each mode takes:

| Declared | `WireVersion` | Error codes | `error.data` |
|---|---|---|---|
| absent, empty, `0.3` | `Legacy` | exactly as before | exactly as before |
| `1.0` | `V1` | `TaskNotFound` -32001; `TaskAlreadyCompleted` -32040; every other MUR code unchanged | array: a `google.rpc.ErrorInfo`, then any MUR payload |
| anything else | none | -32009 VersionNotSupportedError | array with one `ErrorInfo` |

`ErrorInfo.domain` is `a2a-protocol.org` for the errors the A2A spec defines and `mur.run` for
MUR's own. Both are chosen here, not by the spec, and are still open to change.

Not covered yet:

- `refuse()` in `mur-agent-runtime/src/transport/unix_socket.rs` answers before dispatch and always uses the legacy code.
- `serve.rs` (TCP) parses the version a second time for its dispatch-failure branch.
- `HandlerError::TaskCancelled` was removed: nothing ever constructed it, and its -32002 now
  belongs to TaskNotCancelableError, which v1 `tasks/cancel` now produces.
- Server-initiated frames (`message/delta`, `turn/heartbeat`) keep their current shape for every
  caller.

## 3. Transports

An agent enables any subset of the following. The card's `endpoints` array lists the ones
that are live.

| Transport id | Framing | Authentication | Reachability |
|---|---|---|---|
| `unix-socket` | Newline-delimited JSON-RPC 2.0, max 16 MiB per line | OS peer credentials (`SO_PEERCRED`) | `local` |
| `stdio` | Newline-delimited JSON-RPC 2.0, max 16 MiB per line | Parent process | `local` |
| `tcp+noise` | `Noise_XK_25519_ChaChaPoly_BLAKE2s` handshake, then 4-byte big-endian length prefix + payload, max 16 MiB per frame | Noise static keys (see 3.1) | `lan` |

Server-to-client notifications (for example `message/delta`, `task/progress`,
`turn/heartbeat`) are JSON-RPC notifications (no `id`) written on the same connection.

A separate HTTP webhook receiver (`POST /agents/<slug>/webhook`, HMAC-signed with
`X-Mur-Signature`) exists for inbound platform events. It is **not** an A2A transport and
does not carry JSON-RPC.

### 3.1 Noise XK

- The responder's static key is its X25519 secret, derived from its Ed25519 identity key.
- The initiator MUST know the responder's static public key before dialing. It obtains it
  from the responder's card (`pubkey`, converted to X25519).
- Each Noise transport message carries one JSON-RPC payload in the length-prefixed frame
  described above.
- A `1.0` caller may receive several frames per request before the response: stream events
  on a v1 stream (which carries no notification), `turn/heartbeat` and HITL notifications on
  `message/send`; they arrive in the order they were sent. A legacy
  caller gets exactly one frame per request, its response.
- A turn a Noise peer starts runs with `can_approve: false`: the peer cannot hold this
  machine's approval token, so the owner answers its approvals. The peer is named
  `noise:<trusted_peers name>` and may follow (`tasks/get`, `SubscribeToTask`) only the
  tasks it submitted.

## 4. Identity and authorization

- Every agent has an Ed25519 identity. The card publishes `pubkey`, `algorithm` and
  `key_version`.
- Peers are **pinned**: an agent accepts calls only from peers whose public key is listed
  in its own trusted-peer set. There is no certificate authority and no `securitySchemes`
  negotiation.
- Transport authentication does not by itself authorize a caller. Bridges and other
  non-local senders wrap each request in a `SignedEnvelope`:

```text
SignedEnvelope {
  payload: bytes                 // canonical-JSON JSON-RPC request
  sig: bytes                     // 64-byte Ed25519 signature over payload
  key_version: u32
  bridge_pubkey_multibase: string
}
```

  Verification runs regardless of transport and rejects any sender whose key is not pinned.

### 4.1 Key rotation

During a rotation grace window the card additionally carries:

| Field | Meaning |
|---|---|
| `previous_pubkey` | The key being retired. |
| `previous_key_version` | Its version. |
| `grace_expires_at` | RFC 3339 timestamp. |

These fields are present only while `grace_expires_at` is in the future. A peer that fails a
handshake against `pubkey` MAY retry against `previous_pubkey` until that time.

## 5. Agent Card

The card is obtained by calling the JSON-RPC method `agent/card` (no params) over any
enabled transport. MUR does **not** serve `/.well-known/agent-card.json`.

Fields:

| Field | Notes |
|---|---|
| `protocolVersion`, `proto_version` | See section 2. |
| `name`, `id`, `displayName`, `version`, `description` | Identity and presentation. `name` is the lowercase slug. |
| `pubkey`, `algorithm`, `key_version` | See section 4. |
| `capabilities` | Free-form capability list from the agent profile. |
| `transports` | Array of transport ids. |
| `endpoints` | Array of `{transport, url, reachability}`. `url` is `tcp://host:port`, `unix://path` or `pipe://self`. |
| `deployment` | `{type, region, environment}`. |
| `persona` | `{category, traits}`. |
| `skills` | Array of `{id}`. |
| `installed_skills` | Array of `{name, version, publisher, description, category, tags, triggers, abstract, transfer_chain}`. |
| `entitlements` | The agent's sandbox entitlements. |

> TODO before publishing: replace this table with a full example captured from a real
> `mur agent card <name>` run. Do not hand-write the example.

## 6. Methods

### 6.1 Core methods (names shared with A2A v0.3)

| Method | Params | Result |
|---|---|---|
| `agent/card` | none | Card (section 5). |
| `message/send` | `{message, context?, limits?, needs?, session_id?}` | Task result. Streams `message/delta` notifications while generating. A `1.0` caller may send a v1 `Message` (any part kind: `text`, `raw`, `url`, `data`) and gets `{"task": Task}`, the full v1 `Task` (see `tasks/get`). |
| `SendStreamingMessage` | same as `message/send`; `message` may be a v1 `Message` (`ROLE_USER`, parts without `kind`) | Only for a caller that declares `a2a_version: "1.0"`, on the unix socket, stdio or Noise TCP; any other transport refuses it. Every stream event is one frame holding a JSON-RPC response with the request `id` and a `StreamResponse` `result`: first `task` (`WORKING`), then `artifactUpdate`s (artifact `<taskId>-reply`, reasoning in `<taskId>-thinking` with `metadata["mur.thinking"]`), an empty `lastChunk` per artifact, and last the method response itself, a `statusUpdate` with the terminal state and `metadata.usage`. A v1 stream carries no JSON-RPC notification, because an official v1 client fails the stream on one: `message/delta`, `turn/heartbeat` and the `step/*` frames are not sent. An approval wait streams a `statusUpdate` with `TASK_STATE_INPUT_REQUIRED`, then a second `INPUT_REQUIRED` `statusUpdate` whose `metadata["mur.notification"]` is `{method, params}` of the `tool/approval_needed` (or `tool/approval_extended`) prompt, and one with `TASK_STATE_WORKING` when the wait ends. Gated at proto `9`. |
| `SubscribeToTask` | `{id}` | Follows a running task from a second connection. Same rules and frame shape as `SendStreamingMessage`: `1.0` callers on the unix socket, stdio or Noise TCP; first `task` in its current state, then live `artifactUpdate`s and approval `statusUpdate`s, an empty `lastChunk` per artifact this stream opened, and last the terminal `statusUpdate`. Nothing before the subscription is replayed, so an artifact first seen mid-reply starts with `append: false`. A task that has ended is refused with `UnsupportedOperationError` (`-32004`); an unknown or evicted one is `TaskNotFoundError`. Allowed for the owner and for the peer that submitted the task. A subscriber more than 1024 events behind is dropped with `ServerBusy` rather than stalling the turn and should subscribe again. Gated at proto `9`. |
| `tasks/get` | `{id}`; `1.0` also `historyLength?` | Legacy: `{id, state, ...}`. `1.0`: the full v1 `Task`: `id`, `contextId`, `status`, `history` (the turn's messages, v1 `Message`s), `artifacts` (the reply as artifact `<id>-reply`, and each file the turn wrote as a `file://` `url` part), and `metadata` (`usage` once the turn has ended, `mur.error` for a failed one). History and artifacts are held in memory like the registry: at most 1,024 tasks, lost on restart. |
| `tasks/cancel` | `{id}` | Legacy: `{id, state: "cancelled"}`, and any failure is `TaskNotFound`. `1.0`: the full v1 `Task` in `TASK_STATE_CANCELED`; an unknown task is `TaskNotFoundError` (-32001), an ended one or one with no live generation `TaskNotCancelableError` (-32002). |
| `tasks/list` | legacy: ignored; `1.0`: `{contextId?, status?, pageSize?, pageToken?, statusTimestampAfter?, historyLength?, includeArtifacts?}` | Legacy callers get `[]`. A caller that declares `1.0` gets `{tasks, nextPageToken, pageSize, totalSize}`, newest first; each task is the full v1 `Task` (see `tasks/get`), with `artifacts` only when `includeArtifacts` is true. The list is the in-memory task registry: at most 1,024 tasks, lost on restart, so `totalSize` counts only what this process still holds. |

`message.role` is `user`, `agent` or `system`. `message.parts[]` items are tagged with `kind`:
`text` (`{text}`) or `data` (`{mimeType, data}`).

Task states: `submitted`, `working`, `completed`, `failed`, `cancelled`. MUR has no
`input-required`, `rejected`, `auth-required` or `unknown` state; a human approval is a
separate HITL request (section 6.2), not a task state.

### 6.2 MUR extension methods

These have no A2A counterpart. Clients that only need the core surface can ignore them.

| Method | Purpose |
|---|---|
| `channel/delegate` | Hand work to an agent through a signed channel. |
| `tools/list`, `tools/call` | Inspect and invoke the agent's tools. |
| `turn/steer` | Inject a user message into a running turn. |
| `skills/get` | Fetch an installed skill. |
| `tool/hitl_respond` | Answer a pending human-in-the-loop approval. |
| `shim/hello` | MCP shim handshake. |
| `model/set`, `effort/set` | Per-session model and effort overrides. |
| `memory/reload` | Reload agent memory. |
| `secret/set`, `secret/delete` | Manage agent secrets (owner-only). |

Notifications: `message/delta`, `task/progress`, `turn/heartbeat`, `tool/approval_needed`.

### 6.3 Errors

Errors use the JSON-RPC error object. Standard codes (-32700, -32600, -32602, -32603) apply.
MUR-specific codes:

| Code (legacy / v0.3 caller) | Code (`a2a_version` 1.0) | Meaning |
|---|---|---|
| -32000 | -32001 | Task not found |
| -32001 | -32040 | Task already completed |
| -32009 | -32009 | Unsupported `a2a_version` |
| -32010 | -32010 | Unsupported capability |
| -32011 | -32011 | Communication denied (peer not permitted) |
| -32012 / -32013 | -32012 / -32013 | Approval expired / refused |
| -32020 .. -32026 | -32020 .. -32026 | Channel and conversation errors |
| -32030 | -32030 | Server busy |
| -32031 | -32031 | Task id in use (the request named the `task_id` of a turn that has not finished) |
| (not sent) | -32002 | Task not cancelable (v1 `tasks/cancel`) |

> Note: A2A v0.3 and v1.0.1 both assign -32001 to "task not found". A request without
> `a2a_version` (or with `0.3`) keeps MUR's legacy codes, so existing callers see no change.
> A request carrying `a2a_version: "1.0"` gets -32001 for task not found, and the MUR-only
> "already completed" moves to -32040 so it cannot be read as an A2A error. The v1.0.1
> -32002 "task not cancelable" is produced by v1 `tasks/cancel` only; the old "task
> cancelled" code was never emitted and has been removed.

## 7. Security considerations

- The Unix socket and stdio transports provide no peer authentication beyond the OS;
  authorization comes from the pinned-peer check and `SignedEnvelope` verification.
- Noise XK authenticates the responder to the initiator and proves the initiator holds a
  static key. It does not prove the initiator is allowed to act in any particular role.
- Frames above 16 MiB are rejected before allocation.

## 8. Differences from A2A v1.0.x

Comparison column source: the specification markdown and the protobuf definition in the
`a2aproject/A2A` repository at tag `v1.0.1` (released 2026-05-28). The official site was
unreachable from the authoring environment, so nothing here was cross-checked against it. The
`v1.1.0-rc` tag was not read.

| Area | A2A v1.0.x | MUR today | Work to align |
|---|---|---|---|
| Method names | SendMessage, GetTask, ListTasks, CancelTask, SubscribeToTask, GetExtendedAgentCard | `message/send`, `tasks/get`, `tasks/list`, `tasks/cancel`, `agent/card` | Add the v1.0 names as aliases in the dispatch table and keep the old names for one release. **An alias is not just a second `register` call**, because four things key on the method string: (1) `OWNER_METHODS` (`mur-common/src/owner_call/mod.rs:55`) lists `tasks/get`, `tasks/list`, `tasks/cancel`; `Dispatcher::dispatch` runs `gate_owner` only when `methods.contains_key` and `is_owner_method(method)` matches the literal, so a v1.0 name registered without being added to that list is served to any peer with no owner proof. (2) `SUBMIT_METHODS` and `SUBMITTER_METHODS` (`mur-agent-runtime/src/protocol/task_submitters.rs:23` and `:26`) decide task-id claiming and the peer-submitter exemption; the v1.0 send name missing from `SUBMIT_METHODS` skips the claim. (3) `method_min_proto` (`mur-common/src/build.rs:46`) gates by name, and a new name is a new method, so a runtime below the bumping proto must not be dialed with it; `A2A_PROTO_VERSION` is `8` today and the profile says it bumps when a method is added. (4) The owner proof is minted over the method string (`mint(&token, agent, method, params)`), so a proof minted for `tasks/get` does not verify under the v1.0 name. Safest shape: canonicalise the name once at the top of `dispatch`, before every check, so each table sees one name. Callers should switch to the new names only after the proto bump is advertised, and the alias is removed only once in-repo senders (`late_usage.rs`, `stop.rs`, `mur-core/src/cmd/fleet/plan.rs`, `mur-core/src/cmd/fleet/review/watchdog.rs`, `comm.rs`, `relay_client.rs`, `mobile_server.rs`) and the prebuilt mobile SDK have moved. |
| Card structure | `supportedInterfaces[]` with `url`, `protocolBinding`, `protocolVersion` | Top-level `protocolVersion`, `endpoints[]`, `transports[]` | Emit `supportedInterfaces`; map each MUR transport to a custom binding |
| Card fields | `AgentCard` (`a2a.proto:361`) requires `name`, `description`, `supported_interfaces`, `version`, `capabilities`, `default_input_modes`, `default_output_modes`, `skills`. `capabilities` is an object `{streaming, push_notifications, extensions, extended_agent_card}`. the v1.0 skill message requires `id`, `name`, `description`, `tags`. Optional: `provider`, `documentation_url`, `security_schemes`, `security_requirements`, `signatures` (JWS: `protected`, `signature`, `header`), `icon_url` | `capabilities` is a flat string array (`["a2a.message.send", "a2a.tasks"]`), the same key with a different type. `skills` is `[{id}]` only (no `name`, `description`, `tags`). No `default_input_modes`, `default_output_modes`, `provider`, `security_*`, `signatures` or `icon_url`. MUR-only fields: `protocolVersion`, `proto_version`, `id`, `pubkey`, `algorithm`, `key_version`, `displayName`, `transports`, `endpoints`, `deployment`, `persona`, `installed_skills`, `entitlements`, and during rotation `previous_pubkey`, `previous_key_version`, `grace_expires_at` | Version-gate the card like the error codes: a 1.0 caller gets `capabilities` as an object and `skills` with `name`, `description`, `tags` filled from the installed skill. The string capability list moves to a MUR-named field. Choose `default_*_modes` (likely `text/plain`). MUR extras stay as custom fields; check whether `entitlements` should be on a card at all |
| Card discovery | HTTP(S) well-known card plus extended card | JSON-RPC `agent/card` only; no extended card | Add GetExtendedAgentCard; decide whether an HTTP surface is in scope |
| Version negotiation | `Major.Minor` in the `A2A-Version` HTTP header; empty means `0.3`; unsupported returns VersionNotSupportedError (-32009) | None; MUR transports carry no HTTP headers | Carry `a2a_version` on the JSON-RPC request envelope (section 2.2); one carrier for every transport |
| Error codes | A2A errors occupy -32001 to -32009 (TaskNotFoundError -32001, TaskNotCancelableError -32002); `error.data` is an array of objects with `@type`, preferably `google.rpc.ErrorInfo` | Task not found is -32000; -32001 means "already completed" and -32002 "cancelled" (collide with A2A); MUR codes -32010 to -32030 sit inside the spec's `-32001..-32099` range; `data` is a single object, mostly absent | Version-gated remap: a caller that declares no version is treated as `0.3` and keeps today's codes; a caller that declares `1.0` gets `TaskNotFound` as -32001 and "not cancelable" as -32002. The two colliding MUR codes (-32001 already completed, -32002 cancelled) move to extension codes for 1.0 callers. `data` becomes an array of `google.rpc.ErrorInfo` objects for 1.0 callers. A single code cannot be an alias, so there is no alias period for errors |
| Task states | `TASK_STATE_*` enumeration: `UNSPECIFIED, SUBMITTED, WORKING, COMPLETED, FAILED, CANCELED, INPUT_REQUIRED, REJECTED, AUTH_REQUIRED` | 5 lowercase states, spelled `Cancelled`; HITL approval is a separate mechanism | Map HITL parking to `INPUT_REQUIRED`; add `REJECTED`; rename to the `TASK_STATE_*` wire form |
| ListTasks | the v1.0 list request has `tenant`, `context_id`, `status`, `page_size`, `page_token`, `history_length`, `status_timestamp_after`, `include_artifacts`. the response is an object: `tasks`, `next_page_token`, `page_size`, `total_size` (all required) | Legacy `tasks/list` still returns `[]`; a `1.0` caller gets the v1 response from the in-memory registry (`mur-agent-runtime/src/protocol/methods/tasks_list.rs`). `pageToken` names the last task of the previous page, so eviction does not shift it. `tenant` is not read; `historyLength` trims each task's history and `includeArtifacts` adds its artifacts | Done for a first release. Persisting the registry across restarts is a separate item |
| Streaming | A stream is a sequence of stream-response messages, each a `oneof` of `task`, `message`, `status_update` (`task_id`, `context_id`, `status`, `metadata`) or `artifact_update` (`task_id`, `context_id`, `artifact`, `append`, `last_chunk`, `metadata`); started by SendStreamingMessage or SubscribeToTask | Unsolicited JSON-RPC notifications: `message/delta` with `{task_id, context_id?, text, thinking}` (`message_send.rs:366`; `context_id` is absent on the live-warning frame in `mur-agent-runtime/src/task_runner/step.rs:448`), and `turn/heartbeat` with `{task_id, at}` (`mur-agent-runtime/src/protocol/heartbeat.rs`). No status-update frame in the code I read | `SendStreamingMessage` is done for `1.0` callers on the unix socket, stdio and Noise TCP (see the method table): deltas map to `artifactUpdate`, `thinking` goes in artifact `metadata`, events are JSON-RPC responses carrying the request `id`. A v1 stream carries no notification: `a2a-sdk` 1.4.1 (`JsonRpcTransport.send_message_streaming`) raises `Invalid JSON-RPC response: it has neither 'result' nor 'error'` on the first one and ends the stream, so `turn/heartbeat` is not sent on it and approval prompts are folded into a `statusUpdate` (`metadata["mur.notification"]`). An HTTP binding, if added, would send keepalive as an SSE comment line, which the SDK skips. A parked approval streams a `statusUpdate` with `TASK_STATE_INPUT_REQUIRED`, and another with `TASK_STATE_WORKING` when the wait ends. A task the dispatch preflight refuses still opens with its `task` event (state `TASK_STATE_FAILED`) before the terminal `statusUpdate`. `SubscribeToTask` is done the same way (see the method table). On Noise TCP each session has its own frame sink, a peer's turns run with `can_approve: false`, and the peer follows only tasks it submitted as `noise:<trusted_peers name>` (section 3.1) |
| Push notifications | Defined | Not implemented | Out of scope for the first alignment |
| Auth | Declared in the card | Pinned Ed25519 peers, Noise XK, `SignedEnvelope` | Document as a custom-binding security model |
| Message and Task data model | Message: `message_id, context_id, task_id, role, parts, metadata, extensions, reference_task_ids`. Task: `id, context_id, status, artifacts, history, metadata` | `Message` has `role` (a string) and `parts` only. `Task` has `id`, a flat `state`, `messages`, `createdAt`, `completedAt`, `error`, `usage`, `artifacts` | Add `message_id`, `context_id`, `task_id`, `metadata`, `extensions`, `reference_task_ids` to `Message`; make `role` an enum. Move `state` into a `status` object with `message` and `timestamp`; rename `messages` to `history`. Keep `usage`, `createdAt`, `completedAt` as extension metadata. `AgentCard`, streaming event shapes, push notifications and list-tasks pagination are compared in the alignment design, not here. `Part` is compared in its own row |
| Artifact | `Artifact`: `artifact_id`, `name`, `description`, `parts`, `metadata`, `extensions`; content travels in `parts` | `ArtifactInfo`: `path`, `mimeType`, `sha256`, `size_bytes`; a reference to a file on the agent's local disk | Different concept, not a rename. An absolute local path must not be exposed as a 1.0 `Artifact`: inline the bytes as a `raw` part, or serve a `url` part from a binding that has HTTP. Keep `sha256` and `size_bytes` as part metadata |
| Part | `Part` (`a2a.proto:224`) has no `kind` discriminator: a `oneof content` of `text`, `raw` (bytes, base64 in JSON), `url` or `data`, with `filename`, `media_type` (`mediaType` in JSON) and `metadata` at the top level of every part | `MessagePart` is `kind`-tagged: `text`, `data`, and `file` (mur-run/mur#2848) with a nested `file` object carrying `name`, `mimeType`, `bytes` or `uri` | Done for `1.0` callers (`mur-agent-runtime/src/protocol/v1_parts.rs`): every inbound v1 part kind is folded into the legacy enum (`text` as `text`; an `image/<subtype>` `raw`, matched without case and ignoring `;` parameters, as `data` with `{base64, filename?, metadata?}`, the shape the runtime renders; any other `raw` as `file` with `bytes`; a `url` as `file` with `uri`; a `data` as `data`), and every outbound part a `1.0` caller sees (task `history`, `artifacts`) is the v1 part it came from. A part with no content field or more than one is refused, not guessed at; a `mediaType` or `filename` that is not a string, or `metadata` that is not an object, is dropped. Outbound, a `data` part goes out as v1 `data` unless it is exactly the image shape (string `base64`, optional string `filename`, optional object `metadata`, nothing else), so JSON that happens to hold `url` or `raw` keys is never read as a file. Not lossless: an image media type comes back with its `type/subtype` lowercased (parameters keep their case), `mediaType`/`filename`/`metadata` on a `text` part are dropped, `filename`/`metadata` beside a `data` part's `data` are dropped, and a `data` part with no `mediaType` comes back as `application/json`. Legacy callers read and write the old shape unchanged |
| Transport binding | The JSON-RPC binding runs over HTTP(S), with SSE for streaming (spec 9.1) | Newline-framed JSON-RPC over unix socket, stdio and Noise XK TCP; one non-A2A webhook route | MUR stays a custom binding even after renaming methods; decide separately whether to add HTTP |

Conformance to the custom-binding requirements (section 1) is blocked on the first four
rows and on the data-model rows (Message, Task, Part, Artifact).

## 9. Conformance

There is no conformance suite yet. Until one exists, an implementation is "MUR-profile
compatible" only if it passes the card, `message/send`, `tasks/get` and `tasks/cancel`
cases in `mur-agent-runtime/tests/` against a live agent.

## 10. Open items before publishing

- [ ] Replace the card table with captured `mur agent card` output.
- [ ] Verify the v1.0.x comparison column against the official site (read from the GitHub `v1.0.1` copy only).
- [x] Compare Message / Artifact / Task / Part against v1.0 (section 8).
- [x] Compare `AgentCard`, streaming event shapes and list-tasks pagination against v1.0 (section 8).
- [ ] Check whether an official conformance suite exists.
- [ ] Confirm which extension methods are stable enough to document as public.
- [x] Decide whether `tasks/list` ships as empty or is hidden from the card: legacy stays `[]`, `1.0` gets the real list.
- [ ] Decide the canonical-name rule for aliases (one rewrite at the top of `dispatch`, or per-table entries), then add the 1.0 names to `OWNER_METHODS`, `SUBMIT_METHODS`, `SUBMITTER_METHODS` and `method_min_proto` in the same change as the first alias.
- [x] Implement the `a2a_version` carrier (section 2.2) and the version-gated error codes.
- [ ] Check how the Swift/Kotlin/Python SDKs build the request envelope, and fix `late_usage.rs` (typed check on the decoded code, accept both) before `mur-core` declares `1.0`.
- [ ] Add `a2a_version` to `mur agent dial` and `mur agent send` so a caller can opt in; nothing in this repo declares a version yet.
- [ ] Run `mur verify --file docs/architecture/a2a-profile.md`.
- [x] Run an official v1 SDK client against `SendStreamingMessage` frames. It does not ignore notifications (a2a-sdk 1.4.1 fails the stream), so v1 streams carry none.
