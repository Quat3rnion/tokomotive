# Contribute to Tokomotive

## Make a change

1. Write a test that fails because the behavior is missing or wrong.
2. Add the smallest change that makes the test pass.
3. Run `scripts/check.sh`. CI runs the same command.
4. Add a line to "Unreleased" in [CHANGELOG.md](CHANGELOG.md) if a user can see
   the change. Name and link the related issue if there is one.
5. Open a pull request. The `check` job must pass. Pull requests go into `main`
   as merge commits.

If you change the dashboard, set `git config core.hooksPath .githooks` and make
the screenshots again. See "Screenshots" in [INSTALL.md](INSTALL.md).

Use [Conventional Commits](https://www.conventionalcommits.org), for example
`fix(models): keep the token limits after a Sync`.

## What the check runs

`scripts/check.sh` runs on Linux x86_64. It needs `rustup`, Python 3.11 or newer,
Node.js, a C compiler, `curl` and a full Git history. It downloads the other tools at fixed
versions and compares their checksums. The browser tests are not part of it: see
[INSTALL.md](INSTALL.md).

It checks the format, Clippy, the tests, the line coverage, the release build,
known vulnerabilities, licenses, and secrets in the files and in the history.

- **Coverage:** the floor is in [ci/coverage-policy.json](ci/coverage-policy.json).
  It is 90% of lines. Stable Rust does not measure branches, so there is no
  branch floor.
- **Vulnerabilities:** an exception in
  [ci/security-exceptions.toml](ci/security-exceptions.toml) has an owner and an
  expiry date. The check fails after that date.

The owner must approve a lower coverage floor, a new exclusion, a new or longer
exception, and the removal of a check. Give the reason in the pull request.

## Make a release

Tokomotive uses [Semantic Versioning](https://semver.org). Before 1.0.0, a minor
version can contain a breaking change.

1. In a pull request, set `version` in `Cargo.toml`, run `cargo check` to update
   `Cargo.lock`, and move the "Unreleased" text in the changelog to a section
   `## X.Y.Z - YYYY-MM-DD`. Merge it.
2. Push the tag `vX.Y.Z` on that merge commit. The Release workflow runs the
   checks, builds the binaries, tests the container image and makes a draft
   release.
3. Examine the draft on GitHub and publish it.
4. Start the "Publish image" workflow with the tag. It pushes
   `ghcr.io/quat3rnion/tokomotive:X.Y.Z` and moves `latest`.
