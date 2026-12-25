# Contributing to Resonance

Resonance is a native desktop music player written in Rust with [GPUI](https://github.com/zed-industries/zed/tree/main/crates/gpui). This file covers how to get a change into `main`.

## Before you start

- Open an issue first for a new feature or anything larger than a bug fix, so the approach can be agreed before you write code.
- Keep one change per pull request. A fix and a refactor of the same file belong in two pull requests.
- By contributing you agree that your work is licensed under the GPLv3, the same as the rest of the project.

## Set up

You need Rust `1.100.1` installed through [rustup](https://rustup.rs/) (`rust-toolchain.toml` selects it automatically), a C/C++ toolchain, CMake for `whisper.cpp`, and on Linux the GPUI system libraries (X11 or Wayland development headers). macOS 12 or newer, Linux and Windows are supported; macOS is the primary target.

```bash
cargo run                  # development build
cargo build --release      # release build
cargo test                 # unit and headless UI tests
scripts/test-all.sh        # also runs the network and snapshot tests
```

The headless UI tests render views without opening a window and write snapshots to `target/snapshots/`.

## Branches and commits

Branch off `main` and name the branch after the work:

- `feat/<short-name>` for a feature
- `fix/<short-name>` for a bug
- `chore/<short-name>` for tooling, CI, dependencies and docs

Commits use [Conventional Commits](https://www.conventionalcommits.org/), matching `git log`:

```
fix(profile): read one identity everywhere
feat(gpui): update the player on macOS and Linux
ci(gpui): run the tests on the release build
```

Use a lowercase summary with no trailing period. Add a scope in parentheses when the change lives in one area, such as `player`, `lyrics`, `innertube`, `soundcloud`, `settings` or `gpui`. Format the pull request title the same way.

## Checks before opening a pull request

| Touched | Run |
| --- | --- |
| Any Rust code | `cargo test` |
| Network, streaming or snapshots | `scripts/test-all.sh` |
| Visible UI | the app itself, with a screenshot or short recording in the pull request |

Say in the pull request what you ran and what you could not run. A platform you did not build on should be named rather than assumed.

## Pull requests

- Describe the behaviour after the change and why it was needed, not a file list.
- Call out anything a reviewer should look at closely: a new dependency, a settings or data format change, a migration, or a change users will notice.
- Keep formatting-only changes out of the pull request unless the formatting is the change.

## Releases

Releases are cut by the maintainers by running `.github/workflows/resonance-release.yml`. Do not bump the version in `Cargo.toml` or push release tags in a pull request.

## Code

- Match the code around you: structure, naming, error handling and comments.
- Prefer the standard library or an existing dependency over a new crate. A new dependency needs a reason in the pull request.
- User-facing text lives under `assets/locales/`; add new keys to every locale file.
- Keep network, audio and storage work out of the widget code where the existing modules already separate them.
