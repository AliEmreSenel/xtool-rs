# Contributing

Thanks for helping. Bug reports, compatibility reports for real projects and
pull requests are all welcome.

## Before you start

- For anything larger than a small fix, open an issue first so the approach
  can be agreed before you spend time on it.
- Security problems go through [SECURITY.md](SECURITY.md), not public issues.

## Building and checking

```sh
cargo build --locked
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

CI runs the same checks on every pull request. Tests that need a Swift
toolchain, an installed Darwin SDK, an Xcode archive or a device return early
when those are absent; run them with `-- --nocapture` to see what was skipped.
If your change affects behavior on a device, say in the pull request what you
tested and on which iOS version.

## Pull requests

- Keep each pull request to one logical change, with tests for new behavior.
- Write commit messages that say what changed and why.
- Update the README or `docs/` when you change a command or its output.

## What not to include

- Apple software: SDK headers, frameworks, binaries, disk images, or code or
  data copied out of Apple's tools. Format and protocol facts needed for
  interoperability are fine; copied Apple code is not.
- Code from other projects unless its license is compatible with
  GPL-3.0-or-later and you keep its copyright and license notices.
- Personal data in fixtures, logs or docs: UDIDs, ECIDs, serial numbers, team
  IDs, Apple Account names, tokens or keys.

## License

By contributing, you agree that your contribution is licensed under the
GNU General Public License, version 3 or (at your option) any later version,
the same license as the rest of the project, and that you have the right to
submit it under that license.
