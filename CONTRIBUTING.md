# Contributing

## Build & test

```
cargo build
cargo build --features test-support --tests
cargo test --features test-support
```

`cargo test` exercises the default production configuration. Use `--features test-support` for the full suite. This enables the loopback test clients and fault injection used by integration tests. Keep this feature disabled in release artifacts.

### Terminal and Agent checks

On POSIX, run the CLI under a real PTY and a separate tmux server. The tmux
tests use a private socket and a local SSH fixture, not the current session
or a configured remote. Install tmux to avoid skipping these tests. Install
`jsonschema` 4 or newer for validation against the [event schema](docs/ablation/bcmr-events.schema.json).

```sh
cargo build --locked --features test-support
export BCMR="${CARGO_TARGET_DIR:-target}/debug/bcmr"
python3 tests/terminal_ux_test.py
python3 tests/tmux_inline_test.py
python3 tests/json_contract_test.py
```

Check both the live pane and scrollback after completion. A 100% progress
frame is not proof of publication or verification. Compare the final result,
exit code and files on disk. When resizing, wait for the PTY size seen by
the child, not just tmux's pane dimensions. For `status ID --watch`, verify
that stopping the watcher leaves the worker running and its log intact.

### Integrity stress test

For a longer POSIX integrity run, install `jsonschema` 4 or newer in a
Python 3.9+ environment and test the binary that will ship.

```sh
cargo build --locked --release
python3 tests/stress_transfer.py "${CARGO_TARGET_DIR:-target}/release/bcmr"
```

The [stress script](tests/stress_transfer.py) uses fresh temporary directories.
It changes one byte without changing the size or modification time, checks
the result of `check -rV` and exercises SIGINT and SIGTERM after partial
publication. Use `--cases 0` for interrupts only or `--interrupts 0` for the
directory tests. Keep assertions enabled.

## Lint & format

CI runs both:

```
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --features test-support -- -D warnings
cargo fmt --check
```

The `--all-targets` run also lints test and bench code. Both must be green.

## Comments

Add comments only when a competent reader would form a wrong mental model without them. Delete otherwise. This is strict — the codebase has been swept multiple times. Common anti-patterns:

- `//` describing what the next line already says
- File-level `//!` that restates the filename
- `///` above self-named items (`pub const AUTH_HELLO_TAG`, `pub fn connect`)
- "mirrors X on the server" pointers — grep suffices
- Performance numbers that rot

High-value exceptions: cryptographic invariants, magic errno cross-platform values, hand-rolled wire byte layouts, ordering constraints the type system can't express.

## PR flow

1. Branch from `main`
2. Push and open PR via `gh pr create`
3. Wait for both OS runners (ubuntu + windows) to go green
4. Squash-merge with the PR auto-delete flag

## Running benches and fuzz targets

Benches use the `test-support` feature via `cargo run --example` or `cargo bench`. The `fuzz/` directory requires nightly + `cargo-fuzz`; see `fuzz/README.md`.
