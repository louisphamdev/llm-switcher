# Changelog — LLM Switcher

## Release 1.7.0 — 2026-12-29

- **The Windows service starts the gateway again when it dies.** The task had no equivalent of `KeepAlive` or `Restart=always`, so a dead gateway stayed down until the next logon and every client got `502 gateway unreachable: connect ECONNREFUSED`. Task Scheduler could not help, because `conhost --headless` exits with 0 whatever its child did. The task now runs `supervise.mjs`, which starts the gateway again after 1 s, or up to 10 s when it keeps dying. After a kill of the gateway the port answered again in 1.5 s.
- **The Windows service keeps a log.** The output of the gateway went to a console that nobody sees. It now goes to `proxy.log` with the exit code and the run time of each gateway that ended.
- **`switch service install` replaces a running gateway on Windows.** `schtasks /End` ends only conhost, so the old gateway kept the port and the new one exited. The install now frees the port first.
- **`switch doctor` finds a task without the supervisor.** Run `switch service install` again to fix it.
- **Idle compaction works on Windows from the first turns.** The background scan of 1.6.24 opens every cache record, and Windows does not rename a file over one that is open (`EPERM`). When a request met the scan, the gateway kept no record of the pause and forwarded the full history. The gateway now writes the record in place when the rename is refused.
- **The gateway and the interceptor can run as one Rust process.** Build the binary from `rust/`, put it at `bin/llm-switcher`, and run `switch service install`. One process then serves ports 3456 and 3457. Node starts only for an action of the dashboard, the CLI or an MCP client, and stops 30 s after the last one. Under a load of 24 parallel clients the Rust gateway ended at 54 MB of memory and the Node gateway at 358 MB. The npm package does not hold the binary, and without it nothing changes. See `docs/rust-port.md`.
- **Log entries carry the time as a number.** The dashboard and the MCP tools format it in the time zone of the reader.
- **A goal check that runs out of time answers.** When the decision model did not answer within the total time, the gateway made its verdict and then took the client for gone, so the client waited without an end. It now sends the verdict, and the verdict of the native evaluator stays in it.
- **An update moves every client to the new gateway.** A connection that waited for an answer during the handover stayed on the old process, and so did the next requests on it. The old process now closes a connection when its answer ends.
- **An update goes on when the client that asked for it leaves.** This is for the Rust gateway. It restarts only when the release brought a new `bin/llm-switcher`, because the other files are read on each action.
- **A tool schema whose definitions name each other no longer stops the gateway.** For a Gemini upstream the gateway writes each `$ref` out in place. Two definitions with several references to each other grew without a limit. A schema now stops at 200 levels and 20,000 nodes.
- **A log that nobody reads no longer stops the gateway.** The process ended with `EPIPE` when the reader of its output went away.
- **The model lists are saved on Windows while another process reads them.** The rename was refused with `EPERM`, and the list was lost for 10 minutes. The write now falls back to the file in place, as the idle compaction cache does.
- **The Rust gateway uses the company proxy too.** With `NODE_USE_ENV_PROXY=1` the Node gateway sends its upstream calls through `HTTP_PROXY` and `HTTPS_PROXY`, and the Rust gateway ignored them. Both now follow `NO_PROXY`, and a call to this machine never goes to the proxy: with the variable set, the Node gateway sent its own local probes there.
- **`switch off` tries again.** When the list of processes or the stop failed once, the command gave up and the gateway kept running. It now tries up to three times, each time with a new proof that the gateway is ours.
- **A Codex WebSocket message `null` no longer stops the Node gateway.** The gateway ignores the message.
- **An incomplete Bifrost answer ends its Codex turn.** The gateway did not take `response.incomplete` for the end of a turn, so Codex got a second, failed end after it and the log showed 502.
- **A client that sends `Connection: close` works through the Node interceptor.** The interceptor passed the header on to its pooled gateway connection, and later requests failed.
- **The Rust gateway accepts deeply nested JSON.** The limit was 127 levels and is now 2,000.
- **The Rust gateway deletes nothing through a linked cache directory.** When `idle-compact` was a link to another directory, it refused to read a record there but then deleted the file.

## Release 1.6.24 — 2026-12-24

- **Idle compaction no longer blocks the gateway.** Each request with a session id wrote its cache record and then read and parsed every record in `STATE_DIR/idle-compact` synchronously. With 14,000 records one request blocked the event loop for 0.6 s on Linux and 5 to 7 s on Windows, and the dashboard and MCP tools reported the gateway as unreachable. The scan now runs in the background with asynchronous reads, at most once in 10 minutes and never twice at a time. A request does 0 directory reads. With 14,000 records a request takes at most 10 ms, and the worst event-loop delay during the background scan is 45 ms.
- **The cache keeps at most 256 records again.** The README stated this limit, but the file cache of 1.6.x did not apply it. The scan removes the least recently seen records above the limit. Before it removes a record, it reads that record again, so a session that a request refreshed during the scan keeps its record.
- **A Claude Code session through Blindfold keeps one cache record.** When Claude Code talks to `api.anthropic.com`, the `x-anthropic-billing-header` line of its system prompt carries `cch`, `cc_prompt_id` and turn counters, and `cch` changes on every request. The cache key included that line, so each request made a new record and idle compaction never started. The key now ignores that line. Claude Code 2.1.357 through Blindfold: 2 requests of one session made 2 records before and 1 record after.

## Release 1.6.23 — 2026-12-09

- **The service no longer lets the OS throttle the gateway.** Under heavy CPU load the gateway on macOS stopped answering in time: upstream calls hit their timeouts and clients closed their connections, although the process never crashed. launchd throttles the CPU and I/O of a job with no `ProcessType`, and the plist set none. The plist now sets `ProcessType` to `Interactive`. The Windows task had the Task Scheduler default priority 7 (below-normal CPU, low I/O and memory priority); it now sets priority 4. A systemd unit was not throttled and is unchanged.
- **`switch doctor` finds a service from an older release.** It warns when the installed plist or task still runs the gateway at low priority. Run `switch service install` again to fix it.
- **A reinstall restarts the Codex interceptor.** The interceptor runs detached, so it outlived the old gateway and kept the old priority. `switch service install` now stops it first, and the new gateway starts it under the new service. If the install fails, the running gateway gets its interceptor back.
- **A Homebrew node survives `brew upgrade`.** The service recorded the versioned `Cellar` path of node, which an upgrade deletes. It now records the formula's `opt` link when that link resolves to the same binary.

## Release 1.6.22 — 2026-11-27

- **A safety stop is incomplete, never a completed answer.** Anthropic `refusal` and the other safety stop reasons now map to `content_filter`. Responses streams and non-stream answers carry `incomplete_details.reason: "content_filter"`, chat carries `finish_reason: "content_filter"`, and the Anthropic side carries `stop_reason: "refusal"`. A tool call with cut JSON is not emitted as `output_item.done`, so Codex cannot run it.
- **A forced hosted tool is refused instead of silently downgraded.** A `tool_choice` naming a hosted tool this gateway cannot forward (web search, file search, image generation, and so on) now gives a clear client error instead of becoming `auto`. Forwarded client tools — including `local_shell` in `allowed_tools` — and native Anthropic tool choice keep working.
- **An incomplete answer is never empty.** When every tool call is dropped by a truncation or safety stop and there is no text, the Responses builder emits an empty message item instead of `output: []`.

## Release 1.6.21 — 2026-10-22

- **The cause of `undeclared tool 'exec'`.** The catalog of llm-switcher sends Codex no code mode. A session that started on a code-mode model and then moved to a model of llm-switcher keeps its earlier `exec` calls in the history. The new requests declare `exec_command` and not `exec`.
- **The text for earlier `exec` calls keeps the chat contract.** Release 1.6.20 put the result of such a call in a user message between a tool call and its result. A strict upstream refuses that order with 400. The result now comes after the last tool result of its turn.
- **Call ids are local to their turn.** In 1.6.20, a later call that used the same id lost its result.
- **An assistant turn sent as parts keeps its text.** In 1.6.20, the text of such a turn was replaced by the note.
- **The result of an earlier call is marked as data.** The result goes out unchanged, between an opening line and a closing line. The tag in these lines comes from a key of the process, so the tool output cannot contain the closing line. The same text gives the same tag, so the prompt cache of the upstream stays valid.
- **A call with no arguments gives `{}`.** In 1.6.19 and 1.6.20, a call without arguments in a non-stream answer reached the client as an empty string.
- **A misspelt argument key is repaired for Codex.** The model sometimes calls `exec_command` with `command` instead of `cmd`. The proxy moves a key to the schema key that is its short form, or the reverse. This occurs only for a string value with exactly one fit. When two keys fit one schema key, neither moves. On the Codex stream, the proxy holds the arguments of every call and repairs them in the item that Codex runs. This needs zencore `c2fceb1` or later, which passes such a call through instead of stopping the answer.
- Codex 0.163 resumed the failing session three times through each release. Release 1.6.17 failed 18 of 18 requests with `undeclared tool 'exec'`. Release 1.6.21 with zencore `c2fceb1` failed 0 of 44, and all 43 `exec_command` calls reached Codex with `cmd`.

## Release 1.6.20 — 2026-10-22

- **Earlier calls to a tool the request does not declare stay as text.** Codex runs its shell through a freeform `exec` tool and keeps sending the calls it made, while a later request may declare only `exec_command`. The model read the history as its own vocabulary and answered `exec`, a tool the caller cannot run, and the upstream refused it as `undeclared tool 'exec'`. `irToChatBody` now writes such a call as `[earlier call to \`exec\`: ...]` with its result as a user message, and leaves every call to a declared tool as a real call, so a call and its result are never split. Through llm-switcher, intact and zencore with 6 to 22 earlier `exec` calls: 10 of 12 requests refused before, 0 of 12 after.

## Release 1.6.19 — 2026-10-22

- **A streamed tool call no longer starts with `{}`.** The first chunk of a streamed call names the tool and carries no arguments. `smartToolCalls` filled in `{}` there, and the pieces that followed were glued on, giving `{}{"cmd":...}`. Codex stored that item and sent it back as history on the next turn, and zencore refused it with `upstream arguments do not match schema of tool 'exec_command'`. The first turn worked, so the failure only showed from the second turn on. Through a Codex-shaped loop of several turns, 6 of 7 turns failed before and 0 of 10 after.

## Release 1.6.18 — 2026-10-22

- **DeepSeek and Kimi on a turn with no reasoning.** `hasNativeReasoning` now matches `deepseek` and `kimi` model ids. Codex sends a continue or compaction turn with no reasoning item, and the proxy took such a model for a non-thinking one. The tool-call turns then went out with no `reasoning_content`, and DeepSeek thinking mode answered 400 "reasoning_content must be passed back". A model that is not a thinking model still gets no field, and `thinkingMode: off` still sends none.
- **Tool names in the debug log.** With `debug: true`, the proxy now logs the names of the tools it declares upstream and the `tool_choice`, on both the HTTP and the WebSocket route. Before, the log held the first 300 to 500 characters of the body, which never reached `tools`. This is how to tell whether an upstream "undeclared tool" error comes from a missing declaration.

## Release 1.6.17 — 2026-10-13

- **Documents in a tool result.** A document with a text source, a content source or a URL goes to the model as its text or its URL. Before 1.6.17, it went as a bare `[document]` label. Only base64 data becomes a label, for example `[file: a.pdf]`.
- **The upstream idle limit.** `LLM_SWITCHER_UPSTREAM_IDLE_MS` must be a positive number. The proxy uses 300000 for any other value, and it writes a warning. A value above 2147483647 becomes 2147483647. Before 1.6.17, a negative, infinite or too large value ended every stream after 1 ms. The limit counts from the response headers. It applies to the body only, and an SSE comment line resets it.

## Release 1.6.16 — 2026-10-13

- **A silent upstream stream.** The proxy now ends an upstream stream that sends no byte for 5 minutes, with an error. Before, only the default limit of the Node HTTP client stopped it. Set `LLM_SWITCHER_UPSTREAM_IDLE_MS` to change the limit.
- **A test for a stream that ends with no finish reason.** A converted stream that ends cleanly without a finish reason gives an error, not a finished answer. A test now holds this behavior.

## Release 1.6.15 — 2026-10-13

- **A message inside a tool batch.** Codex can put a notice between two tool outputs of one parallel batch. The proxy now moves the notice after the batch. Before, the next real output was replaced with a placeholder.
- **Files and documents in a tool output.** An `input_file` in a Responses tool output and a `document` in an Anthropic `tool_result` now go to the model as their name. Before, the proxy wrote their base64 data into the text, which can use millions of tokens. The `input_image` parts of a Responses tool output now reach the model as images.
- **Two shims on `PATH`.** A shim now skips every LLM Switcher shim directory when it looks for the real binary. Before, two shims on `PATH` called each other with no end, and each call wrote a new CA bundle.

## Release 1.6.14 — 2026-10-12

- **System turn with an odd content shape.** On the translated route, a `system` turn whose `content` is not text and not a list is dropped. Before, the request failed with a `TypeError`.

## Release 1.6.13 — 2026-10-12

- **`switch on` with no profile.** `switch on` gives each tool the profile that it had before `switch off`. A tool that was off stays off. A tool that is on keeps its profile.
- **System turns on the translated route.** A `system` turn inside the `messages` of an Anthropic request now goes into the system prompt when the proxy translates the request.
- **System messages on the direct Anthropic route.** A folded `[system] ` text keeps its place between the turns around it. It never moves past an assistant turn. A system message with no text is dropped, and the healer note now says so. A system message after a final assistant prefill becomes the last user turn, so the request no longer ends on the prefill.
- **Gemini `_placeholder` in `anyOf`.** If one branch of an `anyOf` declares a real `_placeholder` property, the proxy keeps the key in the arguments.
- **Gemini `_placeholder` and tool names.** If two padded tools map back to one client tool name, the proxy removes nothing for that name.
- **Retry to another upstream format.** A request that the proxy builds again for another upstream format gets a new tool vocabulary and a new placeholder rule.
- **Reasoning before a compaction item.** In a Codex request, reasoning that waits for an assistant turn is dropped at a `compaction` item.
- **Model list cache time.** A cache entry with a time in the future is stale. It no longer stays fresh forever.
- **More token count forms.** A context overflow message with `128k`, `1m`, `131 072` (no-break space), `131'072` or `1,31,072` gives the full number to Claude Code. A decimal number after `limit` is not read as a token count. A plain `limit N` counts as the maximum only when `tokens` follows the number. A count of zero, or a count too large to be exact, is not read as a token count.
- **Output limit for every profile.** If a converted request finds no fresh model list for its profile, the proxy reads the list in the background. The request does not wait. The next request gets the limit. Each profile keeps its own limit, also on a shared base URL. The proxy reads `<baseURL>/models` with the API key of the profile, except for a profile with an `endpoints` override. That profile gets no output limit. The `/v1/models` list also does not send the key of that profile to `<baseURL>/models`.
- **Goal check when the evaluator call fails.** If the native evaluator call fails, the goal check does not let the goal through. A test now holds this behavior.
- **Test cleanup.** Every test file that makes a temp directory deletes it, also when a test fails. `npm test` deletes `node-compile-cache` only when npm made it for this run. A failed delete no longer changes the exit status of the tests.

## Release 1.6.12 — 2026-10-11

- **Reasoning from an aborted turn.** In a Codex request, reasoning that waits for an assistant turn is dropped at the next user message. Separate reasoning items are joined with a newline.
- **Token counts with separators.** A context overflow message with `131,072`, `131.072`, `131 072` or `131_072` gives the full number to Claude Code. A message without numbers keeps the plain form.
- **Context overflow over WebSocket.** A Codex turn on WebSocket fails with the code `context_length_exceeded`, the same as on HTTP.
- **Goal check and images.** The goal-check request to a chat upstream uses the same image retry as other requests.
- **Output limit cache.** The output limit comes only from the cache entry of the same profile, and only when the entry is less than one hour old. The cache key ignores the case of scheme and host and a trailing slash. A new model list is merged per model, so a list with only output limits keeps the cached windows. A cached output limit is kept only while the newest list still states it.
- **System messages on the direct Anthropic route.** A `system` message inside `messages` is no longer lost. Its text goes into the next user turn, or into the previous one if no user turn follows, with the prefix `[system] `.
- **Gemini `_placeholder` in tool calls.** If the model fills the `_placeholder` property that the proxy added, the proxy removes it from the arguments. This applies to stream and non-stream answers for every client format, Code Assist (agy) included, and only where the proxy added the property.
- **Test temp files.** The tests delete all their temp directories, also when a test fails. `npm test` deletes the `node-compile-cache` directory that npm made at the start of the run.
- **`replayReasoning` documentation.** The README files now say that `reasoning_content` goes out only on a request with thinking on.

## Release 1.6.11 — 2026-10-11

- **Output limit.** The proxy keeps the output limit of each model from the `/models` list of the profile (`max_output_tokens` or `top_provider.max_completion_tokens`) in `model-windows.json`. If the client asks for more tokens than this limit, the proxy sends the limit. This applies to `max_tokens`, `max_completion_tokens` and `maxOutputTokens`. If the limit is not known, the value does not change. The limit does not apply to the anthropic-to-anthropic passthrough (direct mode, outFormat `anthropic`, and the native goal-check request). These requests go to the upstream unchanged.
- **Images to a text-only chat model.** If a chat upstream refuses an image with HTTP 400, the proxy sends the request one more time. In that request, each image is the text `[image omitted: this model does not accept images]`. The retry happens in each request. The proxy remembers nothing between requests.
- **Test cleanup.** The browser tests and the gateway tests stop the gateway, the stand-in interceptor, an interceptor that the gateway started, and Chromium. They also delete their temp directories. This occurs also when a test fails or the test process gets `SIGTERM`, `SIGINT` or `SIGHUP`.

## Release 1.6.10 — 2026-10-11

- **`reasoning_content` replay.** On assistant tool-call turns, `auto` mode sends the earlier thinking as `reasoning_content`. `native` mode sends it only when the profile sets `replayReasoning: true`, because a strict OpenAI-compatible server can refuse the field. `off` mode never sends it.
- **Codex to Anthropic with thinking.** If an open tool loop has no signed thinking, the request drops `thinking`. Anthropic refused this request with HTTP 400.
- **Gemini schema and turn shape.** A nested object with no properties gets an optional `_placeholder` property. An untyped `const` becomes a string. Tool output with keys that start with `$` is wrapped as `{result: ...}`. A request never ends on a model turn: the proxy adds a user turn `Continue.`.
- **Schema sanitizer.** Keywords with a `null` value and `pattern` values with lookaround are removed.
- **Long tool names from Codex.** Names longer than 64 characters use the hashed shortener, so two long names do not collide.
- **Repeated tool ids.** On the direct Anthropic route, a repeated `tool_use` id gets a suffix (`_2`, `_3`), and the matching `tool_result` changes with it.
- **Context overflow errors.** Anthropic clients receive `invalid_request_error` with a message that starts with `prompt is too long`. Responses clients receive the code `context_length_exceeded`.

## Release 1.6.9 — 2026-10-11

- **Compaction keeps the tools.** A Codex compaction turn with tool history now keeps the `tools` list and sets `tool_choice` to `none`. Before, Anthropic and OpenAI chat upstreams refused this turn with HTTP 400.
- **Foreign tool ids.** Tool ids that do not match `^[a-zA-Z0-9_-]+$` (for example `functions.Read:0`) are rewritten before they go to Anthropic. The rewrite is deterministic, so a replayed history gives the same id.
- **Empty text blocks.** The direct Anthropic route removes empty `system` blocks and empty text blocks. Anthropic refused them with HTTP 400.
- **Cut streams.** If an upstream stream closes without a finish reason and without `[DONE]`, the client receives an error. Before, the client received a completed turn with a partial tool call.
- **Gemini `MALFORMED_FUNCTION_CALL`.** This finish reason is now an error, not an empty turn.
- **Empty tool arguments.** An empty arguments string becomes `{}`, not `{"raw":""}`.

## Release 1.6.8 — 2026-10-09

- **Reorganized Sidebar Navigation by Frequency of Use:** Reordered sidebar navigation to align strictly with developer operational workflows: 1. `Routes & Profiles` (daily configuration & profile switching), 2. `Request Inspector` (live request monitoring & debugging), 3. `Model Catalog` (model discovery & testing), 4. `System Doctor` (health checks, port conflicts & shims), 5. `Goal Check` (agent task completion verification & veto), 6. `Idle Compaction` (idle prefix compaction & cache metrics), and 7. `Docs & Guide` (reference manual & technical guides at the bottom of navigation).
- **Dedicated intact Gateway Upstream Pooler Guide (`#doc-intact`):** Added a comprehensive, in-depth installation and operational manual for intact inside the Web UI Documentation hub (`#/docs`). Covers Zero-CGO Go build & npm global install, CLI flags, environment variables, systemd service unit setup, Cloudflare Tunnel ingress, TOTP zero-password authentication, account rotation (Round Robin 1 vs N reqs for prompt caching, Fallback, Standby), conversation stickiness, 429 Retry Shorter, Blacklist auto-healing, Bifrost passthrough, and Contract Lab synchronization.
- **Dedicated Documentation & User Guide Hub (`#/docs`):** Integrated a full-featured, zero-dependency documentation viewer into the Web UI. Features a sticky scroll-spy table of contents, 1-click code copy with clipboard toast feedback, and 11 comprehensive guides covering edge gateway architecture, cross-platform installation, intact upstream pooler, complete CLI cheatsheet, Blindfold TLS interception & CA safety guarantees, Antigravity CLI (`agy`) relay security, token optimizer interop with the Healer engine, Agent Skill (`SKILL.md`) & MCP server setup, Idle Compaction, Jev Goal Check gate, annotated `config.json` schema, and troubleshooting.
- **Audit & Documentation Alignment:** Reconciled documentation across README.md, README.vi.md, agent skills, and Model Context Protocol definitions to strictly reflect v1.6.8 multi-active routing, zero-mutation invariants, and Bifrost passthrough dynamics.

## Release 1.6.7 — 2026-10-09

- **Jev Goal Check Interception Gate:** Intercept Claude Code stopping condition evaluators (`/goal`) and verify task completion independently using Jev System One typed decision judgments (`complete`, `evidence`, `unfinished`). Fails closed on missing or unverified work, preventing premature completion claims when models merely edit reports rather than implementing fixes.
- **Dedicated Goal Check Dashboard (`#/goal-check`):** Manage Goal Check with provider source inheritance, custom URL and endpoint overrides, model combobox with auto-discovery, live connection test probe, fine-grained threshold controls, and real-time verification history.
- **Notice Shim Preflight Model & Credential Check:** Automatically verify upstream endpoint reachability, API key validity, and configured model availability whenever a tool session is launched from the notice shim (`claude`, `codex`, `agy`). Instantly alerts the developer in the terminal if an active model was deprecated or dropped upstream, preventing cryptic downstream errors.
- **Clear Gateway Error Messages:** Translate ambiguous upstream 404 (model not found) and 401 (invalid key) errors into actionable explanations directing users to reconfigure via `switch ui`.

## Release 1.6.6 — 2026-10-09

- **Consistent MCP Tool Aliasing across ToolSearch and History:** Ensure tool names in instructions, structured `ToolSearch` references, query history, and upstream declarations use the identical collision-resolved alias mapping across Chat, Anthropic, and Vertex conversions. Original client tool names are restored before Claude Code executes tool calls or queries `ToolSearch`, preventing mid-response stream rejections (`upstream called undeclared tool`) when interacting with MCP tools exceeding 64 characters (such as Chrome DevTools MCP).
- **Buffered Argument Restoration for Parallel Streaming Calls:** Hold streaming `ToolSearch` query arguments across Anthropic, Chat, and Responses renderers until JSON reassembly completes, ensuring query tool aliases are accurately restored to their original names while guaranteeing independent parallel calls flush without truncation.

## Release 1.6.5 — 2026-10-08

- **Automatic Tether Gate Disable for Claude Code (`CLAUDE_CODE_TETHER_LIVE=0`):** Automatically inject `CLAUDE_CODE_TETHER_LIVE=0` into `env-claude.sh` and `env-claude.cmd` whenever the Claude route is active, ensuring Claude Code runs in stateless mode and prevents `message-threads` validation failures on non-Anthropic upstreams. The shim cleans the variable on route deactivation, and the gateway safely rejects unexpected thread requests with `thread_unsupported_request` (HTTP 400).
- **Two-way Safe Tool Name Sanitization (64-char limit):** Automatically sanitize and shorten tool names exceeding 64 characters (e.g. MCP plugin tools such as `mcp__plugin_chrome-devtools-mcp_chrome-devtools__list_console_messages`) into collision-free 64-character identifiers (`^[a-zA-Z0-9_-]{1,64}$`) with embedded SHA-256 hashes for OpenAI Chat and Vertex/Gemini upstreams. The gateway vocabulary bidirectional mapping seamlessly restores the original MCP tool name in responses to Claude Code without buffering delays.

## Release 1.6.4 — 2026-10-08

- **Dynamic Model Provider Source for Idle Compaction:** Query live model listings directly from the selected profile's `baseURL` via `/models` instead of hardcoding provider URLs or static model lists.
- **Clean Model Combobox without Slot Aliases:** Eliminate hardcoded quick preset buttons, popular model arrays, and slot aliases from the summarization model combobox. Models are loaded dynamically from the upstream provider, sorted alphabetically with context limits, with support for instant search filtering and deterministic heuristic truncation (`""`).

## Release 1.6.3 — 2026-10-08

- **Interactive Summarization Model Selection & Presets:** Replace raw text input for Idle Compaction's summarization model with a fully searchable combobox dropdown and quick 1-click preset chips. Users can pick directly from deterministic heuristic mode (`""`), slot aliases (`haiku`, `subagent`, `sonnet`, `main`), configured profile models (`zencore/*`, `codex/*`), and discovered catalog models, or type to filter in real-time. Selection automatically saves and updates active highlights across both light and dark themes.

## Release 1.6.2 — 2026-10-08

- **Per-Model Slot Target Thinking Effort:** Support granular reasoning effort configuration per model slot (`profile.modelEfforts`). Individual slot selectors in the dashboard allow setting target effort levels (`auto`, `none`, `low`, `medium`, `high`, `xhigh`, `max`) independently for each model tier (e.g. Sonnet, Opus, Haiku, Codex roles) with automatic fallback to profile-level defaults.
- **Dedicated Idle Compaction Navigation & Collapsible View:** Separate Idle Compaction into its own sidebar menu (`#/compact`) with dedicated overview telemetry cards. Automatically collapse detailed configuration cards when inactive, and replace button-like unit badges with clean native typography and tooltips.
- **Accurate Bifrost Passthrough Detection:** Refine Bifrost passthrough indicators to activate only for genuine intact-routed native prefix models, keeping reasoning effort selectors fully accessible for normal OpenAI/Anthropic/Vertex/Gemini endpoints.

## Release 1.6.1 — 2026-10-08

- **Durable Gateway Prefix Cache:** Replace external Claude Code and Codex transcript/database
  writers with a private, durable gateway prefix cache under `STATE_DIR/idle-compact/`. Exact source-prefix,
  caller/session/profile/context and generation guards preserve every newly appended turn and reject
  stale summaries. Native client files (`~/.claude/projects/` and `thread_history_1.sqlite`) remain untouched.
- **Reasoning and Tool Pairing Preservation:** Retain assistant decision and reasoning text
  accompanying tool calls; preserve tool dependencies throughout the recent tail and forward
  malformed or unsupported tool histories unchanged.
- **Effort Mapping Ladder & Dynamic UI:** Introduce an 8-level effort ladder (`none`, `minimal`,
  `low`, `medium`, `high`, `xhigh`, `max`, `ultra`) with automatic nearest-level equivalence mapping
  (`mapEquivalentEffort`) when targeting upstreams with fewer levels (strict OpenAI, Anthropic, Gemini).
  Add `profile.thinkingEffort` override setting with Web UI dropdown sync and automatic Bifrost passthrough hint.
- **Pure CA Validation & Fail-safe TLS:** Introduce strict file validation for custom CA certificates
  (`usableCACertificate`); automatically unsets loopback proxy when CA is missing, corrupt, or unreadable
  so Codex connects directly via system root certificates instead of failing TLS during daemon startup.
- **Consistent Idle-compaction Settings:** Validate all idle-compaction settings and budgets consistently.
  An empty/null summary model makes no provider call; a configured summary model routes independently
  with bounded timeout and visible diagnostics. Update dashboard and CLI controls accordingly.

## Release 1.6.0 — 2026-10-07

- **A Codex thread now keeps the shortening, behind the same opt-in switch.** A Codex compaction is
  three writes that have to agree, all read off a thread that had compacted seven times:

  1. a `compacted` entry in the rollout file, carrying the summary and the history that replaces
     the old one;
  2. a row of type `contextCompaction` in `thread_items`, whose `item_json` is nothing but a type
     and an id -- a marker, not a summary;
  3. `thread_history_projection_state` moved forward to the byte offset and ordinal of that entry.

  The third is the one that is easy to leave out, and leaving it out looks exactly like success.
  That table records how far the store has consumed the rollout file: `next_rollout_byte_offset` is
  the size of the file, exactly, and `next_rollout_ordinal` is the ordinal after the last entry
  read. The rollout file is the record and the store is a projection of it, so an entry appended to
  the file without moving the projection is simply never read. With all three written, Codex
  resumes and answers from the summary; with the first two alone it resumes and says it has none.

  `idleCompact.codex` remains off by default, because this opens Codex's database. With no summary
  model named, no model is called: the request still goes out shortened, which is the whole of the
  saving, and nothing is spent to earn it.

## Release 1.5.3 — 2026-10-07

- **Idle compaction no longer calls a model unless one was named for it.** With no summary model set,
  a summary was written with the conversation's own model — the expensive one, on an official
  account, and the one with limits. That spends the costly model to save the tokens of a single
  turn, and on a plan with limits it is worse than doing nothing.

  There was no point paying for it either: the summary is used only to write the session file, so
  with no model named there was nothing to store and the call bought nothing. Now no model is called
  at all. The saving is unchanged — the request still leaves shortened, which is the whole of what
  this feature costs and all of what it saves without a model. Set one with
  `switch compact model <id>` to also make the shortening last.

## Release 1.5.2 — 2026-10-07

- **Codex conversations can be shortened on an idle return too, behind its own switch.**
  `idleCompact.codex`, off by default. The history is shortened in the request, which is
  where a Responses client keeps it: a Responses client reaches a Responses provider as the
  bytes it sent, so there is nothing to render through. Measured on a 25 KB conversation,
  6 KB goes out.

  The thread itself is left to Codex. Its history is a SQLite store of its own, and a
  compaction there needs two halves: a `contextCompaction` row in `thread_items`, whose
  `item_json` is nothing but a type and an id, and a `compacted` entry in the rollout file
  carrying the summary. Both were written, in the shape a real compaction takes, and Codex
  resumed as if neither existed. Something else in that store says where the summary begins;
  it was not found. So the summary is produced and the request goes out short, which saves
  the tokens of this turn, and no claim is made that the thread stays short.

## Release 1.5.1 — 2026-10-07

- **Idle compaction is now in the dashboard.** A card on the Routes page carries the switch, the pause that counts as losing the cache, the size it must exceed, and the model that writes the summary. It reads and writes `/api/idle-compact`, the same endpoint and the same key `switch compact` uses, so the page and the terminal cannot show two different settings.

  One bug came out of writing the endpoint: the field types were checked as groups, so `{"enabled":"yes"}` was accepted and then read as `false` — a typo switched the feature off without a word. Each field is now checked as the type it actually is, and a wrong type is refused rather than quietly turned into the default.

## Release 1.5.0 — 2026-10-07

- **A conversation that comes back after a pause no longer pays full price for a cache nobody holds.** When a Claude Code session resumes after being idle long enough, and the context is large enough to be worth it, the gateway shortens the history and writes the compaction into the session file. Off by default. `switch compact on`, and `switch compact model <id>` for the model that writes the summary (empty means the conversation's own model).

Two decisions worth naming, because the obvious alternatives are worse.

Compacting once, not every turn. Changing the prefix on every turn means no turn ever hits the cache and the conversation is summarized over and over. Compacting when a pause says the cache is gone keeps the summary stable for the turns that follow.

The session file, not the API. Claude Code builds every request from the entry chain in `~/.claude/projects/<project>/<session>.jsonl`, so a compaction written there shortens every request after it rather than only the turn that triggered it. The two entries are the ones Claude Code writes itself, read off a real session: a `compact_boundary` and a `user` entry marked `isCompactSummary`. Old entries stay in the file, as they do after Claude Code's own compaction, because a transcript a person can still read is worth more than a small file.

Codex and the Antigravity CLI are deliberately untouched. Codex compaction is a protocol item the provider gateway answers and Codex stores in its own history, so shortening a Codex request here would replace that with a summary no client records. The CLI has no session file to write.

Tests: 14, including one that runs the real Claude Code binary against a local server and reads the request it sends. With twelve synthetic turns behind a boundary, that request carries the summary and none of the twelve.

## Release 1.4.1 — 2026-10-07

- **The update comes from npm, because that is where a release is published.** The gateway asked npm what the newest version is and ran `npm install -g llm-switcher@<version>` for exactly that version. Before, the install decided: a directory with a `.git` pulled and never asked npm, and the dashboard's Update now button read as a git operation on a project that ships to npm.
- **A git checkout is the one install npm cannot serve, and it says so.** npm writes into the global prefix while the running code is the checkout itself, so the install lands somewhere nothing runs. The checkout is then asked, and it pulls fast-forward only. When npm held a release the checkout could not take, the notice names that version and what the checkout has, because "already the latest version" on its own would hide the one version the reader does not have.
- **A failed npm install no longer fails the update of a checkout.** A checkout used to update without npm in the way. Asking npm first put an install between the reader and a pull, and any failure of that install -- a version the registry does not serve, a network, a read-only prefix -- ended the update even though the checkout could still have moved. Now a checkout reports what npm did and goes on to pull; an npm install with no checkout still fails loudly, because there is nothing else to try.

Tests: 17 in `tests/update.test.mjs`, plus the rest of the suite.

## Release 1.4.0 — 2026-10-07

- **A model answers with the tool names it was trained on, and the caller only runs its own.** A Codex model says `shell` where Claude Code declared `Bash`, and the turn ends with `Error: No such tool available: shell`. The gateway now writes the call back in the vocabulary the caller declared, and says the names in the prompt so most calls never need rewriting.
  - Two layers, because neither covers the whole case. The prompt layer is one sentence in `auto` mode, and only for the tool names the caller's own prompt does not already mention: Claude Code names its tools at length, so it gets nothing and there is no second list to contradict the first. It cannot help a provider that refuses the request before the model reads it (the Zen free tier answers 403 `FreeTierError`), nor a model that ignores the list. The repair layer is behind it, and pays only on the turns that need it.
  - Only a tool the caller declared can be a target, and two declared tools of the same kind are left alone: a caller with both `Bash` and `PowerShell` cannot run the one it did not get. A namespaced name (`mcp__github__create_issue`) never leaves its namespace, because turning it into a local `Write` produces a call the caller cannot detect as wrong. A renamed tool keeps the caller's schema, so no argument key is translated and none can miss: opencode spells it `filePath`, Claude Code spells it `file_path`, and the caller's own spelling is what both the model and the caller see.
  - Arguments are matched against the caller's `input_schema` and only when exactly one key fits, the same rule openclaw arrived at separately (openclaw#16717 took 70+ failures in eight days from that shape). A key the schema does not name is left alone, and `offset: 0` is a value.
  - `Edit` is deliberately not renamed into `apply_patch`: that would translate a payload rather than a name, and a usable `old_string` needs a file the gateway does not read. `docs/tool-vocabulary.md` records the decision and the three ways to want first-class editing instead, the first of which needs no translation at all — passing the provider's own edit tool through (OpenAI's server-defined `apply_patch`, Anthropic's `text_editor`, Gemini's `replace`).
  - `docs/tool-vocabulary.md` records every name with its source, the two industry answers to this problem, and what each layer still cannot do.
- **Anthropic's server tools were being sent to other providers as functions.** A tool with a dated type and no `input_schema` (`web_search_20260209`, `code_execution_20250825`) runs on Anthropic's infrastructure and its result reaches the caller without the caller executing anything. `anthropicToIR` recorded it as an ordinary tool, so a provider without an equivalent was asked for a function the caller would then have to run. The IR now marks which side runs a tool, and an emitter sends only the caller's own. LiteLLM's "web search interception" moves a capability in this direction deliberately; this was the same move made by accident.

- **The window is the model's own, so there is nothing to set.** `/v1/models` no longer reports a hardcoded 1M. The gateway reads each model's window from the profile's own list and serves it as `max_context_window` (the whole window) and `context_window` (the point to compress at). A 872K Codex model now gets 872K and still compacts at its own 272K threshold, instead of planning for 1M and failing at the upstream. The list is read once an hour per profile and cached in `model-windows.json`; a list that cannot be read keeps the last one, and the Codex CLI's own cache is the fallback before the catalog template.
- **`compact_window`:** intact serves the window to compress at beside `context_length`, and the gateway reads it from any provider list that names it. `POST /api/fetch-models` returns it as `compact`, and the dashboard shows each model's window under its slot.
- **`model1M` retired:** the flag, the 1M checkbox and the hardcoded 1M check are gone. A flag left in an old `config.json` is read by nothing and is dropped when the profile is next saved. The `[1m]` scrub of a leftover `ANTHROPIC_DEFAULT_*_MODEL` value stays, as does the `[1m]` stripping in model mapping: a client may still send the marker.
- **Thinking effort survives the hop, in both directions:** one ladder (`none` … `ultra`) orders the levels, and each level has one token budget, so a level and its budget are the same request. Before, `xhigh` and `max` became `medium` on a strict OpenAI upstream, `medium`, `high` and `xhigh` all became the same 8000-token budget, and a client that asked with Anthropic `output_config.effort` and no `thinking` object had the request dropped.
  - Codex `reasoning.effort` reaches OpenAI Chat `reasoning_effort` unchanged on a forwarding gateway, and as the deepest level the target names on a strict one (`xhigh` → `high`, never `medium`).
  - It reaches Anthropic as `output_config.effort` when no budget was sent, and as `budget_tokens` otherwise. A client that sent `budget_tokens` keeps it: the same request is not restated twice.
  - Vertex asks Gemini for the budget the level stands for, and never above the 32768 Gemini takes. Gemini refuses a larger budget instead of trimming it, so the gateway trims it instead of losing the request.
  - The four levels OpenAI names keep the budgets this gateway has always read (`1024` low, `4000` medium, `8000` high), so an existing request changes nothing.
- **Claude Code Remote Control:** the README now says which hop the switcher replaces. The session bridge at `api.anthropic.com/v1/code/sessions` carries the conversation and checks the subscription, so a Remote Control session needs quota on the Claude account even when the profile routes inference elsewhere.
## Release 1.3.8

- **Update now with the new code already on disk:** The update compared the version on disk, not the version of the running gateway. When the checkout or the npm install already had the new release, the update said "Already on the latest version" and did not restart. The gateway then ran the old code and showed the update notice again and again. The gateway now restarts into the newer code on disk.
- **Windows service without a window:** The logon task started `node.exe` directly. `node.exe` is a console program, so Windows opened a terminal window for the gateway, and when you closed that window the gateway stopped. The task now starts the gateway through `conhost.exe --headless`, and no window opens. Run `switch service install` again to update an installed task.

## Release 1.3.7

- **Update notice in time:** The gateway kept the npm answer for 12 hours. A release published after the last check did not show an update button until the next day. It now asks npm again after 5 minutes.

## Release 1.3.6

- **Dashboard from a bookmark:** In 1.3.4 the tab kept the token in `sessionStorage`. A bookmark, a typed URL or a new tab then had no token: every call got HTTP 401, and the dashboard showed no profiles and every route as OFF. The token is now in `localStorage`, so after one `switch ui` every tab of that browser works. The page still does not carry the token.
- **Dashboard without a token:** The header now says to open the dashboard with `switch ui`. Before, it said "Gateway is idle", which looked like a config with no routes.

## Release 1.3.5

- **Dashboard motion:** The switch, the checkbox, the dialog, the toast and the tooltip used easing curves that overshoot and bounce back. They now use one smooth ease-out curve (`--ease-out`). The durations did not change.
- **Dashboard elevation:** The dialog, the toast and the model list used a wide 50 px shadow on top of their border. The shadow is now short and tight, so the border defines the edge, in both themes.
- **Dialog tabs on a phone:** At 390 px wide, the profile dialog cut off the **Model Slots** tab, and the tab bar hides its scrollbar. On a narrow screen the tabs now have less padding, and they wrap if they still do not fit.
- **API key field:** The field has `autocomplete="off"`, so a password manager does not offer to save the key.
- **Update now that times out:** The message "The new gateway did not answer" now also says what the last check saw: the gateway from before the update, an HTTP status, or a network error.

## Release 1.3.4

- **The dashboard page carries no token:** `/ui` sent `admin.token` in the page, and any program on the machine can load `/ui`. The page now gets the token only from the `#token=` of the private launcher that `switch ui` opens (a file with mode 0600). The tab keeps it in `sessionStorage`, so it does not stay in the browser after the tab closes. A tab opened at `/ui` directly says to use `switch ui`. `switch status` and the gateway start line say the same.
- **Tests:** The agy shim tests start a real relay and send a real request through it. The request must reach the gateway with the Google token, and a gateway without a valid proof must get nothing. The Update now test waits longer than the page polls, so a failure shows what the page saw.

## Release 1.3.3

- **agy runs behind a relay:** A routed agy no longer gets the gateway port. The shim starts it behind `agy-relay.mjs`, which holds its own loopback port for as long as agy runs. For each connection, the relay asks the gateway for its identity proof on the same socket and sends agy's request only after the proof holds. Before, the shim checked the gateway only at launch, so a gateway that stopped during an agy session left its port free for another program to take, with agy's Google token sent to it. If the proof fails now, agy gets a 502 and the token stays in the relay.
- **A relay key that no page serves:** The relay accepts only `relayProof`, an HMAC keyed by `gateway.secret`, a random file next to `admin.token`. The gateway makes it at startup and keeps no copy. The dashboard page carries `admin.token`, so a proof keyed by it could be made by any program that loads the page. A gateway older than the relay gets a 502 that says to restart it.
- **A `.cmd` agy gets its arguments unchanged:** The relay starts a `.cmd` or `.bat` agy through `%SystemRoot%\System32\cmd.exe /e:ON /v:OFF /d /c` with the quoting of the Rust standard library since CVE-2024-24576. `%` cannot expand a variable, and `&` or `|` cannot start a second command. A line break, or a command line over 8191 characters, stops the relay before agy starts, with a hint to pipe the prompt on stdin.
- **`switch off` and `switch port` leave another instance alone:** They stopped or rewrote the installed service even when it ran the gateway of another port. A second instance (`LLM_SWITCHER_PORT`) then stopped the first one. The service now counts only for the port its definition names. The test suite triggered the same fault and stopped the real gateway of the machine.

## Release 1.3.2

- **Codex over WebSocket crosses Bifrost:** Codex uses its WebSocket transport by default. The gateway now sends each WebSocket turn to intact `/v1/responses` as one HTTP request with the whole conversation, and sends each event back as one frame. Before, these turns took the convert route. A stream that stops before `response.completed` ends the turn with `response.failed`.
- **All Codex clients cross Bifrost:** `codex exec` sends `codex_exec/` in its `User-Agent`, not `codex_cli_rs/`. The gateway takes `codex_cli_rs`, `codex_exec`, `codex_vscode` and `codex_sdk_ts` as one client. Before, `codex exec` never crossed Bifrost.
- **`make-certs.sh` and a Windows path:** The script read a lone argument such as `C:\Users\me\certs` as a host name and ignored it, so it rebuilt the certificates of the checkout instead. A running interceptor then served a leaf from the old CA, and Codex failed with `workspace routing discovery failed`. A backslash now marks a path.
- **Tests:** `npm test` no longer rebuilds the certificates of the checkout. The suite runs on Linux, macOS and Windows in CI, and on Node 18.

## Release 1.3.1

- **agy note:** `switch plugin status` now names agy 1.2.14. This release of agy also loads `~/.gemini/antigravity-cli/hooks.json` but does not run its hooks (measured 2026-10-03), so the shim toast is still the notice for agy.
- **Tests:** A test covers an error in a converted agy stream. The error goes to agy bare, as Code Assist sends it. The agy end-to-end tests now pass in any order.

## Release 1.3.0

- **Antigravity CLI (`agy`):** A third tool, beside Claude Code and Codex. A profile with `"tool": "agy"` routes it, and `switch agy <profile>` turns it on. `switch off agy` turns it off and leaves the other tools alone. The dashboard has an agy row and an **agy on intact** template.
- **No proxy and no certificate for agy:** The `agy` shim sets `CLOUD_CODE_URL` to the gateway. agy is a Go program, and Go on Windows trusts only the system store, so an interceptor would need a certificate in that store. `CLOUD_CODE_URL` needs none. agy also ignores `HTTPS_PROXY`.
- **What agy sends where:** Only the agent turns of agy go to its profile. Checkpoint summaries, the model list, quota, sign-in state and analytics go to Google with the token of the person, unchanged. While agy is off, every call goes to Google.
- **Remote control:** agy reaches its remote control through `jetski-webchannel.googleapis.com`, not through `CLOUD_CODE_URL`. It stays connected while the switcher routes agy.
- **Model slot:** An agy profile has one slot, `main`. A `*` in the value stands for the model that agy picked, so `antigravity/*` keeps the choice of agy on an intact pool.
- **Conversion:** An agent turn on any other upstream is converted from Code Assist and back. Each answer chunk is wrapped as `{"response": …, "traceId": …}`, and each function call keeps its id, so agy matches the tool result.
- **Bifrost for agy and Codex:** When intact names the client of a model (`bifrost_ua`), the request crosses unchanged. agy goes to `/v1/v1internal:<method>` and Codex (HTTP) to `/v1/responses`. Only the key changes. The Google token of agy never reaches intact. Codex over the WebSocket transport keeps the normal route.
- **Usage of a passthrough:** The usage tap reads Gemini `usageMetadata`, so a Bifrost answer of agy reports its tokens in the inspector.
- **Launch notice:** `switch plugin install` also writes an entry into `~/.gemini/antigravity-cli/hooks.json`. agy 1.2.7 loads this file but does not run global hooks yet, so the shim toast is the notice for agy today. `switch plugin status` says so.
- **The agy shim proves the gateway first:** agy sends its Google token in clear text to `CLOUD_CODE_URL`, so the shim asks the gateway for its identity proof (`verify-gateway.mjs`). If no proof comes within 3 seconds, the shim removes the variable and agy keeps its official endpoint.
- **Passthrough limits:** A Code Assist call that the gateway does not route has an idle limit (`LLM_SWITCHER_CODE_ASSIST_TIMEOUT_MS`, default 5 minutes). A broken upstream answer cuts the connection to agy instead of ending it as if it were complete.
- **Passthrough headers:** A call to Google keeps every header of agy, `x-goog-*` included. Only the headers of the gateway (`x-llm-profile`, `x-profile`, `x-llm-switcher-token`, `x-intact-*`) and the proxy headers (`proxy-authorization`, `x-forwarded-*`, `x-real-ip`) are removed.
- **No silent fallback to Google:** While agy is routed, an agent turn that the gateway cannot route gets an error. A config that never loaded gives 503. A named profile that does not exist gives 400. A body that does not parse gives 400. A request with no model on a `*` slot gives 400.
- **Bifrost lookup:** A failed lookup (no answer, or any answer that is not 2xx, a 404 too) keeps the normal route for 30 seconds only (`LLM_SWITCHER_BIFROST_RETRY_MS`), and the gateway prints one line for each series of failures. Before, an error answer held the normal route for 10 minutes without a word.
- **Broken Bifrost stream:** If a Bifrost or direct stream breaks, the gateway cuts the connection. Before, the client got a clean end of a half answer.
- **`switch plugin`:** Each tool installs on its own, so a fault in one hooks file does not stop the others. If the path of `hook-status.mjs` holds a space, agy is skipped (`[Skip]`), not failed. An agy `hooks.json` whose root is not an object is never changed. `switch plugin status` names an agy `hooks.json` that does not parse.
- **Migration:** The migration of an old `config.json` keeps `activeProfiles.agy`, and a pointer to a profile renamed because its key became a command word (`agy` becomes `agy-profile`) follows the rename.
- **`switch shim status` on Windows:** It now finds the command the way Windows does, by directory and then by `PATHEXT`. Before, an `agy.exe` earlier on `PATH` than the shim was reported as "shim active".
- **The launch files of agy** (`env-agy.*`, `route-agy.txt`) are ignored by git and npm, like those of the other tools.
- **Needs intact 0.1.14 or newer** for Bifrost of agy and Codex.

## Release 1.2.12

- **Update now:** The update notice on the dashboard has an **Update now** button. The gateway installs the release, and a new gateway process starts on the new code. Then the dashboard reloads. `switch update` does the same from a terminal.
- **Safe for a git checkout:** A git checkout updates with `git pull --ff-only`. If the checkout has local changes, or commits that are not on the upstream branch, the update stops and changes nothing.
- **Open requests:** Open requests on the gateway finish on the old code. The Codex interceptor stops and the new gateway starts it again, so a Codex request that is open at that moment fails one time. The old process stays as the parent of the new process, so a service manager keeps the process that it started.
- **Update at logon:** `switch service install` adds `--autoupdate` to the service. The gateway then installs the newest release before it starts. `--no-autoupdate` installs the service without the flag. Run `switch service install` again to add the flag to a service that is already installed. `switch port` keeps the choice of the installed service.
- **macOS and Linux:** launchd and `systemd --user` start the gateway with a short `PATH`, and an npm from Homebrew or nvm is not on it. The update now runs npm with the directory of the running `node` first on `PATH`.

## Release 1.2.11

- **Test connection on a Bifrost model:** The test sent a plain `ping` request, and Anthropic answers that with a fake 429 for a Claude Code account. Now, when intact names `bifrost_ua` for the model, the test reports that the key works and the model is served, and it sends no message.

## Release 1.2.10

- **Bifrost in the log:** The log line and the request inspector showed `anthropic -> openai-chat` for a Bifrost request, because the gateway logged the profile's `outFormat` before it checked Bifrost. Now both show `bifrost`.
- **Bifrost and the contract lab:** A sampled Bifrost exchange went to intact labeled with the profile's `outFormat`. intact then compared an Anthropic request with an OpenAI conversion that never ran. Now the label is `anthropic`.

## Release 1.2.9

- **Bifrost:** Claude Code that reaches a Claude Code account on intact now goes through unchanged. Only the key changes. Before, a `convert` profile, or a `hybrid` profile with a `claude/...` model, changed the request to OpenAI Chat. The `direct` route also ran the healer and `thinkingMode`. Now the gateway asks intact for `bifrost_ua` of the mapped model. If the `User-Agent` of the client starts with this value, the gateway sends every client header, the body bytes, and the query string. There is no setting. intact 0.1.10 or newer gives `bifrost_ua`.

## Release 1.2.8

- **Launch notice:** A person opened `claude` or `codex`, and nothing on screen said that the switcher took the traffic. The shim now raises a notice at launch. On Windows it is a desktop toast, because both tools can claim the whole screen and hide a printed line. On Linux and macOS it is one line on stderr. The notice names the profile, the host, the model, and the 1M window.
- **Only a routed tool:** The notice appears only while that tool has a profile. A tool on its official endpoint stays silent. `switch off codex` empties `route-codex.txt`, and the codex shim then says nothing.
- **New files:** `route-claude.txt` and `route-codex.txt` hold the notice text. The switcher writes each one with the env file of the same tool. `notify-route.ps1` raises the toast, and it needs no PowerShell module.
- **Tests:** New tests prove the state files and the notice. One test runs the real `.cmd` shim through cmd.exe with a fake `powershell` on PATH. It reads what the shim asked for.
- **A second notice, inside the tool:** The shim notice needs the shim directory first on `PATH`. A person who keeps their own `claude` wrapper never sees it. `switch plugin install` adds a hook that runs inside each tool instead. It reports three states: routed and the gateway answers, routed and the gateway does not answer, and not routed. The second state used to appear only as a connection error with no cause.
- **No configuration file is opened:** Claude Code loads `~/.claude/skills/llm-switcher-status/` as a plugin on the next session, with no marketplace and no install step. Codex reads `~/.codex/hooks.json` by itself. `settings.json` and `config.toml` stay closed. An existing `~/.codex/hooks.json` is merged, and a file that does not parse is refused.
- **The notice is optional:** `switch plugin install` is a choice. Install nothing and the gateway still routes every request.

### Found by pressing the dashboard like a person

A pass over the running dashboard in a real browser, with real clicks and real keys, never a value
set through the page's own JavaScript. Each item below has a browser test that reproduces it.

- **A narrow window hid the navigation:** At 400 px the sidebar collapsed to its padding, 16 px, and the navigation was drawn outside it. No link could be pressed. The `@media` rule set `height: auto` but kept `overflow-y: auto` from the base rule, and a grid item that scrolls has an automatic minimum size of zero. The rule now resets `overflow`.
- **A card stayed in the editing state:** After Escape, Cancel or a press on the dark area, the card kept its ring and its button still read "Editing Profile". `closeProfileModal` never cleared the key that the render reads.
- **The keyboard stayed outside the dialog:** Opening a profile dialog left the focus on the button behind the overlay, so the first Tab walked into the page under the dialog. The dialog now takes the focus when it opens.
- **A connection result from the profile before:** A new profile opened showing the "HTTP 200 OK" and the latency of the profile opened before it. The three result fields are emptied on every open.
- **A double-click on Save sent two saves:** One double-click sent two `POST /api/save-profile`. The button is disabled while the request runs, the same way the catalog sync button already was.
- **A model search with no match looked broken:** Every row was hidden while the headers kept the counts of the full list, and nothing said why the list was empty. The count follows the filter now, and an empty result says so in words.
- **Tests:** Eight new browser tests, one for each finding. Two more findings from that pass did not reproduce under a real click and are kept as guards rather than reported as bugs.

### Linux and Node 18

- **Tests on Node 18 and 20:** `engines` accepts Node 18.17 and later, but four tests failed on Node 18 and Node 20. A global `WebSocket` client arrived in Node 22, and `zlib.zstdCompressSync` arrived in Node 22.15. The runtime code already tested for zstd before it used it, so only the tests assumed the newer runtime. The three WebSocket tests and the zstd assertion now skip when the runtime does not hold those APIs.
- **A zstd capture on an older runtime:** `DECODERS` mapped `zstd` to `zlib.zstdDecompressSync`, which is `undefined` before Node 22.15. The capture then wrote the compressed bytes as UTF-8 noise, and that noise is what the decoder table exists to prevent. The capture now holds `[capture: cannot decode zstd body of N bytes: zstd is not supported by this Node.js version]`.
- **`LLM_SWITCHER_HOME` and the background service:** The README gives `LLM_SWITCHER_HOME` as the override for the data folder, but `switch service install` did not copy it into the systemd unit or the launchd plist. The service then read a different `config.json` and a different `admin.token` than the command that installed it. The variable now goes into the unit with the other three.
- **Mode of the data folder:** The Quick Start created the data folder with `mkdir -p`, so a common umask left it readable by the group and by everyone. `state.mjs` applies mode 700 only when it creates the folder itself. The README now uses `mkdir -p -m 700`.
- **Notes for the Linux service:** The unit is a systemd user service, so it starts at login and not at boot. On a headless host, run `loginctl enable-linger $USER` first. `ExecStart` holds the path of the running Node binary. After you remove that Node version, run `switch service install` again.

### The profile switch

- **A backup with the API keys on every switch:** `setTargetProfile` and `activateProfile` still wrote the legacy `activeProfile` pointer. `needsMigration` reports any configuration that holds that key, so the next load migrated the file again and wrote another `config.json.bak-*`. Each backup is a full copy of `config.json`, with every provider API key, and the backups stayed after a success. Neither function writes the pointer now. `ensureActiveMap` already folds a legacy pointer into `activeProfiles`, and a load still migrates an old file once. Four switches left three backups before this change and none after it.
- **A placeholder profile activated without a warning:** With the unedited `config.example.json`, `switch on` printed `[SUCCESS]` and routed to `https://YOUR-ROUTER-HOST/v1`. Only `switch doctor` gave a warning. Activation now uses the same `hasPlaceholder` test as `doctor`, and it names the file to edit. Activation only warns and does not refuse, so a scripted setup still works.
- **Tests:** New tests cover the service environment keys, `hasPlaceholder`, and a migrated configuration that does not need migration again after a switch. One test pins the same invariant on `deleteProfile`, the third place that can write the legacy pointer.

### Ports, shells, and what the package serves

- **A second instance had no port for the interceptor:** `--port` and `LLM_SWITCHER_PORT` move the gateway through `resolvePort`, but `computeLaunchState` read the interceptor port from `config.json` alone. `LLM_SWITCHER_BLINDFOLD_PORT` reached a hand-started `blindfold.mjs` and nothing else. A gateway sent to 3457 also landed on the port of the interceptor. The interceptor port now follows the same precedence as the gateway port, and it moves off the gateway port when the two meet. The README names both variables together.
- **A fish user got a line that fish cannot run:** The PATH hint printed `export PATH="..."`, which is not fish syntax, and it named `~/.profile`, which fish does not read. The hint now names `~/.config/fish/config.fish` and gives `fish_add_path -m`. zsh and bash keep what they had.
- **`switch on` installs the shims:** The README gave `switch shim install` as a separate step. `switch on` already installs the shims and prints what it installed. The README now says so, and it names the one case that still needs the command: a set `LLM_SWITCHER_STATE_DIR`.
- **What the package says it serves:** The description, both README taglines and the dashboard subtitle gave OpenAI and Gemini as clients. This gateway accepts two clients, Claude Code and Codex, and `toIR` accepts no other input format. OpenAI, Anthropic and Vertex are upstreams. All four texts now say that.
- **A test that failed on a loaded machine:** The lock test released the lock 400 ms after it started the child, then asserted that the child waited 100 ms or more. A spawn plus an import measured 163 to 541 ms on Node 18, so the child sometimes found the lock gone. The test now counts the 400 ms from the moment the child reports its start, the same way the test below it does.

## Release 1.2.7

- **Save from the dashboard:** The dashboard sent `tool: "auto"` for a profile that serves both tools. The gateway refuses that value. As a result, a new profile with the default tool, four of the five templates, and a save of any both-tools profile all failed. Now the dashboard saves `tool: null` for such a profile. The Vertex AI template uses `claude`.
- **New profile with a used key:** A new profile with the key of an existing profile replaced that profile and its API key without a warning. Now the dashboard refuses the save and names the key.
- **Turn all routes on:** After you turned every route off, "Activate compatible routes" gave only one profile a route. Codex stayed on the official endpoint. Now each tool gets its own profile, the same way as the `target` form of `/api/toggle`.
- **Failed switch:** After a failed switch, the dashboard kept the state that the person had pressed. Now it reads the state from the gateway again, so the switch, the badges, and the file agree.
- **Element ids:** The sidebar and the page header both used the id `btn-toggle`. The header button is now `btn-toggle-routes`.
- **Unsaved changes:** The dashboard never asked before it threw away typed text. Now the close button, Cancel, a press on the dark area, and Escape ask "Discard unsaved changes?" when you typed something. A refresh of the state no longer wipes the text you are typing.
- **Save with no change:** Every save added `thinkingMode: "auto"` and an empty `model1M` to the profile. Now a save with no edit leaves the profile as it was.
- **Emptied slots:** A model slot that you emptied, and a 1M box that you cleared, came back after the save. Now the save keeps what the form shows.
- **Tests:** New browser tests press the real dashboard: routes, profile forms, model slots, connection test, delete, catalog, and request inspector. After each step they check that the page, the gateway, and `config.json` say the same. They need Chromium and a global `WebSocket` (Node 22 or newer). Without them, the tests skip. Set `LLM_SWITCHER_CHROMIUM` to use another browser binary.

## Release 1.2.6

- **Deactivate in the dashboard:** The Deactivate button did not change the configuration, but the dashboard showed "deactivated". The dashboard sends `deactivate: true` and the profile key in `profile`. The gateway read `deactivate` as the profile key, so no target matched. Now `POST /api/switch` accepts both forms: `{"profile": "x", "deactivate": true}` and `{"deactivate": "x"}`.
- **No silent success:** If the profile is not active, `POST /api/switch` now answers `404` with the error `Profile "x" is not active`. If `deactivate` is `true` and no profile is named, it answers `400`. Before, both requests answered `200` with `success: true`.

## Release 1.2.5

- **Dashboard controls:** The dashboard controls use MIT elements from Uiverse.io galaxy as a base. The CSS gives the name of each author.
- **Switch and checkbox:** The switch knob moves with a short spring and stretches while you press it. When a switch is off, a ring keeps its track visible. A checkbox shows a tick that grows when you select it.
- **Feedback:** A toast shows a status dot and a bar for the time until it closes. A styled tooltip replaces the browser tooltip for each item that has a title. Test Connection and Sync Models show a spinner while they run. The dialog fades in.
- **Accessibility:** A switch and a checkbox show a 2px outline when they have keyboard focus. When the system asks for reduced motion, only the spinner moves.

## Release 1.2.4

- **Codex blindfold starts on a new machine:** A switch to a Codex profile stopped with "ca.pem is missing" on every new data directory. The certificates came only from `make-certs.sh`, which needs bash and OpenSSL. Now the switcher builds the same set with Node's crypto before it does any other check. It builds a new leaf when the leaf is missing, does not cover the three hosts, or does not match its key. It keeps a CA that still works, because Codex already trusts it.
- **1M context follows the real window:** The model list in the dashboard now reads the token limits that the gateway gives (`context_length`, `max_input_tokens`, `max_output_tokens`). When a model has a known window of less than 1M, the **1M context** box of its slot is cleared and locked. The reason shows under the field. When the gateway gives no window, the box stays free and shows a warning when it is ticked.
- **Tests:** A suite run no longer leaves an interceptor process running. Two tests that failed only on a loaded machine now pass: one waited for a lock that was already gone, and one lost its port to a test file that ran at the same time.

## Release 1.2.3

- **Update notice:** The dashboard sidebar shows the running version. When npm has a newer release, a notice shows the update command with a copy button. The new command `switch version` prints the same information. The switcher asks the npm registry at most once in 12 hours. Without an answer, no notice shows.
- **Codex daemon follows the route:** The interactive Codex TUI talks to a shared `codex app-server` daemon, and that daemon keeps the environment that it started with. As a result, the TUI bypassed the gateway after a switch. Now each change of the Codex route restarts the running daemon with the new variables. When no daemon runs, nothing starts.
- **API keys stay with their host:** A catalog refresh sent the key of the active profile to the official Anthropic and OpenAI model lists. Now a key goes only to the host of its own profile.
- **Real model catalog:** The catalog reads the model list that Codex and Claude Code keep on disk for the signed-in account. A failed refresh no longer marks the tool version as done, so the next request tries again.
- **Dashboard saves:** Every write action reported a failure after it succeeded, because the page read `ok` and the server sends `success`. Enter in a field no longer saves a half-edited profile. A text selection that ends outside the dialog no longer closes it.
- **Model slots:** Each slot is a searchable list of the provider models. The list loads when you open the Model Slots tab and sends the saved key. A profile without `outFormat` keeps it empty after a save.
- **Other fixes:** `make-certs.sh` works when the path contains a dot. `switch doctor` warns again about a Codex profile without `publicModels`. Three dashboard controls have an accessible name.
- **Tests:** The tests use the 1.2 configuration schema, never read the certificates of the checkout, and never reach the real Codex daemon, npm registry, or `claude` binary.

## Release 1.2.2

- **Structured output reaches every upstream:** A request that asks for JSON that matches a schema now keeps that schema. Before this release, the gateway did not read `output_config.format` (Claude Code) or `text.format` (Codex), so the provider got a free-text request. The schema now goes to the provider as `response_format` (OpenAI Chat), `output_config.format` (Anthropic), or `responseMimeType` with `responseSchema` (Gemini and Vertex). A request for JSON without a schema reaches Anthropic as plain text, because Anthropic has no JSON mode without a schema.

## Release 1.2.1

- **Intact Visual Architecture & Hash Routing:** Fully restructured dashboard using Intact design system, pure CSS tokens, and hash-based client routing (`#/routes`, `#/models`, `#/logs`, `#/doctor`).
- **Official Brand Icon Assets:** Integrated official brand icons for Anthropic Claude, OpenAI Codex, Google Gemini, Intact, OpenRouter, and Ollama, served statically under `/icons/*` with immutable caching and PNG/SVG whitelisting.
- **Prefetched Navigation Counters:** Navigation badges prefetch model discovery and request inspector counts immediately on page load, eliminating the delay where badges showed zero until the tab was selected.
- **Hardened Profile Slot Mapping:** Synchronized Claude model tiers (`sonnet`, `opus`, `haiku`, `fable`) and Codex model roles (`main`, `review`, `subagent`), ensuring slot persistence when editing profiles and removing redundant role tabs for Claude-targeted profiles.
- **CORS & Endpoint Fixes:** Added `x-llm-switcher-token` to preflight `Access-Control-Allow-Headers` and resolved routing precedence for `GET /api/catalog`.

## Release 1.2.0

- **Zero-Mutation Interceptor Invariant:** The gateway now operates strictly in the network path via the blindfold interceptor, never modifying user configuration files like `~/.claude/settings.json` or `~/.codex/config.toml`. Loopback base URLs (`ANTHROPIC_BASE_URL` and `OPENAI_BASE_URL`) are scrubbed by shims so traffic routes through `HTTPS_PROXY` cleanly.
- **Concurrent Multi-Tool Support (`claude` & `codex`):** `activeProfiles` in `config.json` now configures `{ claude, codex }` independently. Switching tools updates the interceptor dynamically over `POST /_control/active-tools` without dropping in-flight connections or restarting ports.
- **Auto-Discovery & Dynamic Model Catalog:** Automatically discovers official models for Claude Code & Codex; detects tool version updates and refreshes mappings on the fly (`switch models`).
- **Automated Configuration Migration:** Legacy configurations with single `activeProfile` or legacy format keys are atomically migrated on startup with automatic backup (`config.json.bak-*`) and CAS protection.
- **Gemini / Vertex Schema Healing:** Empty tool input schemas (`{}`) are automatically normalized to valid JSON schema objects with type definition before forwarding upstream, eliminating HTTP 400 schema rejection errors.
- **Windows Shim Reliability:** Windows `.cmd` launcher shims enforce strict CRLF formatting, preventing cmd.exe label lookup offsets (`SCRUB_TIER`), and reference the certificate bundle at `blindfold/certs/ca.pem`.
- **Refreshed Web UI:** Modernized dashboard with real-time target indicators, tool-specific profiles, and model context-window tracking.

## Release 1.1.10

- **Self-improvement with intact:** Integration with intact credential proxy and contract lab.

## Release 1.1.9

- **Dashboard:** Open `http://127.0.0.1:3456/ui` directly. The page carries the admin token securely.

## Release 1.1.8

- **Claude Code tools:** Fixed tool schema values of `0`, `false`, `""` or `null` being converted to empty object schemas, resolving Gemini HTTP 400 errors.
- **Shim PATH order:** Improved PATH order diagnostic in `switch shim status` and `switch doctor`.

## Release 1.1.7

- **Codex tools:** Model catalog keeps Codex in direct tool mode; reads tools from `additional_tools` input items.

## Release 1.1.6

- **Codex over WebSocket:** Gateway tracks WebSocket sessions. Multi-turn sessions using `previous_response_id` retrieve earlier turns seamlessly.
- **Codex warmup:** `response.create` with `generate: false` answered locally without spending model calls.
- **Codex model name:** Fixed false "high-risk cyber activity" warnings by stopping unwanted `OpenAI-Model: main` headers.

## Release 1.1.5

- **Contract lab privacy:** Masking allowlist ensures all client prompts, code, and files are completely redacted before uploading samples.

## Release 1.1.4

- **Contract lab privacy:** Initial client-side masking implementation.

## Release 1.1.3

- **Dashboard:** Improved access token error messaging and reorganized model settings.

## Release 1.1.2

- **npm package:** Released as global npm package `llm-switcher`.
- **LibreSSL compatibility:** Added macOS default LibreSSL support for certificate generation.
