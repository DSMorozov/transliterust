#!/usr/bin/env bash
# Checks to pass before a change goes to main: format, lints, tests, Info.plist, shell syntax.
# Installs nothing, but on a fresh clone cargo downloads the crates listed in Cargo.lock from
# the network. The Rust toolchain is pinned only for the build on GitHub
# (.github/workflows/build.yml): as warnings are errors (-D warnings), a local Rust update can
# make the checks fail on unchanged code. This is accepted knowingly.
# Run from anywhere inside the repository: scripts/check.sh
#
# The pre-push hook (.githooks/pre-push) runs this script. On a fresh clone enable it once:
#     git config core.hooksPath .githooks
# To push without the checks on purpose: git push --no-verify
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

if ! command -v cargo >/dev/null 2>&1; then
    PATH="$HOME/.cargo/bin:$PATH"
fi

failed=0

step() {
    local name=$1
    shift
    if "$@"; then
        echo "check: ok      $name"
    else
        echo "check: FAILED  $name"
        failed=1
    fi
}

step "format" cargo fmt --check
step "clippy" cargo clippy --all-targets --locked -- -D warnings
step "tests" cargo test --locked
step "Info.plist" plutil -lint packaging/Info.plist
# One file per call: "bash -n" reads only the first of several.
for script in install.sh scripts/*.sh .githooks/pre-push; do
    step "syntax $script" bash -n "$script"
done

exit "$failed"
