# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 James David Clarke
#
# Prepares a Linux or macOS job of .gitlab-ci.yml: Rust, Trunk and the Tauri
# CLI. To be sourced, because it sets PATH:
#
#   source ci/tools.sh [tests]
#
# With `tests` come Node.js and Go too, which some tests drive and skip
# themselves without. Everything goes to a directory next to the checkout, which
# the runners keep between jobs: only the first job downloads it, and nothing
# needs an administrator.

# Trunk's and Tauri's versions are those of ci/windows-tools.ps1 and README.md.
TRUNK_VERSION=0.22.2
TAURI_VERSION=2.12.1
NODE_VERSION=22.24.0
GO_VERSION=1.27.5

tools="$CI_BUILDS_DIR/quark-tools"
export RUSTUP_HOME="$tools/rustup" CARGO_HOME="$tools/cargo"
export PATH="$CARGO_HOME/bin:$PATH"
if [ "$(uname -s)" = Linux ]; then
  # Trunk and Tauri keep what they download here; the container forgets its own.
  export XDG_CACHE_HOME="$tools/cache"
fi
mkdir -p "$CARGO_HOME/bin"

# A build directory only ever grows. Start afresh before it fills the disk.
if [ -d target ] && [ "$(du -sk target | cut -f1)" -gt $((25 * 1024 * 1024)) ]; then
  echo "The build directory is over 25 GiB: starting afresh."
  rm -rf target
fi

# Unpacks an archive whose checksum is known, once.
unpack() { # name-version directory url sha256 [tar option]
  if [ -e "$tools/$1.done" ]; then return 0; fi
  echo "Installing $1"
  (
    set -e
    archive="$(mktemp)"
    curl -fsSL --retry 5 -o "$archive" "$3"
    if command -v sha256sum >/dev/null; then sum=$(sha256sum "$archive"); else sum=$(shasum -a 256 "$archive"); fi
    if [ "${sum%% *}" != "$4" ]; then
      echo "The checksum of $3 is ${sum%% *}, not $4." >&2
      exit 1
    fi
    mkdir -p "$2"
    case "$3" in
      *.zip) unzip -qo "$archive" -d "$2" ;;
      *) tar -xzf "$archive" -C "$2" ${5:-} ;;
    esac
    rm -f "$archive"
    touch "$tools/$1.done"
  )
}

if ! [ -x "$CARGO_HOME/bin/rustup" ]; then
  curl -fsSL --retry 5 https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none --no-modify-path
fi
# The current stable; the components are in rust-toolchain.toml.
rustup --quiet toolchain install
rustup --quiet update --no-self-update stable

trunk_url="https://github.com/trunk-rs/trunk/releases/download/v$TRUNK_VERSION"
tauri_url="https://github.com/tauri-apps/tauri/releases/download/tauri-cli-v$TAURI_VERSION"
if [ "$(uname -s)" = Darwin ]; then
  unpack "trunk-$TRUNK_VERSION" "$CARGO_HOME/bin" "$trunk_url/trunk-x86_64-apple-darwin.tar.gz" \
    2d8fadad6f9ef3fd363474f6eaeb0bb3b92a3e17f4e4c06fa1b786184189fa2e
  unpack "tauri-$TAURI_VERSION" "$CARGO_HOME/bin" "$tauri_url/cargo-tauri-x86_64-apple-darwin.zip" \
    e5386ba6dadc3fbbdcf46c1f95b700f28caf03db979de50a29adb872022b4a57
else
  unpack "trunk-$TRUNK_VERSION" "$CARGO_HOME/bin" "$trunk_url/trunk-x86_64-unknown-linux-gnu.tar.gz" \
    26fca8a9952e46cd7d8b8b9a2e2c1786c090fc14b8e10b6678ab4d0f9f1a385f
  unpack "tauri-$TAURI_VERSION" "$CARGO_HOME/bin" "$tauri_url/cargo-tauri-x86_64-unknown-linux-gnu.tgz" \
    04ef3a9a2ed7b7dc479bef08ab40deee80065c99fc778f79ebce775eb72bbeff
fi

if [ "${1:-}" = tests ]; then
  node_url="https://nodejs.org/dist/v$NODE_VERSION/node-v$NODE_VERSION"
  go_url="https://go.dev/dl/go$GO_VERSION"
  if [ "$(uname -s)" = Darwin ]; then
    unpack "node-$NODE_VERSION" "$tools/node-$NODE_VERSION" "$node_url-darwin-x64.tar.gz" \
      c31d8e8e0312aa534472f9bbc08745cc00df11ec32038a29a52c34a486478741 --strip-components=1
    unpack "go-$GO_VERSION" "$tools/go-$GO_VERSION" "$go_url.darwin-amd64.tar.gz" \
      830cfc7aa9cac957f03908131bee2a0e0e5d5b22f1596e2b5dcdd8740e1ee597 --strip-components=1
  else
    unpack "node-$NODE_VERSION" "$tools/node-$NODE_VERSION" "$node_url-linux-x64.tar.gz" \
      041b90ba23e6cdf953295aa9eb437e4eba1e161eb492d52b63c1860ae428a463 --strip-components=1
    unpack "go-$GO_VERSION" "$tools/go-$GO_VERSION" "$go_url.linux-amd64.tar.gz" \
      174b28eaedab04ef98bf14ee72d24122d14f66fcde618c76028b61d9f88fff91 --strip-components=1
  fi
  export PATH="$PATH:$tools/node-$NODE_VERSION/bin:$tools/go-$GO_VERSION/bin"
  node --version && go version && python3 --version
fi
rustc --version && trunk --version && cargo tauri --version
