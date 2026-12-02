#!/usr/bin/env bash
set -euo pipefail

cargo fmt --check
cargo clippy --all-targets --quiet -- -D warnings

needs_a_terminal=()
if [[ "${SANDBOX_RUNTIME:-}" == 1 ]]; then
  needs_a_terminal=(--skip terminal::backend::tests)
fi
GIT_TEMPLATE_DIR="$(mktemp -d)" env -u GIT_SSH_COMMAND \
  cargo test --quiet -- ${needs_a_terminal[@]+"${needs_a_terminal[@]}"}
