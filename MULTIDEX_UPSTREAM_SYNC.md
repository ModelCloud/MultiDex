# MultiDex upstream sync

This repository follows `openai/codex` main. Keep upstream implementations in
place when merging; carry MultiDex behavior as small, provider-specific changes.

Compatibility points to preserve:

- Official OpenAI models use their official provider. `DS v4.1 Flash 1214` uses
  the configured `multidex` provider, including after a model switch or resume.
- DeepSeek v4.1 Flash routes default to a 524,288-token context window and
  compact 4,196 tokens below their prompt ceiling. Local alone uses its live
  capability snapshot and defaults to a 491,520-token prompt ceiling. Hosted
  routes can run independently when Local is offline or advertises a smaller
  window. A smaller destination model can require pre-turn compaction.
- Mid-turn MultiDex steer cancels only the active local stream and retains the
  turn. Upstream Responses Lite interruption still drains its response.
- A dropped response stream cancels its upstream request. Keep this behavior
  when upstream changes response stream ownership.
- Upstream Guardian context overflow recovery remains available alongside
  MultiDex context overflow recovery.
- Provider `request_compression` overrides the upstream OpenAI-only request
  compression gate in `responses_request_compression`. Unset, OpenAI keeps the
  upstream gate, MultiDex providers negotiate
  (`core/src/request_compression.rs`), and other providers stay plain.
- Provider transports use the OpenAI Responses API whenever the provider
  exposes `/responses`. The Chat Completions adapter is reserved for providers
  that do not expose Responses (currently Lithos); provider-specific reasoning
  quirks do not override the wire choice.
- Provider `inherits_tools_on_continuation` (`auto` by default) omits `tools`
  from HTTP continuations only when the wire tool hash matches the continued
  request and, for `auto`, the continued response advertised
  `responses.tools-inheritance/1` (`core/src/endpoint_capabilities.rs`). Any
  failure clears the hash. The tools echoed by `response.completed` are
  captured in `codex-api/src/sse/responses.rs` (`ResponsesOptions::completed_tools`)
  and a mismatch disables omission for the endpoint.

After merging upstream, inspect these paths first:

- `codex-rs/model-provider-info/` and `codex-rs/models-manager/` for provider
  routing, catalog metadata, and context limits.
- `codex-rs/core/src/session/turn.rs` and `codex-rs/core/src/client.rs` for
  stream cancellation, model switching, and compaction.
- `codex-rs/codex-api/src/common.rs` for response stream ownership.

Use upstream conflict hunks for unrelated features. Compile the CLI, app
server, core, and TUI, then run the focused MultiDex model, provider switch,
stream interruption, and compaction tests before publishing a sync.

## Sync 2026-12-12 (upstream GPT-6.3 catalog)

- Workspace version is now `0.177.0`, the client version the upstream catalog
  advertises for `gpt-6.3-astra`. Bundled `models.json` comes from upstream and
  includes 6.3 alongside the 6.2/6.1 families.
- MultiDex's own TUI prompt-suggestion feature (never upstream:
  `tui/src/prompt_suggestions.rs`, `app/prompt_suggestions.rs`,
  `chatwidget/prompt_suggestions.rs`, composer suggestion rows) was dropped in
  this sync because upstream restructured the composer and submission flow.
  Re-port it separately if the feature is wanted; it is not part of this sync.
- MultiDex still adds `MULTIDEX_SKIP_RESUME_GOAL_PROMPT` and the provider/variant
  model picker (`chatwidget/model_popups.rs`) on top of upstream.
- Capacity rejections (`server_is_overloaded`) stay unbounded in MultiDex:
  they retry at a fixed delay without consuming `stream_max_retries`, and
  upstream's `websocket_overload_retries_only_while_it_has_retry_after` test was
  dropped accordingly. MultiDex keeps `websocket_overload_retries_until_recovery`.
- Account-gated OpenAI trials (`ACCOUNT_GATED_OPENAI_MODELS`, currently
  `gpt-6.3-astra`) are never advertised from the bundled fallback. The bundled
  list is the shared picker's fallback, and an unentitled ChatGPT account fails
  every request with `The '<model>' model is not supported when using Codex
  with a ChatGPT account.` Those rows appear only when the account's fetched
  catalog lists them. `bundled_models_response` still contains them so
  `is_bundled_openai_model` keeps provider routing correct.
