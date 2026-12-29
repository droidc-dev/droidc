# Copilot instructions for droidc

droidc is a Rust engine that runs unmodified bootc container images on Android (and Linux) under
proot, without root. Selkie (droidc-dev/selkie, Kotlin) is the Android app that ships it. The
contract is `docs/design-mvp.md`; Selkie parses the CLI output and NDJSON events it defines.

Before you start, read the parts of `docs/` and `docs/design/` that cover the code you're changing
(for example `docs/design/systemd-standin.md` for launching Rookery, `docs/systemd-on-proot.md` for
supervise), and follow what they specify.

## Workspace

- `crates/droidc`: the engine and CLI (pull, verify, unpack, deploy, rollback, supervise, session).
- `crates/droidc-verify`: offline cosign signature verification against a trust policy.
- `rookery`, the systemd stand-in (unit loading without cgroups or namespaces), is not in this
  workspace: it lives in [droidc-dev/rookery](https://github.com/droidc-dev/rookery) and
  `crates/droidc` pins it by git `rev`. Its design is in that repository's
  [`docs/design.md`](https://github.com/droidc-dev/rookery/blob/main/docs/design.md); how droidc
  launches it is in `docs/design/systemd-standin.md`. Change rookery there, then bump the pin here.
- `crates/cgshim`, `crates/ifshim`, `crates/usbshim`, `crates/procshim`, `crates/bufshim`: glibc `LD_PRELOAD` shims
  for the guest. Keep `unsafe` inside their `ffi` modules and the logic in safe, unit-tested Rust.
- `fuzz/`: cargo-fuzz targets, run nightly. `tests/`: integration scripts used by CI.

## Before you push

Run these from the repository root and fix what they report:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Some tests need `proot`, `pipewire`, `pipewire-bin`, `wireplumber`, `dbus-daemon` and `dbus-broker`
installed, as `ci.yml` does. If you touch the static musl build or the shims, also build them the way
the `build` job in `.github/workflows/ci.yml` does (`cargo zigbuild`). If you touch Android code
paths, check the `android` job's `cargo ndk` build. CI also runs integration tests on x86_64 and
aarch64, CodeQL, and the `qa.yml` gates (Clippy pedantic, cargo-deny, cargo-machete, coverage
compared against main, actionlint and zizmor), plus mutation testing on changed lines.

## Pull requests

- The PR title must be a Conventional Commit, such as `fix(supervise): keep the user bus socket`.
  Squash merges use the title as the commit, and semantic-release reads it. Allowed types: build,
  chore, ci, docs, feat, fix, perf, refactor, revert, style, test.
- One issue per session and per PR. Don't add unrelated fixes, even small ones; open or mention a
  separate issue instead.
- Before you start, check the open PRs for one that already fixes the same root cause. If several
  issues share one cause, fix it once and list every issue it closes (`Fixes #1, fixes #2`).
- For a tracking issue (one that lists several pieces of work, such as the nightly mutation report),
  write `Part of #N`, not `Fixes #N`, so the issue stays open until all of it is done.
- In a PR that adds tests for missed mutants, list which mutants each new test kills (file, line
  and mutation, as cargo-mutants prints them) and which ones are still missed.
- Keep the PR a draft until CI passes.
- Main only changes through the merge queue, so leave merging to the maintainers.

## Rules for the code

- Follow existing Linux standards wherever possible, such as the XDG Base Directory spec (for
  example `$XDG_DATA_HOME/droidc` as the default root, `$XDG_RUNTIME_DIR` for sockets) and the FHS
  and LSB.
- Never weaken a CI, lint, coverage or test gate to get a green run: don't skip, ignore or delete
  tests, don't add `#[allow]` to silence a lint without a reason in a comment, don't lower the
  coverage tolerance and don't flip `ENFORCE` in the workflows.
- Pin new GitHub Actions to a full commit SHA with the version in a comment, like the existing ones.
- New dependencies must pass `deny.toml`. Renovate handles version bumps, so don't bump unrelated
  dependencies in a PR.
- Add or update tests with every behaviour change, and update `docs/` when the contract changes.
