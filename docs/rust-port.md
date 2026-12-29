# Port of LLM Switcher to Rust

Goal: less memory on a small server. The gateway and Blindfold are **one binary and one process** that listens on 3456 and 3457.

Node stays for one thing: the admin API. The gateway starts `admin-worker.mjs` when the dashboard, the CLI or an MCP client asks for it, and stops it after 30 s without a call. So the rules that write `config.json` have one copy, and they hold no memory between two actions.

## Status

| Part | State | Proof |
| --- | --- | --- |
| `blindfold/blindfold.mjs`, `wsframe.mjs` | Ported: `rust/src/blindfold/`, `rust/src/wsframe.rs` | The full Node test suite, a load test and real Claude Code and Codex sessions, see below |
| `toolvocab.mjs` | Ported: `rust/src/toolvocab.rs` | `tests/rust-parity.test.mjs`, 27,000 random cases |
| `formats.mjs`, `compaction.mjs`, `upstream-stream.mjs` | Ported: `rust/src/formats/`, `rust/src/compaction.rs`, `rust/src/sse.rs` | `tests/rust-formats.test.mjs`, 34,500 random requests, histories, streams, answers and summaries without a difference |
| `proxy.mjs`: `/v1/*`, the Codex WebSocket, `/v1internal:*`, the static files, with `idle*.mjs`, `goalcheck*.mjs`, `windows.mjs` and `contract.mjs` | Ported: `rust/src/gateway/` | The full Node test suite runs against the binary in the `rust` job |
| Blindfold inside the gateway process | Done: `rust/src/gateway/interceptor.rs` | Same |
| The admin API (`admin.mjs`), `mcp.mjs`, `switch.mjs` and `supervise.mjs` | Stay in Node | The gateway starts the admin API for one action |

Checked 2026-12-28:

- The full Node test suite with the Rust interceptor passes.
- Claude Code 2.1.358 (a tool call, a stream) and Codex 0.160.1 (WebSocket, a tool call) finish their tasks through both builds. Codex used an API key: a ChatGPT sign-in is not tested.
- Load on the interceptor alone: 24 clients in parallel for 60 s, bodies of 20 KB and 3 MB, one client in five leaves in the middle of a stream.

| | Rust | Node |
| --- | --- | --- |
| Requests | 3,371 | 2,913 |
| Streams that arrived complete, checked by SHA-256 | 2,696 | 2,330 |
| Clients that left in the middle of a stream | 675 | 583 |
| Errors | 0 | 0 |
| Open file descriptors, start and end | 10, 10 | 22, 22 |
| Memory at the end / peak | 4.4 / 8.7 MB | 126.3 / 126.3 MB |
| CPU time per 1,000 requests | 4.2 s | 8.8 s |
| First byte, median / p99 | 178 / 436 ms | 143 / 446 ms |

- Load on the gateway: 24 clients in parallel for 60 s.

| | Rust | Node |
| --- | --- | --- |
| Requests | 1,367 | 1,135 |
| Errors | 0 | 0 |
| Memory at the end / peak | 53.5 / 90.8 MB | 358 / 408 MB |
| CPU time per 1,000 requests | 20.9 s | 36.6 s |
| First byte, median | 415 ms | 811 ms |

After a load of 4 clients for 60 s, the Rust gateway goes back to 6.9 MB.

## How to check

```sh
cd rust && cargo test && cargo build --example parity && cargo build && cd ..
node --test tests/rust-parity.test.mjs tests/rust-formats.test.mjs
LLM_SWITCHER_GATEWAY_BIN=$PWD/rust/target/debug/llm-switcher LLM_SWITCHER_BLINDFOLD_BIN=$PWD/rust/target/debug/llm-switcher npm test
cd rust && cargo build --release --locked --target x86_64-unknown-linux-musl
```

The `rust` job of `.github/workflows/test.yml` runs these checks on every push.

## Rules of the port

- Port a pure module with a parity test: the same seeded inputs go to the Node function and to `rust/examples/parity.rs`.
- Test a process with the existing Node tests. `tests/gateway-process.mjs` and `tests/interceptor.mjs` choose the build under test.
- One thread (`current_thread`) and a static musl build: both keep the idle memory low.
- `aws-lc-rs`, not `ring`: Node also offers post-quantum key exchange, and `ring` does not.

## Put it into service

The CLI and the service start `bin/llm-switcher` of the installation when the file exists, and `proxy.mjs` when it does not. Git ignores `bin/`. `LLM_SWITCHER_GATEWAY_BIN` names another binary; when that file is missing, the start fails.

```sh
install -D -m 755 rust/target/x86_64-unknown-linux-musl/release/llm-switcher bin/llm-switcher
node switch.mjs service install
```

On Windows, the file of a running program cannot be replaced, but it can be renamed:

```powershell
New-Item -ItemType Directory -Force bin
if (Test-Path bin\llm-switcher.exe) { Move-Item -Force bin\llm-switcher.exe bin\llm-switcher.old.exe }
Copy-Item rust\target\release\llm-switcher.exe bin\llm-switcher.exe
node switch.mjs service install
```

A restart cuts the open requests of every client. To go back, delete `bin/llm-switcher` and install the service again.

The dashboard update pulls the JavaScript files and not the binary. Build and copy the binary again after an update that changes `rust/`.

An update restarts the Rust gateway only when `bin/llm-switcher` changed. The JavaScript files need no restart: the next admin action reads them.

## Where the two builds differ on purpose

- The goal check sends no contract-lab trace header.
- A Bifrost WebSocket event that is not JSON ends the turn as a stream error.
- A `model` that is not a string is refused: 400, or `response.failed` on the WebSocket.
- JSON nested deeper than 2,000 levels is refused. The limit protects the stack. The Node gateway stops at the size of its stack.
- The contract version stamp is the crate version and the modification time of the binary.
- A Codex WebSocket with more than 32 turns in the queue is closed with code 1013.
- An answer of more than 256 MB, or one stream event of more than 64 MB, ends as an error.
