# Port of LLM Switcher to Rust

Goal (owner, 2026-12-28): less memory on a 4 GB VPS. The gateway and Blindfold become **one binary and one process** that listens on 3456 and 3457. intact follows after this port runs well.

The Node build stays in service until the Rust build gives the same results. There is one cutover, for the whole gateway.

## Status

| Part | State | Proof |
| --- | --- | --- |
| `blindfold/blindfold.mjs`, `wsframe.mjs` | Ported: `rust/src/blindfold/`, `rust/src/wsframe.rs` | The four interceptor test files pass on both builds, 25 of 25 |
| `toolvocab.mjs` | Ported: `rust/src/toolvocab.rs` | `tests/rust-parity.test.mjs`, 27,000 random cases |
| `formats.mjs`, `compaction.mjs`, `upstream-stream.mjs` | Next | |
| `proxy.mjs`, `state.mjs` (the parts the gateway uses), `windows.mjs`, `catalog.mjs`, `contract.mjs`, `goalcheck*.mjs`, `idle*.mjs` | Open | Run the `*.e2e` test files against the binary |
| Blindfold inside the gateway process | Open | Then `blindfold.json`, the identity probe, `/_control/active-tools` and the child process go away |
| `switch.mjs` and the other commands | Last | They do not stay in memory |

Measured 2026-12-28, 40 requests through each interceptor: the Rust build holds 6.7 MB, the Node build 71 MB. Status codes were equal on seven real addresses of Anthropic, OpenAI, ChatGPT and GitHub.

## How to check

```sh
cd rust && cargo test && cargo build --example parity && cargo build && cd ..
node --test tests/rust-parity.test.mjs
LLM_SWITCHER_BLINDFOLD_BIN=$PWD/rust/target/debug/llm-switcher node --test tests/blindfold*.test.mjs
cd rust && cargo build --release --locked --target x86_64-unknown-linux-musl
```

## Rules of the port

- Port a pure module with a parity test: the same seeded inputs go to the Node function and to `rust/examples/parity.rs`.
- Test a process with the existing Node tests. `tests/interceptor.mjs` chooses the build under test.
- One thread (`current_thread`) and a static musl build: both keep the idle memory low.
- `aws-lc-rs`, not `ring`: Node also offers post-quantum key exchange, and `ring` does not.

## Cutover

Claude Code sessions on the VPS go through port 3457, so a restart cuts their open requests. Keep the Node unit file for the rollback.
