# Port of LLM Switcher to Rust

Goal: less memory on a small server. The gateway and Blindfold become **one binary and one process** that listens on 3456 and 3457.

Each part goes into service when the checks below pass. The interceptor goes first: the Node gateway starts the Rust binary as its child process. The gateway itself changes in one step, when all of its modules are ported.

## Status

| Part | State | Proof |
| --- | --- | --- |
| `blindfold/blindfold.mjs`, `wsframe.mjs` | In service: `rust/src/blindfold/`, `rust/src/wsframe.rs` | The full Node test suite, a load test and real Claude Code and Codex sessions, see below |
| `toolvocab.mjs` | Ported: `rust/src/toolvocab.rs` | `tests/rust-parity.test.mjs`, 27,000 random cases |
| `formats.mjs`, `compaction.mjs`, `upstream-stream.mjs` | Ported: `rust/src/formats/`, `rust/src/compaction.rs`, `rust/src/sse.rs` | `tests/rust-formats.test.mjs`, 34,500 random requests, histories, streams, answers and summaries without a difference |
| The request path of `proxy.mjs`: `/v1/*`, the Codex WebSocket, `/v1internal:*`, with `idle*.mjs`, `goalcheck*.mjs`, `windows.mjs` and `contract.mjs` | Next | Run the `*.e2e` test files against the binary |
| Blindfold inside the gateway process | Open | Then the child process goes away |
| The admin API that writes `config.json`, the catalog, the update, and `switch.mjs` | Stay in Node | The gateway starts them for one action, so they hold no memory, and the write rules of `state.mjs` have one copy |

Checked 2026-12-28:

- The full Node test suite with the Rust interceptor passes.
- Claude Code 2.1.358 (a tool call, a stream) and Codex 0.160.1 (WebSocket, a tool call) finish their tasks through both builds. Codex used an API key: a ChatGPT sign-in is not tested.
- Load: 24 clients in parallel for 60 s, bodies of 20 KB and 3 MB, one client in five leaves in the middle of a stream.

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

## How to check

```sh
cd rust && cargo test && cargo build --example parity && cargo build && cd ..
node --test tests/rust-parity.test.mjs tests/rust-formats.test.mjs
LLM_SWITCHER_BLINDFOLD_BIN=$PWD/rust/target/debug/llm-switcher node --test tests/blindfold*.test.mjs
cd rust && cargo build --release --locked --target x86_64-unknown-linux-musl
```

The `rust` job of `.github/workflows/test.yml` runs these checks on every push.

## Rules of the port

- Port a pure module with a parity test: the same seeded inputs go to the Node function and to `rust/examples/parity.rs`.
- Test a process with the existing Node tests. `tests/interceptor.mjs` chooses the build under test.
- One thread (`current_thread`) and a static musl build: both keep the idle memory low.
- `aws-lc-rs`, not `ring`: Node also offers post-quantum key exchange, and `ring` does not.

## Put the interceptor into service

The gateway starts the binary that `LLM_SWITCHER_BLINDFOLD_BIN` names. It starts the Node interceptor when the variable is not set or the file is gone.

```sh
sudo install -D -m 755 rust/target/x86_64-unknown-linux-musl/release/llm-switcher /opt/llm-switcher-rust/llm-switcher
mkdir -p ~/.config/systemd/user/llm-switcher.service.d
printf '[Service]\nEnvironment=LLM_SWITCHER_BLINDFOLD_BIN=/opt/llm-switcher-rust/llm-switcher\n' > ~/.config/systemd/user/llm-switcher.service.d/rust-interceptor.conf
systemctl --user daemon-reload && systemctl --user restart llm-switcher
```

A restart cuts the open requests of every client. To go back, delete the drop-in file and do the last line again.
