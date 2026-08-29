#!/usr/bin/env bash
# Cyclomatic complexity gate using Lizard (https://github.com/terryyin/lizard).
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
exec lizard \
  -l rust \
  -C 15 \
  -L 2000 \
  -w \
  -W "$root/whitelizard.txt" \
  -x '*/tests.rs' \
  -x '*/tests/*' \
  -x '*/benches/*' \
  -x '*/examples/*' \
  crates harness fuzz \
  "$@"
