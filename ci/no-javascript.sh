#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>
#
# Checks the first rule of AGENTS.md: no JavaScript in the interface.
#
#   ci/no-javascript.sh sources   what is checked in
#   ci/no-javascript.sh built     what `trunk build` left in src-ui/dist
set -euo pipefail
cd "$(dirname "$0")/.."

fail() {
  echo "error: $1 (see AGENTS.md)." >&2
  exit 1
}

# Sample files for the JavaScript and TypeScript language support are data;
# they live in directories called `fixtures` or `testdata`.
tracked() {
  git ls-files "$@" | grep -Ev '(^|/)(fixtures|testdata)/' || true
}

case "${1:-}" in
  sources)
    sources=$(tracked '*.js' '*.mjs' '*.cjs' '*.ts' '*.mts' '*.cts' '*.jsx' '*.tsx')
    if [[ -n "$sources" ]]; then
      echo "$sources"
      fail "JavaScript or TypeScript sources are not allowed in Quark"
    fi
    if [[ -n "$(tracked 'package.json' '**/package.json' 'node_modules')" ]]; then
      fail "package.json and node_modules are not allowed in Quark"
    fi
    if git grep -nE '<script|javascript:|[[:space:]]on[a-z]+=' -- 'src-ui/*.html' 'src-ui/**/*.html'; then
      fail "The interface's HTML must not contain scripts or inline event handlers"
    fi
    if git grep -nE 'inline_js|js_sys::eval|Function::new_|wasm_bindgen\(module' -- 'src-ui/**/*.rs'; then
      fail "The interface must not compile or import JavaScript"
    fi
    ;;
  built)
    if [[ -d src-ui/dist/snippets ]]; then
      fail "src-ui/dist/snippets exists: a dependency ships JavaScript"
    fi
    # The one script is the loader wasm-bindgen generates.
    count=$(find src-ui/dist -name '*.js' | wc -l)
    if [[ "$count" -ne 1 ]]; then
      fail "Expected exactly one script (the WebAssembly loader) in src-ui/dist, found $((count))"
    fi
    ;;
  *)
    echo "Usage: $0 sources|built" >&2
    exit 2
    ;;
esac
