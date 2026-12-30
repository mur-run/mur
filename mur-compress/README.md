# mur-compress

Reversible, content-aware token compression for MUR. Shrinks the bulk machine
text an LLM reads — search dumps, build logs, git diffs, large JSON — and offloads
the original to a local store keyed by hash.

> Design inspiration: [headroom](https://github.com/chopratejas/headroom) (Apache-2.0).
> Clean-room reimplementation — no headroom source is copied.

## What it does

A two-stage pipeline (reformat → offload) with content-type routing
(search / log / diff / json / generic). A result is only kept if it actually pays
off (the worth-it gate), so compression never inflates output.

The lines that say how a command ended — failures, panics, compiler errors, test
summaries, `[exit code: N]` — stay in the compressed text (bounded; a note says
when some were left out). They are matched in the output, never by command name,
so this is a best-effort match on common formats. It does not cover rows dropped
when a large JSON array is collapsed: those are sampled, not searched for
failures. Plain text also keeps `protect_head_lines` / `protect_tail_lines`.

In a diff, every changed line is kept, including both sides of a merge
conflict. A gap marked `unchanged lines` holds only context counted from the hunk
headers; anything else left out is marked `lines omitted`.

## Manual use (MCP tools)

- `mur_compress(content, query?)` → `{ compressed, hash, … }`
- `mur_retrieve(hash, query?)` → full original, or BM25-filtered items when `query` is given
- `mur_compress_stats()` → cumulative tokens/cost saved

CLI equivalents: `mur compress [file] [--query q]`, `mur retrieve <hash> [--query q]`.

## Automatic use (`auto:`)

MUR auto-compresses large outputs on two LLM-facing surfaces — MCP tool results
(`mur-mcp-server`) and agent-runtime tool outputs (`mur-agent-runtime`) — gated by
`~/.mur/compress.yaml`:

```yaml
auto:
  enabled: true        # master switch
  min_tokens: 10000    # outputs smaller than this are left whole (floor: 500)
  mcp: true            # MCP tool outputs
  agent_runtime: true  # agent post_tool_use outputs
  claude_hook: true    # Claude Code PostToolUse hook stdout replacement
  exempt_tools: []     # exact tool names never compressed, on all three surfaces
```

For agent-runtime outputs the gate drops to 10% of the model's context window when
that is smaller than `min_tokens`. The window comes from `context_window` in
`~/.mur/models.yaml`; a local model without one (a local `provider` or `vendor`, or
`billing: local`) is assumed to have 32k. It is read when the agent starts.

`exempt_tools` matches the full name the surface sees: `fetch` does not exempt
`mcp__research-gateway__fetch`. To exempt one server's tool in one agent, list it
on that `mcp_servers` entry in the agent's `profile.yaml`; the next tool call
picks it up without a restart:

```yaml
mcp_servers:
  - name: research-gateway
    command: mur-research-gateway
    compress_exempt_tools: [fetch]
```

When fired, the bulky part of the result becomes `{ compressed:true, content, hash, note }`;
the `note` tells the reader how to `mur_retrieve` the original. An agent runtime
offloads only when a retrieval route runs without approval: an `ask` rule on every
route means the output is delivered in full. The compressor only
collapses a *top-level* array, so for object results MUR compresses the largest
array-valued field and leaves scalar fields intact. See the `mur-compress` skill
for the agent-facing guide.
