# Contributing to rquickshare

Thanks for wanting to help. rquickshare is Google Quick Share for Windows 11
and Linux (macOS builds too), developed at
[asulwer/rquickshare](https://github.com/asulwer/rquickshare). It started as a
fork of rquickshare by Martin André.

## Open an issue first, then a pull request

**Every pull request needs an issue that was opened and agreed on first.**

1. **Open an issue** describing the bug or the change you want to make. For a
   bug, include what you did, what happened, your OS and phone, and the log
   if you have it (`%LOCALAPPDATA%\dev.mandre.rquickshare\logs\rquickshare.log`
   on Windows, `~/.local/share/dev.mandre.rquickshare/logs/rquickshare.log` on
   Linux).
2. **Wait for a reply** on the issue. This is where we agree whether the
   change is wanted and how it should work, before anyone spends time on code.
3. **Then open a pull request** that links the issue, with `Closes #<number>`
   in its description.

A pull request without an agreed issue will be closed, however good the code
is. That includes small fixes, documentation and CI changes.

Keep each pull request to one change. Something large is easier to review, and
more likely to be merged, as a series of smaller pull requests agreed on the
issue first.

## Before you open the pull request

- **Target `master` on asulwer/rquickshare.** GitHub still lists this
  repository as a fork of Martichou/rquickshare, so check the base repository
  on the pull request page.
- **Run the same checks CI runs**, and make sure they pass:

  ```sh
  cargo fmt --all --check
  cargo clippy --workspace --all-features --all-targets -- -D warnings
  cargo test --workspace --all-features
  cd app/main && pnpm lint && pnpm ts-check && pnpm vitest run
  ```

- **Say how you tested it**: which OS, which phone, and what you sent or
  received. Most of this project can only be checked against a real phone.

## How the code is written

- **No warnings, and never silence one.** Fix the cause instead of adding
  `#[allow(...)]`, `let _ = ...` to discard a value, `_`-prefixed names, or
  `eslint-disable` / `@ts-ignore`. Code for one platform goes behind `#[cfg]`.
- **Wait on events, not timers.** No fixed sleeps, polling loops or retries in
  place of waiting for the thing that actually changes. If something truly
  needs a bound, the comment says which missing event it stands in for.
- **Stable Rust only.** No nightly features.
- **Treat everything a phone or LAN host sends as hostile.** Bound every
  buffer, never `unwrap()` or index on peer data, and don't act on a transfer
  before the user has accepted it.
- **New dependencies come from crates.io or npm releases,** not from forks or
  git branches.
- **American English** in code, comments, docs and pull requests. Comments say
  why, not what.
- **Commit subjects follow the history**: `fix(ble): ...`, `feat: ...`,
  `docs: ...`, `ci: ...`, `chore(deps): ...`. The pull request title becomes
  the release note, so write it for users.
- **Don't change version numbers.** Releases stamp them.

## License

By contributing, you agree that your contribution is licensed under the
[GNU General Public License v3.0](LICENSE), like the rest of the project, with
the [additional terms](ADDITIONAL-TERMS.md) that require modified versions to be
marked as unofficial. Start a new source file with the same comment about those
terms that the existing ones have.
