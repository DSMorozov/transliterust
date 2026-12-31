#!/bin/bash
# Installs, updates or removes Transliterust from the Terminal.
#
#   curl -fsSL https://raw.githubusercontent.com/DSMorozov/transliterust/main/install.sh | bash
#
#   bash install.sh [<version>]     install the latest release, or the given one (for example 0.1.1)
#   bash install.sh --uninstall     remove the installed application
#   bash install.sh --help
#
# Environment variables:
#   TRANSLITERUST_VERSION    release to install instead of the latest one
#   TRANSLITERUST_DEST       folder to install into (or remove from), instead of an Applications folder
#   TRANSLITERUST_FORCE=1    replace the installed copy although the new one has a different signer
#   TRANSLITERUST_NO_LAUNCH=1  do not start the application
#   TRANSLITERUST_BASE_URL   testing aid: replaces the address of the releases page, so that a local
#                            folder can stand in for it (file:///...). It expects the files under
#                            <base>/download/v<version>/. Do not use it to install.
#
# Uses only tools that come with macOS, never uses sudo, and downloads from GitHub releases only.
# Everything is inside functions and the last line is a single compound command: a download that
# was cut off runs nothing.
set -euo pipefail

RELEASES_URL=https://github.com/DSMorozov/transliterust/releases
BUNDLE_ID=local.transliterust
APP_NAME=Transliterust.app
EXECUTABLE=Contents/MacOS/transliterust
MINIMUM_MACOS=14
SYSTEM_APPS=/Applications
USER_APPS=${HOME:-}/Applications

# Used by the exit trap.
TMP_DIR=
STAGE_DIR=
TARGET=
FINISHED=0

say() {
    printf '%s\n' "$*"
}

die() {
    printf 'install.sh: %s\n' "$*" >&2
    exit 1
}

usage() {
    say "Usage: install.sh [<version>] | --uninstall | --help"
    say "Environment: TRANSLITERUST_VERSION, TRANSLITERUST_DEST, TRANSLITERUST_FORCE=1,"
    say "             TRANSLITERUST_NO_LAUNCH=1"
}

# Removes temporary files. Puts the previous copy back if a replacement stopped half way.
cleanup() {
    local status=$?
    set +e
    if [ -n "$STAGE_DIR" ] && [ -d "$STAGE_DIR" ]; then
        if [ -d "$STAGE_DIR/old.app" ] && [ ! -e "$TARGET" ] && ! mv "$STAGE_DIR/old.app" "$TARGET"; then
            printf 'install.sh: the previous copy is kept in %s\n' "$STAGE_DIR/old.app" >&2
        else
            rm -rf "$STAGE_DIR" || printf 'install.sh: could not remove %s\n' "$STAGE_DIR" >&2
        fi
    fi
    [ -z "$TMP_DIR" ] || rm -rf "$TMP_DIR"
    # bash 3.2 can report success to the trap after some errors.
    if [ "$status" -eq 0 ] && [ "$FINISHED" -ne 1 ]; then
        status=1
    fi
    exit "$status"
}

check_system() {
    local version
    [ "$(uname -s)" = Darwin ] || die "Transliterust runs on macOS only."
    version=$(sw_vers -productVersion)
    [ "${version%%.*}" -ge "$MINIMUM_MACOS" ] ||
        die "Transliterust needs macOS $MINIMUM_MACOS.0 or later; this Mac has $version."
    # Asked of the hardware: under Rosetta "uname -m" says x86_64 on Apple silicon too.
    [ "$(sysctl -n hw.optional.arm64 2>/dev/null)" = 1 ] ||
        die "The released application is built for Apple silicon only; this Mac has an Intel processor."
}

is_ours() {
    local id
    id=$(plutil -extract CFBundleIdentifier raw -o - "$1/Contents/Info.plist" 2>/dev/null) || return 1
    [ "$id" = "$BUNDLE_ID" ]
}

has_copy() {
    [ -e "$1/$APP_NAME" ] || [ -L "$1/$APP_NAME" ]
}

# Sets DEST for an installation.
choose_destination() {
    local other
    if [ -n "${TRANSLITERUST_DEST:-}" ]; then
        DEST=${TRANSLITERUST_DEST%/}
        case $DEST in
        /*) ;;
        *) DEST=$PWD/$DEST ;;
        esac
        return
    fi
    [ -n "${HOME:-}" ] || die "HOME is not set; set TRANSLITERUST_DEST."
    if [ -w "$SYSTEM_APPS" ]; then
        DEST=$SYSTEM_APPS
        other=$USER_APPS
    else
        DEST=$USER_APPS
        other=$SYSTEM_APPS
    fi
    if has_copy "$other"; then
        die "a copy is already in $other, and this would install a second one into $DEST.
Remove that copy, or choose the folder: TRANSLITERUST_DEST=\"$other\" (it must be writable)."
    fi
}

# Process ids of the application that runs from the given bundle, and of no other copy.
running_pids() {
    lsof -t -a -d txt -- "$1/$EXECUTABLE" 2>/dev/null || true
}

wait_until_stopped() {
    local tries=0
    while [ -n "$(running_pids "$1")" ]; do
        [ "$tries" -lt 25 ] || return 1
        sleep 0.2
        tries=$((tries + 1))
    done
}

# Quits the application only if it runs from the copy that is about to be replaced or removed.
quit_running() {
    local app=$1 pid
    [ -n "$(running_pids "$app")" ] || return 0
    say "Quitting the running Transliterust..."
    osascript -e 'with timeout of 5 seconds' \
        -e "tell application id \"$BUNDLE_ID\" to quit" \
        -e 'end timeout' >/dev/null 2>&1 || true
    wait_until_stopped "$app" && return 0
    for pid in $(running_pids "$app"); do
        kill "$pid" 2>/dev/null || true
    done
    wait_until_stopped "$app" ||
        die "Transliterust is still running. Quit it in its settings panel and run this again."
}

download() {
    local url=$1 file=$2 protocols='=https'
    [ -z "${TRANSLITERUST_BASE_URL:-}" ] || protocols='=https,file'
    curl -q -fsSL --proto "$protocols" --proto-redir '=https' -o "$file" "$url" ||
        die "download failed: $url"
}

# Sets VERSION: the requested one, or the tag that /releases/latest redirects to.
resolve_version() {
    local requested=$1 base=$2 latest
    if [ -z "$requested" ]; then
        latest=$(curl -q -fsSL --proto '=https' -o /dev/null -w '%{url_effective}' "$base/latest") ||
            die "could not find the latest release at $base/latest"
        case $latest in
        */releases/tag/v*) requested=${latest##*/v} ;;
        *) die "no release found at $base/latest" ;;
        esac
    fi
    VERSION=${requested#v}
    [[ $VERSION =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "not a version number: $requested"
}

# Downloads, checks and unpacks a release; sets NEW_APP.
fetch_release() {
    local base=$1 zip expected actual apps
    zip=Transliterust-$VERSION.zip
    say "Downloading Transliterust $VERSION..."
    download "$base/download/v$VERSION/$zip" "$TMP_DIR/$zip"
    download "$base/download/v$VERSION/$zip.sha256" "$TMP_DIR/$zip.sha256"

    expected=$(awk 'NR == 1 { print $1 }' "$TMP_DIR/$zip.sha256")
    actual=$(shasum -a 256 "$TMP_DIR/$zip" | awk '{ print $1 }')
    [[ $expected =~ ^[0-9a-f]{64}$ ]] || die "the checksum file of $zip is not readable."
    [ "$actual" = "$expected" ] || die "checksum mismatch for $zip; nothing was installed."

    ditto -x -k "$TMP_DIR/$zip" "$TMP_DIR/unpacked" || die "could not unpack $zip."
    apps=$(find "$TMP_DIR/unpacked" -name '*.app' -prune -print)
    NEW_APP=$TMP_DIR/unpacked/$APP_NAME
    [ "$apps" = "$NEW_APP" ] && [ -d "$NEW_APP" ] && [ ! -L "$NEW_APP" ] ||
        die "$zip does not hold exactly one $APP_NAME."
    codesign --verify --deep --strict "$NEW_APP" ||
        die "the signature of the downloaded application is not valid; nothing was installed."
    is_ours "$NEW_APP" || die "the downloaded application is not $BUNDLE_ID; nothing was installed."
}

designated_requirement() {
    codesign -d -r- "$1" 2>/dev/null | sed -n 's/^\(# \)\{0,1\}designated => //p'
}

# The new copy must come from the signer of the installed one: macOS ties the permission to it.
check_signer() {
    local installed new requirement
    [ -e "$TARGET" ] || return 0
    [ "${TRANSLITERUST_FORCE:-}" != 1 ] || return 0
    requirement=$(designated_requirement "$TARGET") || requirement=
    new=$(designated_requirement "$NEW_APP") || new=
    installed=0
    is_ours "$TARGET" && codesign --verify --deep --strict "$TARGET" 2>/dev/null && installed=1
    [ "$installed" = 1 ] && [ -n "$requirement" ] ||
        die "cannot verify the installed copy at $TARGET; nothing was changed.
To replace it all the same, set TRANSLITERUST_FORCE=1."
    # The same text, and the new signature really satisfies it.
    [ "$new" = "$requirement" ] && codesign --verify -R "=$requirement" "$NEW_APP" 2>/dev/null ||
        die "the new copy is not signed like the installed one; nothing was changed.
If you expect a new signing certificate, set TRANSLITERUST_FORCE=1. macOS will then ask for the
permission again."
}

replace_installed() {
    mkdir -p "$DEST" || die "cannot create $DEST."
    STAGE_DIR=$(mktemp -d "$DEST/.Transliterust-install.XXXXXX") || die "cannot write to $DEST."
    ditto "$NEW_APP" "$STAGE_DIR/$APP_NAME" || die "could not copy the application to $DEST."
    # A file fetched by curl has no quarantine attribute; removed in case it is there all the same.
    xattr -dr com.apple.quarantine "$STAGE_DIR/$APP_NAME" 2>/dev/null || true
    codesign --verify --deep --strict "$STAGE_DIR/$APP_NAME" || die "the copy in $DEST is damaged."
    if [ -e "$TARGET" ]; then
        quit_running "$TARGET"
        mv "$TARGET" "$STAGE_DIR/old.app" ||
            die "cannot replace $TARGET. Check in System Settings > Privacy & Security >
App Management that your terminal may change applications."
    fi
    mv "$STAGE_DIR/$APP_NAME" "$TARGET" || die "could not move the new copy into place."
}

permission_steps() {
    local version major minor=0 section
    version=$(sw_vers -productVersion)
    major=${version%%.*}
    case $version in
    *.*)
        minor=${version#*.}
        minor=${minor%%.*}
        ;;
    esac
    if [ "$major" -le 26 ]; then
        section="Accessibility"
    elif [ "$major" -eq 27 ] && [ "$minor" -le 2 ]; then
        section="Device Control and Data Access"
    else
        section="System & App Protection Override"
    fi
    say ""
    say "Next steps:"
    say "1. Click the menu bar icon to open the settings panel."
    say "2. Open System Settings > Privacy & Security > $section."
    say "   Add Transliterust (the + button, if it is not listed) and turn it on."
    if [ "$section" = "System & App Protection Override" ]; then
        say "   Turn on \"Control Your Entire Mac and All Apps\" for it."
    fi
    say "3. If the panel says that the keyboard cannot be watched, quit Transliterust and open it again."
    say "After an update the permission normally stays."
}

install_app() {
    local base=${TRANSLITERUST_BASE_URL:-$RELEASES_URL}
    base=${base%/}
    choose_destination
    TARGET=$DEST/$APP_NAME
    [ ! -L "$TARGET" ] || die "$TARGET is a symbolic link; remove it first."
    resolve_version "$1" "$base"
    TMP_DIR=$(mktemp -d "${TMPDIR:-/tmp}/transliterust.XXXXXX")
    fetch_release "$base"
    check_signer
    replace_installed
    say "Installed Transliterust $VERSION in $DEST."
    if [ "${TRANSLITERUST_NO_LAUNCH:-}" != 1 ]; then
        open "$TARGET" || die "installed, but could not start $TARGET."
    fi
    permission_steps
}

uninstall_app() {
    if [ -n "${TRANSLITERUST_DEST:-}" ]; then
        choose_destination
    elif has_copy "$SYSTEM_APPS" && has_copy "$USER_APPS"; then
        die "there is a copy in $SYSTEM_APPS and in $USER_APPS.
Choose one with TRANSLITERUST_DEST=<folder>."
    elif has_copy "$USER_APPS"; then
        DEST=$USER_APPS
    else
        DEST=$SYSTEM_APPS
    fi
    TARGET=$DEST/$APP_NAME
    has_copy "$DEST" || die "nothing to remove: there is no $APP_NAME in $DEST."
    [ ! -L "$TARGET" ] || die "$TARGET is a symbolic link; remove it by hand."
    is_ours "$TARGET" || [ "${TRANSLITERUST_FORCE:-}" = 1 ] ||
        die "$TARGET is not $BUNDLE_ID; nothing was removed."
    quit_running "$TARGET"
    rm -rf "$TARGET" || die "could not remove $TARGET completely."
    say "Removed $TARGET."
    say ""
    say "Optional, not done by this script:"
    say "- Delete the settings (an error only means that none were stored):"
    say "      defaults delete $BUNDLE_ID"
    say "- Reset the permission: in System Settings > Privacy & Security, open the section that holds"
    say "  it, select Transliterust and remove it with the - button."
    say "- In System Settings > General > Login Items, remove Transliterust if it is still listed."
}

main() {
    local action=install version=${TRANSLITERUST_VERSION:-}
    while [ $# -gt 0 ]; do
        case $1 in
        --uninstall) action=uninstall ;;
        -h | --help)
            usage
            return 0
            ;;
        -*) die "unknown option: $1" ;;
        *) version=$1 ;;
        esac
        shift
    done

    # The tools of macOS, not others of the same name.
    PATH=/usr/bin:/bin:/usr/sbin:/sbin
    export PATH

    check_system
    trap cleanup EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM HUP

    if [ "$action" = uninstall ]; then
        uninstall_app
    else
        install_app "$version"
    fi
    FINISHED=1
}

{ main "$@"; exit; }
