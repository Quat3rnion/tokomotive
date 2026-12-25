#!/usr/bin/env bash
# Install the pinned check tools for Linux x86_64 in DIRECTORY.
set -euo pipefail
dir=${1:?usage: install-tools.sh DIRECTORY}
[[ $(uname -sm) == 'Linux x86_64' ]] || { echo 'The pinned tools are for Linux x86_64 only.' >&2; exit 1; }
mkdir -p "$dir"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

install_tool() { # name version sha256 url
    local name=$1 stamp="$dir/.$1-$2-$3"
    [[ -x $dir/$name && -e $stamp ]] && return
    curl --proto '=https' --retry 3 -fsSL "$4" -o "$work/$name.archive"
    echo "$3  $work/$name.archive" | sha256sum --check --quiet
    mkdir "$work/$name"
    tar -xzf "$work/$name.archive" -C "$work/$name"
    install -m 755 "$(find "$work/$name" -type f -name "$name")" "$dir/$name"
    touch "$stamp"
    echo "installed $name $2"
}

gh=https://github.com
install_tool gitleaks 8.30.1 551f6fc83ea457d62a0d98237cbad105af8d557003051f41f3e7ca7b3f2470eb \
    $gh/gitleaks/gitleaks/releases/download/v8.30.1/gitleaks_8.30.1_linux_x64.tar.gz
install_tool cargo-deny 0.22.3 f035cdae94653ba549241b4ef9e442b35649e9f7f5c1ee462381571763a9ff8c \
    $gh/EmbarkStudios/cargo-deny/releases/download/0.22.3/cargo-deny-0.22.3-x86_64-unknown-linux-musl.tar.gz
install_tool cargo-about 0.9.3 3ad1e94ea1e63d69d1961f4fb15ccbbe9575d906111f96d2cb4dce6df48f71b4 \
    $gh/EmbarkStudios/cargo-about/releases/download/0.9.3/cargo-about-0.9.3-x86_64-unknown-linux-musl.tar.gz
install_tool cargo-audit 0.23.0 4f01c74ed84b2dffd0b1d37012a62cdf2a92c96e25bdf8eec7fcc0d4d3eb7811 \
    $gh/rustsec/rustsec/releases/download/cargo-audit/v0.23.0/cargo-audit-x86_64-unknown-linux-musl-v0.23.0.tgz
install_tool cargo-llvm-cov 0.9.4 bbb821cd0a04d712d80a667724b86139373fdf534e51cdbf158ece6d90613267 \
    $gh/taiki-e/cargo-llvm-cov/releases/download/v0.9.4/cargo-llvm-cov-x86_64-unknown-linux-musl.tar.gz
