#!/bin/sh
# Stage this script and probe.m together in a private, mode 0700 directory.
set -eu
umask 077
# Darwin /bin/sh supports disabling core files for the entire probe.
# shellcheck disable=SC3045
ulimit -c 0
exec </dev/null
export PATH=/usr/bin:/bin:/usr/sbin:/sbin LC_ALL=C
unset CDPATH

fatal() { printf '%s fail %s\n' "$1" "$2"; exit 1; }
mode=${1-all}
case $#:$mode in
    0:all|1:all|1:metal|1:enclave|1:sandbox) ;;
    *) fatal usage expected-metal-enclave-sandbox-all ;;
esac
[ "$(/usr/bin/uname -s)" = Darwin ] || fatal native not-macos
[ "$(/usr/bin/uname -m)" = arm64 ] || fatal native not-arm64
case $0 in */*) cd -P -- "${0%/*}" || fatal native staging ;; esac
[ "$(/usr/bin/stat -f '%u:%Lp' .)" = "$(/usr/bin/id -u):700" ] || fatal native private-dir-required
if [ ! -f ./probe.m ] || [ -L ./probe.m ]; then fatal native missing-source; fi

work=$(/usr/bin/mktemp -d /private/tmp/justrust-native.XXXXXXXX) || fatal native temp-dir
trap '/bin/rm -rf "$work" || exit 1' EXIT
trap 'exit 1' HUP INT TERM
run() {
    /usr/bin/env -i PATH="$PATH" LC_ALL=C HOME="$work" CFFIXED_USER_HOME="$work" \
        TMPDIR="$work/" CLANG_MODULE_CACHE_PATH="$work/modules" "$@" 2>/dev/null
}
# Do not let the developer tool shim start a Command Line Tools install dialog.
run /usr/bin/xcode-select -p >/dev/null || fatal native missing-developer-tools
run /usr/bin/xcrun --sdk macosx clang -arch arm64 -mmacosx-version-min=13.0 -fobjc-arc \
    -framework Foundation -framework LocalAuthentication -framework Security -framework Metal \
    ./probe.m -o "$work/probe" >/dev/null || fatal native build
cd "$work" || fatal native temp-dir

probe() {
    if [ "$1" != sandbox ]; then
        run ./probe "$1"
        return
    fi
    # A Seatbelt self-test, NOT App Sandbox entitlement validation. Launching an
    # App Sandbox app could create a persistent container in the user's Library.
    [ -x /usr/bin/sandbox-exec ] || { echo seatbelt-unavailable; return 1; }
    if ! run /usr/bin/codesign --force --sign - --timestamp=none ./probe >/dev/null ||
        ! run /usr/bin/codesign --verify --strict ./probe >/dev/null; then
        echo ad-hoc-signature; return 1
    fi
    : >control && : >sibling || return 1
    policy='(version 1) (allow default)
        (deny file-read-data file-write-data (literal (param "CONTROL")) (with no-log))'
    run ./probe baseline || return 1
    result=$(run /usr/bin/sandbox-exec -D "CONTROL=$work/control" -p "$policy" \
        "$work/probe" restricted) || { echo "${result:-seatbelt-execution}"; return 1; }
    run ./probe baseline || return 1
    printf '%s\n' "$result"
}

check() {
    if detail=$(probe "$1" 2>/dev/null) && [ -n "$detail" ]; then
        printf '%s ok %s\n' "$1" "$detail"
    else
        printf '%s fail %s\n' "$1" "${detail:-execution}"
        return 1
    fi
}
check native || exit 1
status=0
for test in metal enclave sandbox; do
    [ "$mode" = all ] || [ "$mode" = "$test" ] || continue
    check "$test" || status=1
done
exit "$status"
