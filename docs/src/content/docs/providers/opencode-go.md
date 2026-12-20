---
title: OpenCode Go
description: Configure an OpenCode Go API key, account usage, model routing, streaming, tools, and provider overrides.
---

OpenCode Go uses the inference API at
`https://opencode.ai/inference/go/openai/v1`. Its live catalog spans
OpenAI-compatible chat completions, Anthropic-compatible messages, Google
Gemini, and OpenAI Responses; the proxy selects the wire protocol from each
model's `recommended_api` metadata.

## Account and authentication

Subscribe to OpenCode Go, copy your API key, and store it once (each
character shows as `*`, nothing lands in shell history):

```sh
cc-proxy login opencode
```

The key lands in `opencode.apiKey` in config.json. Alternatives, in
precedence order: `CCP_OPENCODE_API_KEY`, `OPENCODE_API_KEY`, then the
config key. When none of ours is set, the proxy falls back to
`OPENCODE_API_KEY` in Claude Code's `~/.claude/settings.json`, so a key
already pasted there keeps working. The proxy does not implement an
OpenCode login flow.

To see the current percentage used and reset time for each account limit, run:

```sh
cc-proxy usage opencode
cc-proxy usage opencode --json
```

This fetches OpenCode Go's rolling five-hour, weekly, and monthly windows. The
upstream `/usage` endpoint is implemented by OpenCode but is not yet listed in
its public API table, so its response format may evolve. The JSON form keeps
OpenCode Go's reply, extra fields included, under the `opencode` key.

The proxy also exposes the same limits in the standard Claude Code Router
account format. In Claude Code Router, enable **Fetch usage** for the proxy
provider and select **Standard usage endpoint**. The dashboard will discover
`/.well-known/ccr/account`; `/v1/account/limits` is available as a compatible
alias. These routes use the proxy's configured OpenCode key and ignore the
incoming placeholder key. Successful upstream results are cached for 60 seconds;
an expired refresh failure is returned rather than silently serving stale data.

## Models

The proxy keeps no built-in OpenCode model list. It fetches the live catalog
with `cc-proxy models refresh opencode` and saves each chat model's wire
protocol alongside it. The proxy also refreshes the list in the background.
Run `cc-proxy models list` to see the saved models.

Every listed model works with its provider-qualified ID:

```sh
ANTHROPIC_MODEL=opencode-go/<model-id> \
  claude --model opencode-go/<model-id>
```

Bare IDs also work when they do not belong to another provider. IDs that
another provider already owns, such as Codex's `gpt-*` or Kimi's `kimi-*`,
need the `opencode-go/` prefix to reach OpenCode Go.

Any other `opencode-go/<model-id>` is forwarded to OpenCode Go even before a
refresh, using the wire protocol inferred from the model family (minimax,
qwen, and claude use messages; grok, gpt, muse-spark, muse-ember, and subq use
responses; gemini uses Google; everything else uses chat completions). After a
refresh, the catalog metadata is authoritative. IDs OpenCode Go does not serve
fail with its own upstream error.

## Tools and streaming

Claude function definitions, tool choices, tool calls, and tool results are
translated for chat-completions models. Tool-call argument fragments are
streamed incrementally and reassembled into Anthropic `tool_use` blocks.
Upstream tool behavior remains model-dependent.

Models served through the Anthropic-compatible endpoint retain their native
messages stream. Responses-backed models are translated to the same Anthropic
event stream as other providers. The proxy handles `/v1/messages/count_tokens`
locally and does not send that request to OpenCode Go.

## Configuration

- `CCP_OPENCODE_API_KEY`, `OPENCODE_API_KEY`, or `opencode.apiKey` supplies the key.
- `CCP_OPENCODE_BASE_URL` or `opencode.baseUrl` changes the API base URL. A
  saved legacy `/zen/go/...` address is upgraded to the v2 inference root;
  custom addresses are kept.

OpenCode Go adds and removes model IDs over time. Unknown `opencode-go/`
IDs are forwarded upstream instead of being rejected locally, so a catalog
change on their side never breaks routing here. Access, usage-limit, and
unknown-model errors are surfaced from OpenCode Go.

Run `cc-proxy models refresh opencode` to update the saved catalog from the
live `/models` endpoint.
