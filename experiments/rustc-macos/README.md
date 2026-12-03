# Building rustc with Elastic Build (macOS only)

This experiment uses Elastic Build's durable action queue and local worker to
compile a `rust-lang/rust` stage-1 compiler and then run the full stage-1 test
suite. It is deliberately macOS-only.

Expected host profile:

- macOS on Apple Silicon
- Xcode Command Line Tools
- Homebrew LLVM 23 (`brew install llvm@23`)
- 32 GiB RAM recommended
- at least 50 GiB free disk for the source, stage0/stage1 compiler, and tests
- Rust stable/nightly available for building the Elastic Build server

The heavy work is **not** run by `cargo` directly. It is submitted as two
Elastic Build actions:

1. `rustc-build`:
   `./x.py build --stage 1`
2. `rustc-tests`:
   `./x.py test --stage 1 --no-fail-fast`

The server writes the build and test logs into the rustc checkout:

```text
elastic-build-rustc.log
elastic-build-rustc-tests.log
```

## 1. Prepare rustc

```bash
git clone --depth 1 https://github.com/rust-lang/rust.git ~/rustc-elastic-build
cd ~/rustc-elastic-build
git submodule update --init --depth 1 library/backtrace src/tools/cargo
```

`src/llvm-project` does not need to be checked out; the experiment uses
Homebrew LLVM 23 through `llvm-config`. The config sets `llvm.link-shared = true`
because Homebrew's LLVM is shared and depends on the Homebrew z3 dylib.

Copy `rustc-config.toml` to the checkout root as `config.toml`, replacing the
LLVM path if necessary:

```bash
sed "s#@LLVM_CONFIG@#/opt/homebrew/opt/llvm@23/bin/llvm-config#" \
  experiments/rustc-macos/rustc-config.toml > ~/rustc-elastic-build/config.toml
```

## 2. Start Elastic Build

From the Elastic Build repository:

```bash
cargo build -p elastic-server
./target/debug/elastic-server --config experiments/rustc-macos/elastic-server.toml
```

The server listens on `127.0.0.1:17890` by default. The config file is an
example; adjust `data_dir` for your machine. The important settings are:

- local worker enabled
- build profile `release` and optimization `3` by default
- `max_concurrent_actions = 10`
- per-action timeout 6 hours
- GC/monitor disabled during the experiment
- large cache/trash limits

## 3. Run the experiment

```bash
ELASTIC_SERVER=http://127.0.0.1:17890 \
RUSTC_SRC=$HOME/rustc-elastic-build \
python3 experiments/rustc-macos/orchestrate.py
```

Or use the wrapper, which builds/starts/cleans up the server for you:

```bash
RUSTC_SRC=$HOME/rustc-elastic-build \
experiments/rustc-macos/run.sh
```

The orchestration script:

- computes a source/config LLVM identity and includes it in the action inputs;
- submits the stage-1 build as a generic Elastic Build action;
- polls the action until success;
- verifies the built `stage1/bin/rustc -Vv`;
- submits the full stage-1 test suite as another action;
- reports the action IDs, result artifact and logs.

## Notes

- This is a **macOS-only** experiment. It uses Apple's linker and `/bin/sh`.
- Running the complete rustc test suite can take a long time and may require
  additional host tools depending on the tests (for example LLVM utilities).
- The actions are persistent in SQLite; if the server restarts, queued work is
  still present. A running action that times out is retried according to
  `max_action_retries`.
- If the linker reports `library 'libz3.dylib' not found`, make sure the rustc
  `config.toml` has `[llvm] link-shared = true` and the action environment
  contains `LLVM_LINK_SHARED=1` (the orchestrator sets it).
- The action defaults to Elastic Build profile `release` and optimization `3`;
  those values are part of the action key, not rustc's own compiler flags.
- The rustc checkout template explicitly builds an optimized compiler with
  `[rust] optimize = true`, `debug = false`. For a debug compiler change those
  values to `optimize = false`, `debug = true`, `debug-assertions = true`,
  `incremental = true` before submitting; the config checksum makes it a new
  action instead of reusing the release cache.
- The stage-1 compiler binary is cached as an Elastic Build artifact. The full
  rustc build directory is intentionally not uploaded as one giant bundle.
- The server data directory is separate from the rustc checkout; do not commit
  it.
