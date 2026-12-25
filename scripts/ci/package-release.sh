#!/usr/bin/env bash
# Build, test and pack one static Linux binary. The archive goes to dist/.
# Usage: package-release.sh TARGET THIRD-PARTY-LICENSES.txt
set -euo pipefail
target=${1:?missing target}
licenses=$(realpath "${2:?missing third-party license file}")
cd "$(dirname "$0")/../.."
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
name=tokomotive-$version-$target
binary=${CARGO_TARGET_DIR:-target}/$target/release/tokomotive
work=$(mktemp -d)
pid=
cleanup() { [[ -z $pid ]] || kill "$pid" 2>/dev/null || true; rm -rf "$work"; }
trap cleanup EXIT

cargo build --release --locked --target "$target"
if readelf -d "$binary" | grep NEEDED; then
    echo 'The binary is not static.' >&2
    exit 1
fi

port=${SMOKE_PORT:-18787}
"$binary" --listen "127.0.0.1:$port" --database "sqlite://$work/smoke.db" >"$work/log" 2>&1 &
pid=$!
curl --retry 20 --retry-delay 1 --retry-connrefused -fsS "http://127.0.0.1:$port/healthz" >/dev/null ||
    { cat "$work/log" >&2; exit 1; }
kill -0 "$pid" || { cat "$work/log" >&2; exit 1; }

mkdir -p "$work/$name" dist
install -m 755 "$binary" "$work/$name/tokomotive"
install -m 644 config.example.toml INSTALL.md CHANGELOG.md LICENSE-APACHE LICENSE-MIT \
    assets/fonts/OFL.txt "$work/$name/"
install -m 644 "$licenses" "$work/$name/THIRD-PARTY-LICENSES.txt"
tar --owner=0 --group=0 --numeric-owner --sort=name -C "$work" -czf "dist/$name.tar.gz" "$name"
echo "dist/$name.tar.gz"
