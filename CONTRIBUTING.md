# Contributing to ferric

Thank you for your interest. ferric is experimental early software, so its interfaces can still change. Open an issue before a large change, so that we can agree on the design first.

## Build and test

You need Rust 1.89 or later on macOS or Linux.

```sh
export CARGO_BUILD_JOBS=8
cargo build
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
```

`CARGO_BUILD_JOBS=8` is the project's limit (see `AGENTS.md`). Run all three checks before you open a pull request. CI runs the same checks with `--locked`.

The tests use fake `cargo` and `kache` scripts in temporary directories. They never run a real cargo build, and never touch `~/.ferric` or a real Kache store.

`AGENTS.md` has the full rules for people and coding agents. Read these parts before you change the code:
- **Signals:** every signal goes through `src/sig.rs`, and `tests/sig_guard.rs` checks this. Never signal pid -1, 0, 1, a negative pid or a made-up pid, also not in a test.
- **Deletion:** ferric records the decision and renames the data aside under the target's lease and Kache's `target-use.lock`. Then it releases both locks and deletes the aside copy. No build can reach that copy by name. Each destructive step uses a directory descriptor and checks the identity. Preview mode is the default. See [Target pruning](docs/pruning.md).
- **Tests:** commit tests only for the critical contracts that `AGENTS.md` lists. Prove other changes with local tests that you do not commit (`tests/scratch/` is git-ignored).

## Pull requests

- Keep each pull request to one change.
- Write the commit subject in the imperative mood, at most 83 characters, with no period at the end. In the body, say why you made the change.
- Say in the pull request how you tested the change, and on which OS.
- CI must pass. A maintainer reviews every pull request before it merges.

## CI

`.github/workflows/ci.yml` has one job, **Linux (fmt, clippy, test)**. It runs on GitHub-hosted `ubuntu-latest` for every pull request and every push to `main`, and it needs no secrets. The project uses no self-hosted runners. The macOS-only features (prune apply, the scan monitor, the dyld watchdog) are tested only on a maintainer's machine, so say in your pull request when you ran the tests on macOS.

## Security

Do not report security problems in public issues. See `SECURITY.md`.
