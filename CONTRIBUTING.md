# Contributing to winpilot

Thanks for helping. Bug reports, ideas and pull requests are all welcome.

## Before you start

- For anything bigger than a small fix, open an issue first so we can agree on the approach.
- winpilot controls a real PC. Changes to safety (the confirm popup, Esc twice, the block list,
  the action log) get extra review; please explain why the change is safe.

## Build

You need Windows 10 or 11, Rust (MSVC toolchain) and the Visual Studio Build Tools with the
C++ workload and a Windows SDK.

```
cargo build -p winpilot-mcp
cargo build -p winpilot-gui
```

## Test

```
cargo clippy --workspace --all-targets
cargo test --workspace                                        # unit tests
cargo test -p winpilot-core -- --ignored --test-threads=1     # desktop tests
```

The desktop tests open their own throwaway window and use the real keyboard and mouse for a few
seconds; don't touch them while they run.

When testing by hand, use windows you opened for the test, never ones with real work in them.

## Pull requests

- Keep each pull request to one change, with tests where it makes sense.
- Clippy must be clean and the tests must pass.
- Commit messages: short, 1 to 3 lines.
- Never commit API keys, personal paths or other private details.

By contributing, you agree that your work is released under the MIT license.
