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
#   TRANSLITERUST_DEST       folder to install into (or remove from), instead of an Applications
#                            folder; a full path, not "/"
#   TRANSLITERUST_FORCE=1    replace the installed copy although the new one has a different signer
#                            or the installed one cannot be verified; has no effect on --uninstall
#   TRANSLITERUST_NO_LAUNCH=1  do not start the application
#   TRANSLITERUST_BASE_URL   testing aid: replaces the address of the releases page, so that a local
#                            folder can stand in for it (file:///...). It expects the files under
#                            <base>/download/v<version>/. Do not use it to install.
#
# Two copies of Transliterust must never run together: both would watch the keyboard. So before the
# new copy is started, every running one is quit, by its process id, wherever it runs from; a copy
# outside the destination stays on disk. A copy is an application bundle with this identifier:
# another program that only has the same name is reported and left alone. With TRANSLITERUST_NO_LAUNCH=1 the new copy is not started:
# then only a copy that is being replaced is quit, and nothing when there is none to replace.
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
# Signed with a certificate that Apple issued, as this application. It does not name the signer.
ORIGIN_REQUIREMENT='anchor apple generic and identifier "local.transliterust"'
STAGE_PREFIX=.Transliterust-install.
SYSTEM_APPS=/Applications
USER_APPS=${HOME:-}/Applications

# Used by the exit trap.
TMP_DIR=
STAGE_DIR=
TARGET=
FINISHED=0
CHANGED=0
QUIT_TARGET=0
QUIT_OTHER=
UNINSTALLING=0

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

# True when the executable belongs to a Transliterust application bundle.
is_copy_executable() {
    case $1 in
    *.app/"$EXECUTABLE") is_ours "${1%/"$EXECUTABLE"}" ;;
    *) return 1 ;;
    esac
}

another_copy_runs() {
    local pid
    for pid in $(all_pids); do
        ! is_copy_executable "$(executable_of "$pid")" || return 0
    done
    return 1
}

# After a failure: starts again the copy that was quit (one only), or says that it is stopped.
restart_quit_copy() {
    local app=
    if [ "$QUIT_TARGET" -eq 1 ]; then
        app=$TARGET
    elif [ -n "$QUIT_OTHER" ]; then
        app=$QUIT_OTHER
    fi
    [ -n "$app" ] || return 0
    if [ "$UNINSTALLING" -eq 1 ]; then
        # What is left of the bundle can be damaged: not started.
        printf 'install.sh: Transliterust was quit and the removal did not finish: %s\n' "$app" >&2
    elif [ "${TRANSLITERUST_NO_LAUNCH:-}" = 1 ]; then
        printf 'install.sh: Transliterust was quit and was not started again: %s\n' "$app" >&2
    elif another_copy_runs; then
        printf 'install.sh: Transliterust was quit: %s. Another copy is running, so it was not started.\n' "$app" >&2
    elif [ -d "$app" ] && open "$app"; then
        printf 'install.sh: Transliterust had been quit; it was started again from %s\n' "$app" >&2
    else
        printf 'install.sh: Transliterust was quit and is not running; start it again: %s\n' "$app" >&2
    fi
}

# Removes temporary files. Puts the previous copy back if a replacement stopped half way.
cleanup() {
    local status=$?
    set +e
    if [ -n "$STAGE_DIR" ] && [ -d "$STAGE_DIR" ]; then
        if [ -e "$STAGE_DIR/old.app" ] && [ ! -e "$TARGET" ] && [ ! -L "$TARGET" ] &&
            ! mv "$STAGE_DIR/old.app" "$TARGET"; then
            printf 'install.sh: the previous copy is kept in %s\n' "$STAGE_DIR/old.app" >&2
        else
            rm -rf "$STAGE_DIR" || printf 'install.sh: could not remove %s\n' "$STAGE_DIR" >&2
        fi
    fi
    [ -z "$TMP_DIR" ] || rm -rf "$TMP_DIR"
    [ "$FINISHED" -eq 1 ] || [ "$CHANGED" -eq 1 ] || restart_quit_copy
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
        DEST=$TRANSLITERUST_DEST
        while [ "${DEST%/}" != "$DEST" ]; do
            DEST=${DEST%/}
        done
        case $DEST in
        '') die 'TRANSLITERUST_DEST must not be "/".' ;;
        '~'*) die "TRANSLITERUST_DEST starts with \"~\", which was not expanded; write the full path." ;;
        /*) ;;
        *) die "TRANSLITERUST_DEST must be a full path, starting with \"/\": $DEST" ;;
        esac
        # "/.", "/tmp/.." and links that lead to "/".
        if [ -d "$DEST" ]; then
            DEST=$(cd "$DEST" && pwd -P) || die "cannot open $TRANSLITERUST_DEST."
            [ "$DEST" != / ] || die 'TRANSLITERUST_DEST must not be "/".'
        fi
        case $DEST in
        *.[aA][pP][pP]) die "TRANSLITERUST_DEST is the folder to install into, not an application: $DEST" ;;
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

# Process ids of every running Transliterust of this user.
all_pids() {
    pgrep -x -U "$(id -u)" transliterust 2>/dev/null || true
}

# The executable of a process; empty when there is no such process. In a locale without UTF-8 lsof
# escapes non-ASCII letters of the path.
executable_of() {
    LC_ALL=en_US.UTF-8 lsof -a -p "$1" -d txt -Fn 2>/dev/null | sed -n 's/^n//p' | sed -n 1p || true
}

wait_until_gone() {
    local tries=0
    while [ "$(executable_of "$1")" = "$2" ]; do
        [ "$tries" -lt 25 ] || return 1
        sleep 0.2
        tries=$((tries + 1))
    done
}

# Asks the application with this process id to quit. Never by bundle id: that can name another copy.
ask_to_quit() {
    osascript -l JavaScript -e 'function run(argv) {
        ObjC.import("AppKit");
        var app = $.NSRunningApplication.runningApplicationWithProcessIdentifier(Number(argv[0]));
        if (!app.isNil()) app.terminate;
    }' "$1" >/dev/null 2>&1 || true
}

quit_process() {
    ask_to_quit "$1"
    wait_until_gone "$1" "$2" && return 0
    kill "$1" 2>/dev/null || true
    wait_until_gone "$1" "$2" ||
        die "Transliterust (process $1) is still running. Quit it in its settings panel and run this again."
}

# Quits the copy that runs from TARGET and, with "all", every other running copy as well.
quit_copies() {
    local scope=$1 pid executable app
    for pid in $(all_pids); do
        executable=$(executable_of "$pid")
        [ -n "$executable" ] || continue
        if [ "$executable" -ef "$TARGET/$EXECUTABLE" ]; then
            say "Quitting the running Transliterust..."
            quit_process "$pid" "$executable"
            QUIT_TARGET=1
        elif [ "$scope" = all ]; then
            if ! is_copy_executable "$executable"; then
                say "Left alone, not a Transliterust application: $executable (process $pid)"
                continue
            fi
            app=${executable%/"$EXECUTABLE"}
            say "Quitting another running copy: $app"
            quit_process "$pid" "$executable"
            QUIT_OTHER=$app
            say "It was quit and still exists on disk; this script does not delete it."
        fi
    done
}

# What an interrupted run left in DEST: puts the previous copy back, or says where it is.
check_leftovers() {
    local stage
    for stage in "$DEST/$STAGE_PREFIX"*; do
        [ -d "$stage" ] || continue
        if [ -d "$stage/old.app" ] && [ ! -e "$TARGET" ] && [ ! -L "$TARGET" ] && is_ours "$stage/old.app"; then
            mv "$stage/old.app" "$TARGET" || die "could not put back the previous copy from $stage/old.app."
            say "An earlier run was interrupted; the previous copy was put back to $TARGET."
            rm -rf "$stage" || say "Could not remove $stage."
        elif [ -e "$stage/old.app" ]; then
            say "An earlier run was interrupted; a previous copy is left in $stage/old.app."
            say "Remove that folder if you do not need it."
        else
            say "An earlier run left $stage; you can remove it."
        fi
    done
}

# Says what happens to the installed copy.
announce_change() {
    local old i oldest newest
    [ -e "$TARGET" ] || return 0
    old=$(plutil -extract CFBundleShortVersionString raw -o - "$TARGET/Contents/Info.plist" 2>/dev/null) ||
        return 0
    if [ "$old" = "$VERSION" ]; then
        say "Already at $VERSION; reinstalling."
    elif [[ $old =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
        for i in 1 2 3; do
            oldest=$(printf '%s' "$old" | cut -d. -f"$i")
            newest=$(printf '%s' "$VERSION" | cut -d. -f"$i")
            [ $((10#$oldest)) -eq $((10#$newest)) ] || break
        done
        if [ $((10#$oldest)) -gt $((10#$newest)) ]; then
            say "This is a downgrade from $old to $VERSION."
        else
            say "Updating from $old to $VERSION."
        fi
    else
        say "Replacing $old with $VERSION."
    fi
}

# curl, tried three times when the network fails. Not curl's own --retry: the curl of macOS (8.14.1)
# then reports success for a download that failed.
fetch() {
    local attempt=1 status output
    while :; do
        status=0
        output=$(curl -q -fsSL --tlsv1.2 --connect-timeout 20 "$@") || status=$?
        if [ "$status" -eq 0 ]; then
            printf '%s' "$output"
            return 0
        fi
        case $status in
        6 | 7 | 28 | 35 | 52 | 56) ;; # no name, no connection, timed out, connection broken
        *) return "$status" ;;
        esac
        [ "$attempt" -lt 3 ] || return "$status"
        attempt=$((attempt + 1))
        sleep 2
    done
}

download() {
    local url=$1 file=$2 protocols='=https'
    [ -z "${TRANSLITERUST_BASE_URL:-}" ] || protocols='=https,file'
    fetch --proto "$protocols" --proto-redir '=https' --max-time 300 -o "$file" "$url" ||
        die "download failed: $url"
}

# Sets VERSION: the requested one, or the tag that /releases/latest redirects to.
resolve_version() {
    local requested=$1 base=$2 latest
    if [ -z "$requested" ]; then
        latest=$(fetch --proto '=https' --max-time 60 -o /dev/null -w '%{url_effective}' "$base/latest") ||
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
    codesign --verify -R "=$ORIGIN_REQUIREMENT" "$NEW_APP" 2>/dev/null ||
        die "the downloaded application is not signed with an Apple-issued certificate as $BUNDLE_ID;
nothing was installed."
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
    STAGE_DIR=$(mktemp -d "$DEST/${STAGE_PREFIX}XXXXXX") || die "cannot write to $DEST."
    ditto "$NEW_APP" "$STAGE_DIR/$APP_NAME" || die "could not copy the application to $DEST."
    # A file fetched by curl has no quarantine attribute; removed in case it is there all the same.
    xattr -dr com.apple.quarantine "$STAGE_DIR/$APP_NAME" 2>/dev/null || true
    codesign --verify --deep --strict "$STAGE_DIR/$APP_NAME" || die "the copy in $DEST is damaged."
    if [ "${TRANSLITERUST_NO_LAUNCH:-}" != 1 ]; then
        quit_copies all
    elif [ -e "$TARGET" ]; then
        quit_copies target
    fi
    if [ -e "$TARGET" ]; then
        mv "$TARGET" "$STAGE_DIR/old.app" ||
            die "cannot replace $TARGET. Check in System Settings > Privacy & Security >
App Management that your terminal may change applications."
    fi
    mv "$STAGE_DIR/$APP_NAME" "$TARGET" || die "could not move the new copy into place."
    CHANGED=1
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
    [ -z "${TRANSLITERUST_BASE_URL:-}" ] ||
        printf 'install.sh: TRANSLITERUST_BASE_URL is set: using %s instead of GitHub releases.\n' "$base" >&2
    choose_destination
    TARGET=$DEST/$APP_NAME
    [ ! -L "$TARGET" ] || die "$TARGET is a symbolic link; remove it first."
    check_leftovers
    resolve_version "$1" "$base"
    TMP_DIR=$(mktemp -d "${TMPDIR:-/tmp}/transliterust.XXXXXX")
    fetch_release "$base"
    check_signer
    announce_change
    replace_installed
    say "Installed Transliterust $VERSION in $DEST."
    if [ "${TRANSLITERUST_NO_LAUNCH:-}" != 1 ]; then
        open "$TARGET" || die "installed, but could not start $TARGET."
    fi
    permission_steps
}

uninstall_app() {
    UNINSTALLING=1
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
    check_leftovers
    has_copy "$DEST" || die "nothing to remove: there is no $APP_NAME in $DEST."
    [ ! -L "$TARGET" ] || die "$TARGET is a symbolic link; remove it by hand."
    # TRANSLITERUST_FORCE does not apply here: another application is never removed.
    is_ours "$TARGET" || die "$TARGET is not $BUNDLE_ID; nothing was removed."
    quit_copies target
    rm -rf "$TARGET" || die "could not remove $TARGET completely."
    CHANGED=1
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
