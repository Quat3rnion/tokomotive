# Project guidance

- Read the project README if one is present.
- Find the build and test commands in the project documentation and configuration. Run the checks that apply to your change.
- Update this file when you verify lasting project guidance that is not already documented. Record the verified commands or link to the documents that maintain them.

## Verified commands

- Full gate, the same as CI: `scripts/check.sh` (CONTRIBUTING.md, "What the check
  runs"). For a fast check of one change: `cargo test --locked --test NAME`, then
  `cargo clippy --all-targets --locked -- -D warnings`, then `cargo fmt --check`.
- Tests of the gate scripts: `python3 scripts/ci/test_gates.py`.
- Browser checks of the shared dashboard scripts:
  `cargo test --locked --test audit_shell -- --include-ignored`. Set `NODE_PATH`
  to a directory that has `playwright-core`. Chromium must be installed.
- Other browser tests: `node tests/hooks_ui.browser.cjs`,
  `node tests/exporters_ui.browser.cjs`, `node tests/live_ledger.browser.cjs`.
  Set `TMPDIR`. They start `target/debug/tokomotive`; the first two also read
  `TOKOMOTIVE_BINARY`.
- Screenshots: `scripts/screenshots/run.sh` (INSTALL.md, "Screenshots"). Use
  `--out DIRECTORY` for a trial that does not change `docs/images`.

## Rules that are easy to miss

- `main` on GitHub changes only through a pull request with a passing `check`
  job, as a merge commit. The private mirror gets the same commit after that. Do
  not merge on the mirror.
- Use pure Rust crates. Do not add a crate that needs a C library if there is a
  pure Rust alternative.
- Ask the owner before you change `ci/security-exceptions.toml` or lower the
  floor in `ci/coverage-policy.json`. For a release, see CONTRIBUTING.md.
- Do not pass `--include-ignored` to `tests/pagination.rs`. Its ignored test
  `visual_fixture` serves a fixture until you stop it, so the run never ends.
- The dashboard conventions are in the comment at the top of
  `templates/base.html`: form errors, save messages, confirmations, pickers,
  card tables, CSS tokens and the copy sheet. Read it before you change a
  template or a handler in `src/web/`.
- The pre-push hook (`.githooks/pre-push`) refuses a push when a commit that
  changes the web surface is not an ancestor of a commit that changes
  `docs/images`. A merge commit counts as such a change. Commit the new
  screenshots after the merge commit, not before it.
- Migration numbers have gaps: after 0041, only 0044 and 0047 exist. sqlx 0.8
  applies a missing lower number on a database that already has a higher one:
  0038 was applied in production after 0047.
- A Provider preset gives the models.dev identity only on a host of that
  preset. A test that needs this identity for a mock Provider must set
  `models_dev_providers.api` to the mock URL. `UPDATE providers SET preset=...`
  does not give the identity on `127.0.0.1`.
- These tests depend on timing and can fail when the machine is busy:
  `response_cache` (semantic tests) and `batches` (`contended_batch_...`).
  Run the file again alone before you look for a cause.
- A checkout below `/arboretum` does not build while `/arboretum/Cargo.toml`
  exists: cargo takes that file as the workspace root. Add a `[workspace]` line
  at the end of the checkout's `Cargo.toml` for the build, and do not commit it.
