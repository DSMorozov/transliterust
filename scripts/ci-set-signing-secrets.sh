#!/bin/bash
# Stores the signing certificate as two secrets of the GitHub repository, for the build in
# .github/workflows/build.yml. Run it yourself, once, and again after the certificate is renewed.
#
#   scripts/ci-set-signing-secrets.sh [--dry-run] <file.p12>
#
# The .p12: in Keychain Access, "My Certificates", right-click the one "Apple Development"
# certificate (with its key under it) -> Export -> format .p12, with a password of your choice.
# Export that one item only, never "all identities": the keychain holds others.
#
# --dry-run checks the file and sets nothing. The script writes no file and prints neither the
# password nor the name in the certificate.
set -euo pipefail

fail() {
    echo "ci-set-signing-secrets: $*" >&2
    exit 1
}

dry_run=0
if [ "${1:-}" = "--dry-run" ]; then
    dry_run=1
    shift
fi
[ $# -eq 1 ] || fail "usage: $0 [--dry-run] <file.p12>"
p12=$1
[ -f "$p12" ] || fail "no such file: $p12"

# The system's openssl (LibreSSL) reads the files that Keychain Access writes.
openssl=/usr/bin/openssl

password=
deleted=0
cleanup() {
    status=$?
    password=
    if [ "$status" -ne 0 ] && [ "$deleted" -eq 0 ]; then
        echo "The .p12 file is still on disk; delete it when you no longer need it." >&2
    fi
}
trap cleanup EXIT

read -r -s -p "Password of the .p12 file: " password || fail "no password given"
echo >&2
[ -n "$password" ] || fail "the password must not be empty"

# The password goes to openssl through the environment, not on its command line.
certificate=$(P12_PASSWORD=$password "$openssl" pkcs12 -in "$p12" -passin env:P12_PASSWORD \
    -nokeys 2>/dev/null) || fail "the file cannot be opened: wrong password, or not a .p12 file"
# The keys stay encrypted and are only counted.
keys=$(P12_PASSWORD=$password "$openssl" pkcs12 -in "$p12" -passin env:P12_PASSWORD \
    -nocerts -passout env:P12_PASSWORD 2>/dev/null |
    grep -c -- '-----BEGIN .*PRIVATE KEY-----') || true
certificates=$(grep -c -- '-----BEGIN CERTIFICATE-----' <<<"$certificate") || true

[ "$keys" = 1 ] && [ "$certificates" = 1 ] ||
    fail "refused: the file must hold exactly one identity (found $keys keys, $certificates certificates)"

subject=$("$openssl" x509 -noout -subject -nameopt RFC2253 <<<"$certificate")
grep -q 'CN=Apple Development:' <<<"$subject" ||
    fail "refused: this is not an \"Apple Development\" certificate"
"$openssl" x509 -noout -text <<<"$certificate" | grep -A1 'Extended Key Usage' |
    grep -q 'Code Signing' || fail "refused: the certificate is not for code signing"
"$openssl" x509 -noout -checkend 0 <<<"$certificate" >/dev/null ||
    fail "refused: the certificate has expired"
expires=$("$openssl" x509 -noout -enddate <<<"$certificate")
expires=${expires#notAfter=}

url=$(git -C "$(dirname "$0")" remote get-url origin)
repository=$(sed -E 's#^(https://github\.com/|git@github\.com:|ssh://git@github\.com/)##; s#\.git$##' <<<"$url")
[[ $repository =~ ^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$ ]] || fail "origin is not a GitHub repository"

# The values go to gh through its standard input.
set_secret() {
    if [ "$dry_run" -eq 1 ]; then
        cat >/dev/null
        echo "dry run, secret not set: $1"
    else
        gh secret set "$1" --repo "$repository" >/dev/null || fail "gh could not set $1"
        echo "secret set: $1"
    fi
}
base64 <"$p12" | set_secret MACOS_CERTIFICATE_P12_BASE64
printf '%s' "$password" | set_secret MACOS_CERTIFICATE_PASSWORD
echo "The certificate expires: $expires"

echo "The .p12 file holds your private key and must not stay on disk."
answer=
read -r -p "Delete $p12 now? [y/n] " answer || true
if [ "$answer" = y ] || [ "$answer" = Y ]; then
    rm -f -- "$p12"
    deleted=1
    echo "deleted"
else
    echo "Not deleted. Delete it yourself: rm \"$p12\""
fi
