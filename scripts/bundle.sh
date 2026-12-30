#!/bin/bash
# Builds Transliterust.app into target/bundle/ and signs it.
# It installs nothing, starts nothing and registers nothing.
#
# Signing identity: the single "Apple Development" certificate in the keychain,
# or the value of CODESIGN_IDENTITY (name or SHA-1) when it is set.
# The signature must stay the same between builds, otherwise macOS drops the
# Accessibility permission; therefore there is no ad-hoc fallback.
set -euo pipefail

fail() {
    echo "bundle.sh: $*" >&2
    exit 1
}

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

if ! command -v cargo >/dev/null 2>&1; then
    # shellcheck disable=SC1091
    . "$HOME/.cargo/env"
fi

identity=${CODESIGN_IDENTITY:-}
if [ -z "$identity" ]; then
    identity=$(security find-identity -v -p codesigning |
        awk '/"Apple Development: / { print $2 }' | sort -u)
    [ -n "$identity" ] || fail "no valid 'Apple Development' certificate; set CODESIGN_IDENTITY"
    [ "$(printf '%s\n' "$identity" | wc -l)" -eq 1 ] ||
        fail "several 'Apple Development' certificates; set CODESIGN_IDENTITY to one of them"
fi
[ "$identity" != "-" ] || fail "ad-hoc signing would lose the Accessibility permission on each rebuild"

export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$root/target}
MACOSX_DEPLOYMENT_TARGET=$(plutil -extract LSMinimumSystemVersion raw packaging/Info.plist)
export MACOSX_DEPLOYMENT_TARGET

cargo build --release --locked --bin transliterust

version=$(cargo pkgid)
version=${version##*[#@]}

out=$CARGO_TARGET_DIR/bundle
app=$out/Transliterust.app
mkdir -p "$out"
# Assemble and verify aside, so that a failed run leaves the previous bundle intact.
staging=$(mktemp -d "$out/staging.XXXXXX")
trap 'rm -rf "$staging"' EXIT
new=$staging/Transliterust.app

mkdir -p "$new/Contents/MacOS"
cp "$CARGO_TARGET_DIR/release/transliterust" "$new/Contents/MacOS/transliterust"
cp packaging/Info.plist "$new/Contents/Info.plist"
plutil -replace CFBundleShortVersionString -string "$version" "$new/Contents/Info.plist"
plutil -replace CFBundleVersion -string "$version" "$new/Contents/Info.plist"
plutil -lint -s "$new/Contents/Info.plist"
# Every copy of the binary carries its licences and those of the crates built into it.
mkdir -p "$new/Contents/Resources"
cp LICENSE-MIT LICENSE-APACHE THIRD-PARTY-NOTICES.md "$new/Contents/Resources/"

codesign --force --timestamp=none --sign "$identity" "$new"
codesign --verify --strict "$new"

rm -rf "$app"
mv "$new" "$app"
echo "Built and signed: $app (version $version)"
