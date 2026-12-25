#!/usr/bin/env bash
# The full gate. CI runs this same command. It stops at the first failure.
set -euo pipefail
cd "$(dirname "$0")/.."
tools=${CI_TOOLS_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/tokomotive-ci-tools}
reports=${CARGO_TARGET_DIR:-target}/reports
mkdir -p "$reports"
step() { printf '\n== %s\n' "$*"; }

step 'Pinned tools'
bash scripts/ci/install-tools.sh "$tools"
export PATH="$tools:$PATH"

step 'Gate tests'
python3 scripts/ci/test_gates.py

step 'Format'
cargo fmt --check

step 'Vulnerabilities'
python3 scripts/ci/audit_gate.py

step 'Licenses and sources'
cargo deny --locked --all-features check licenses bans sources
cargo about generate --locked --fail about.hbs -o "$reports/THIRD-PARTY-LICENSES.txt"

step 'Secrets in the files and in the history'
files=$(mktemp -d)
trap 'rm -rf "$files"' EXIT
git ls-files -z --cached --others --exclude-standard |
    while IFS= read -r -d '' file; do [[ -e $file ]] && printf '%s\0' "$file"; done |
    tar --null -T - -cf - | tar -xf - -C "$files"
gitleaks dir --no-banner --redact --config .gitleaks.toml "$files"
[[ $(git rev-parse --is-shallow-repository) == false ]] ||
    { echo 'The history is shallow, so it cannot be scanned.' >&2; exit 1; }
gitleaks git --no-banner --redact --config .gitleaks.toml --log-opts=HEAD .

step 'Clippy'
cargo clippy --all-targets --locked -- -D warnings

step 'Tests with coverage'
cargo llvm-cov --locked --no-report --no-fail-fast
cargo llvm-cov report --json --summary-only --output-path "$reports/coverage.json"
cargo llvm-cov report --cobertura --output-path "$reports/cobertura.xml"
python3 scripts/ci/coverage_gate.py "$reports/coverage.json"

step 'Release build'
cargo build --release --locked

step 'All checks passed'
