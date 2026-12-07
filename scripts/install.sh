#!/bin/sh
# justrust installer: curl -fsSL https://jcode.sh/rust.sh | sh
#
# Environment:
#   JUSTRUST_INSTALL_DIR  install directory (default: ~/.local/bin)
#   JUSTRUST_BASE_URL     release asset base URL. Unset, the installer asks
#                         JUSTRUST_RELEASE_URL (build.jcode.sh) for the newest
#                         release published for this platform, and falls back
#                         to https://github.com/1jehuang/justrust/releases/latest/download
#   JUSTRUST_NO_LOGIN     if set, skip running `justrust login`
#   JUSTRUST_INSTALL_TOKEN  one-time token from the signed-in install command
#                         on jcode.sh/rust (receiving sh environment, legacy
#                         rust.sh?t=... also supported). Exchanged once for
#                         an API key saved to the Jcode credentials file, so
#                         this machine is signed in with no `justrust login`.
#   JUSTRUST_NO_AGENTS    if set, do not add justrust instructions to the
#                         global CLAUDE.md / AGENTS.md of installed agents
#   JUSTRUST_NO_TELEMETRY or DO_NOT_TRACK
#                         when truthy (not empty, 0, or false), send no events.
#                         JUSTRUST_TELEMETRY=off and saved telemetry=false also
#                         disable events and install/account association.
#                         Otherwise the
#                         installer reports installer_start and
#                         installer_finish (success, or the failed step) with
#                         a random install id, OS, and CPU arch to
#                         build.jcode.sh, and saves the id in
#                         ~/.justrust/install_id so `justrust login` can tie
#                         the sign-in to it. Token exchange sends the id only
#                         with telemetry consent. Login outcomes contain fixed
#                         labels, never tokens, keys, email, or account ids.
#                         Authenticated events let the server verify identity.
set -eu

# Capture the environment handoff, then stop propagating it to subprocesses.
INSTALL_TOKEN_VALUE="${JUSTRUST_INSTALL_TOKEN:-}"
unset JUSTRUST_INSTALL_TOKEN

BASE_URL="${JUSTRUST_BASE_URL:-https://github.com/1jehuang/justrust/releases/latest/download}"
RELEASE_URL="${JUSTRUST_RELEASE_URL:-https://build.jcode.sh/v1/release/latest}"
INSTALL_DIR="${JUSTRUST_INSTALL_DIR:-$HOME/.local/bin}"
EVENT_URL="${JUSTRUST_INSTALL_EVENT_URL:-https://build.jcode.sh/v1/install/event}"
STAGE=start
FINISHED=

say() { printf 'justrust: %s\n' "$*"; }
err() { printf 'justrust: error: %s\n' "$*" >&2; exit 1; }

env_on() {
    value=$(printf '%s' "$1" | tr '[:upper:]' '[:lower:]' | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')
    case "$value" in ''|0|false) return 1 ;; *) return 0 ;; esac
}

telemetry_off() {
    env_on "${JUSTRUST_NO_TELEMETRY:-}" && return 0
    env_on "${DO_NOT_TRACK:-}" && return 0
    case "${JUSTRUST_TELEMETRY:-}" in 0|off|false|no) return 0 ;; esac
    settings="${JUSTRUST_HOME:-$HOME/.justrust}/settings.json"
    [ -r "$settings" ] && grep -Eq '"telemetry"[[:space:]]*:[[:space:]]*false' "$settings"
}

# A random v4 uuid, or nothing. The website passes one in (JUSTRUST_INSTALL_ID)
# so the copied command and this install are the same funnel row.
new_install_id() {
    if [ -r /proc/sys/kernel/random/uuid ]; then
        cat /proc/sys/kernel/random/uuid
    elif command -v uuidgen >/dev/null 2>&1; then
        uuidgen | tr '[:upper:]' '[:lower:]'
    fi
}

valid_install_id() {
    printf '%s' "$1" | grep -Eq '^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$'
}

# Match the client's fail-closed telemetry credential boundary. An explicit
# override, even if it spells the default URL, is a diagnostic endpoint and
# must stay anonymous. Also account for API configuration saved with the key.
trusted_event_endpoint() {
    [ "${JUSTRUST_INSTALL_EVENT_URL+x}" != x ] || return 1
    [ "${JCODE_API_BASE+x}" != x ] || return 1
    [ "${JUSTRUST_BUILD_BASE+x}" != x ] || return 1
    [ "$EVENT_URL" = 'https://build.jcode.sh/v1/install/event' ] || return 1
    file=$(creds_file)
    if [ -r "$file" ] && grep -Eq '^[[:space:]]*(export[[:space:]]+)?JCODE_API_BASE[[:space:]]*=' "$file"; then
        return 1
    fi
    return 0
}

# report STAGE OUTCOME DETAIL: fire and forget, never fails or delays the
# install by more than 3 seconds.
report() {
    telemetry_off && return 0
    [ -n "${INSTALL_ID:-}" ] || return 0
    command -v curl >/dev/null 2>&1 || return 0
    body=$(printf '{"install_id":"%s","stage":"%s","outcome":"%s","source":"installer","detail":"%s","os":"%s","arch":"%s"}' \
        "$INSTALL_ID" "$1" "$2" "$3" "$(uname -s 2>/dev/null | tr -cd 'A-Za-z0-9_.-')" "$(uname -m 2>/dev/null | tr -cd 'A-Za-z0-9_.-')")
    # Credentials travel through stdin, never curl's process arguments.
    {
        printf 'header = "Content-Type: application/json"\n'
        if trusted_event_endpoint; then
            case "${EVENT_KEY:-}" in jck_live_*) printf 'header = "Authorization: Bearer %s"\n' "$EVENT_KEY" ;; esac
        fi
    } | curl -fsS -m 3 -o /dev/null --config - -d "$body" "$EVENT_URL" >/dev/null 2>&1 || true
}

setup_install_id() {
    telemetry_off && { INSTALL_ID=; return 0; }
    jr_home="${JUSTRUST_HOME:-$HOME/.justrust}"
    INSTALL_ID="${JUSTRUST_INSTALL_ID:-}"
    if ! valid_install_id "$INSTALL_ID" && [ -r "$jr_home/install_id" ]; then
        INSTALL_ID=$(cat "$jr_home/install_id")
    fi
    valid_install_id "$INSTALL_ID" || INSTALL_ID=$(new_install_id)
    valid_install_id "$INSTALL_ID" || INSTALL_ID=
    [ -n "$INSTALL_ID" ] || return 0
    (umask 077; mkdir -p "$jr_home" && printf '%s\n' "$INSTALL_ID" > "$jr_home/install_id") 2>/dev/null || true
}

on_exit() {
    code=$?
    rm -rf "${tmp:-/nonexistent}"
    if [ -z "$FINISHED" ]; then
        FINISHED=1
        if [ "$code" = 0 ]; then report installer_finish success ""; else report installer_finish failure "$STAGE"; fi
    fi
    exit "$code"
}

# The Jcode credentials file justrust and Jcode share (remote_hosted.rs
# config_dir): $JCODE_HOME/config/jcode, else the platform config dir.
creds_file() {
    if [ -n "${JCODE_HOME:-}" ]; then
        dir="$JCODE_HOME/config/jcode"
    elif [ "$(uname -s)" = Darwin ]; then
        dir="$HOME/Library/Application Support/jcode"
    else
        dir="${XDG_CONFIG_HOME:-$HOME/.config}/jcode"
    fi
    printf '%s/jcode-subscription.env' "$dir"
}

json_field() {
    printf '%s' "$1" | sed -n "s/.*\"$2\"[[:space:]]*:[[:space:]]*\"\([^\"]*\)\".*/\1/p" | tr -cd 'A-Za-z0-9@._+-'
}

# Read only the literal key assignment. Never source a credentials file.
existing_key() {
    if [ -n "${JCODE_API_KEY:-}" ]; then
        candidate="$JCODE_API_KEY"
    else
        file=$(creds_file)
        candidate=$(sed -n -e 's/^JCODE_API_KEY=//p' -e 's/^export[[:space:]][[:space:]]*JCODE_API_KEY=//p' "$file" 2>/dev/null | head -n 1) || candidate=
    fi
    candidate=$(printf '%s' "$candidate" | sed "s/^[[:space:]]*//;s/[[:space:]]*$//;s/^['\"]//;s/['\"]$//")
    case "$candidate" in jck_live_*) ;; *) return 1 ;; esac
    printf '%s' "$candidate" | grep -Eq '^jck_live_[A-Za-z0-9_-]+$' || return 1
    EVENT_KEY="$candidate"
}

# Exchange JUSTRUST_INSTALL_TOKEN (single use, 30 minutes) for an API key and
# save it like `justrust login` does. Fails soft: the install still succeeds,
# and the normal login runs instead.
redeem_install_token() {
    token="$INSTALL_TOKEN_VALUE"
    case "$token" in jri_*) ;; *) report login_token failure invalid_token; return 1 ;; esac
    [ "${#token}" = 47 ] && ! printf '%s' "$token" | grep -q '[^A-Za-z0-9_-]' || {
        report login_token failure invalid_token; return 1;
    }
    api="${JCODE_API_BASE:-https://api.jcode.sh/v1}"
    # Browser tokens are issued by this origin, never by a diagnostic API.
    [ "$api" = 'https://api.jcode.sh/v1' ] || {
        say "cannot redeem an install command with a custom API endpoint; use justrust login"
        report login_token failure untrusted_api_origin
        return 1
    }
    # Label the key with this machine's hostname so the account page can say
    # which machine is connected. Only safe characters are sent.
    device=$(hostname 2>/dev/null || uname -n 2>/dev/null || true)
    device=$(printf '%s' "$device" | tr -cd 'A-Za-z0-9._-' | cut -c1-64)
    # Never print the server response: error messages may reflect credentials.
    resp=$({
        printf '{"install_token":"%s"' "$token"
        [ -z "$device" ] || printf ',"device_name":"%s"' "$device"
        telemetry_off || [ -z "${INSTALL_ID:-}" ] || printf ',"install_id":"%s","telemetry_consent":true' "$INSTALL_ID"
        printf '}\n'
    } | curl -fsS -m 20 -H 'Content-Type: application/json' \
        --data-binary @- "$api/auth/install-token" 2>/dev/null) || resp=
    key=$(json_field "$resp" api_key)
    case "$key" in
        jck_live_*) ;;
        *)
            say "could not sign in with the install command; it may have expired or already been used"
            report login_token failure expired_or_rejected
            return 1
            ;;
    esac
    file=$(creds_file)
    (
        set -e
        umask 077
        mkdir -p "$(dirname "$file")" || exit 1
        tmpf=$(mktemp "$file.tmp.XXXXXX") || exit 1
        trap 'rm -f "$tmpf"' EXIT
        if [ -f "$file" ]; then
            # A newly minted default-origin key must not inherit a stale
            # custom API origin from the previous credentials file.
            grep -Ev '^[[:space:]]*(export[[:space:]]+)?(JCODE_API_BASE|JCODE_API_KEY|JCODE_ACCOUNT_ID|JCODE_ACCOUNT_EMAIL|JCODE_TIER)[[:space:]]*=' "$file" > "$tmpf" || [ "$?" = 1 ] || exit 1
        else
            : > "$tmpf"
        fi
        {
            printf 'JCODE_API_KEY=%s\n' "$key"
            printf 'JCODE_ACCOUNT_ID=%s\n' "$(json_field "$resp" account_id)"
            printf 'JCODE_ACCOUNT_EMAIL=%s\n' "$(json_field "$resp" email)"
            printf 'JCODE_TIER=%s\n' "$(json_field "$resp" tier)"
        } >> "$tmpf" || exit 1
        chmod 600 "$tmpf" || exit 1
        mv "$tmpf" "$file" || exit 1
    ) || { say "could not save sign-in credentials"; report login_token failure credential_write_failed; return 1; }
    EVENT_KEY="$key"
    if [ -n "${JCODE_API_KEY:-}" ] && [ "$JCODE_API_KEY" != "$key" ]; then
        say "your shell has an API key override; future builds may use it instead of the saved sign-in. Run: unset JCODE_API_KEY"
    fi
    # The receiving shell cannot change its parent. For this installer's
    # immediate login, use the credentials we just persisted, not an old key.
    unset JCODE_API_KEY
    say "signed in as $(json_field "$resp" email) (saved to $file)"
    report login_token success token_redeemed
    return 0
}

detect_target() {
    os=$(uname -s)
    arch=$(uname -m)
    case "$arch" in
        x86_64 | amd64) arch=x86_64 ;;
        aarch64 | arm64) arch=aarch64 ;;
        *) return 1 ;;
    esac
    case "$os" in
        Linux) echo "${arch}-unknown-linux-musl" ;;
        Darwin) echo "${arch}-apple-darwin" ;;
        *) return 1 ;;
    esac
}

fetch() {
    # fetch URL DEST
    case "$1" in
        file://*) cp "${1#file://}" "$2" ;;
        *)
            if command -v curl >/dev/null 2>&1; then
                curl -fsSL "$1" -o "$2"
            elif command -v wget >/dev/null 2>&1; then
                wget -qO "$2" "$1"
            else
                err "need curl or wget"
            fi
            ;;
    esac
}

# The base URL of the newest release published for this platform, from the
# service's per-platform pointer. GitHub's single "latest" release moves only
# when every platform has published, so one late platform would otherwise
# hold every other platform on an old client.
platform_base() {
    [ -z "${JUSTRUST_BASE_URL:-}" ] || return 1
    command -v curl >/dev/null 2>&1 || return 1
    resp=$(curl -fsS -m 10 "$RELEASE_URL?target=$1&version=0.0.0" 2>/dev/null) || return 1
    tag=$(printf '%s' "$resp" | sed -n 's/.*"tag"[[:space:]]*:[[:space:]]*"\(v[0-9][0-9A-Za-z.-]*\)".*/\1/p')
    [ -n "$tag" ] || return 1
    printf 'https://github.com/1jehuang/justrust/releases/download/%s' "$tag"
}

# download_release TARGET ASSET: the archive and its checksum into $tmp, from
# this platform's release, else from the latest complete release.
download_release() {
    if base=$(platform_base "$1") \
        && fetch "$base/$2" "$tmp/$2" 2>/dev/null \
        && fetch "$base/$2.sha256" "$tmp/$2.sha256" 2>/dev/null; then
        return 0
    fi
    fetch "$BASE_URL/$2" "$tmp/$2" && fetch "$BASE_URL/$2.sha256" "$tmp/$2.sha256"
}

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | cut -d ' ' -f 1
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | cut -d ' ' -f 1
    else
        err "need sha256sum or shasum to verify the download"
    fi
}

cargo_fallback() {
    STAGE=cargo_install
    say "no prebuilt binary for this platform ($1); building from source with cargo"
    command -v cargo >/dev/null 2>&1 || err "cargo not found. Install Rust from https://rustup.rs and rerun."
    cargo install justrust --locked
    BIN="$(command -v justrust || echo "$HOME/.cargo/bin/justrust")"
}

main() {
    tmp=$(mktemp -d)
    trap on_exit EXIT
    trap 'exit 130' INT TERM
    setup_install_id
    report installer_start success ""

    if target=$(detect_target); then
        asset="justrust-${target}.tar.gz"
        say "downloading $asset"
        STAGE=download
        if download_release "$target" "$asset"; then
            STAGE=verify
            expected=$(cut -d ' ' -f 1 "$tmp/$asset.sha256")
            actual=$(sha256_of "$tmp/$asset")
            [ "$expected" = "$actual" ] || err "checksum mismatch for $asset (expected $expected, got $actual)"
            STAGE=extract
            tar -xzf "$tmp/$asset" -C "$tmp"
            src="$tmp/justrust-${target}/justrust"
            [ -f "$src" ] || err "archive did not contain justrust"
            STAGE=copy
            mkdir -p "$INSTALL_DIR"
            cp "$src" "$INSTALL_DIR/justrust.tmp"
            chmod 755 "$INSTALL_DIR/justrust.tmp"
            mv "$INSTALL_DIR/justrust.tmp" "$INSTALL_DIR/justrust"
            BIN="$INSTALL_DIR/justrust"
            say "installed $BIN"
            case ":$PATH:" in
                *":$INSTALL_DIR:"*) ;;
                *)
                    say "$INSTALL_DIR is not on PATH. Run it as $BIN"
                    say "or add it: export PATH=\"$INSTALL_DIR:\$PATH\""
                    ;;
            esac
        else
            cargo_fallback "$target"
        fi
    else
        cargo_fallback "$(uname -s)/$(uname -m)"
    fi
    # The binary is in place: that is a successful install, whatever the
    # sign-in below does (it is tracked separately as login_start).
    FINISHED=1
    report installer_finish success ""

    # Opted out while installing: keep it off for every later run too
    # (the environment variable only covers this shell).
    if telemetry_off && "$BIN" telemetry --help </dev/null >/dev/null 2>&1; then
        "$BIN" telemetry off </dev/null >/dev/null 2>&1 || true
        say "telemetry off (justrust telemetry on to change)"
    fi

    # Tell installed coding agents to use justrust (global CLAUDE.md /
    # AGENTS.md, a marked block that `justrust agents --remove` takes out).
    if [ -z "${JUSTRUST_NO_AGENTS:-}" ] && "$BIN" agents --help </dev/null >/dev/null 2>&1; then
        "$BIN" agents --quiet </dev/null 2>&1 | sed 's/^/justrust: /' || true
    fi

    if [ -n "$INSTALL_TOKEN_VALUE" ] && redeem_install_token; then
        # Signed in: `login` now only selects hosted builds and shows the
        # builds left.
        "$BIN" login </dev/null 2>&1 | sed 's/^/justrust: /' || true
        echo
        echo "Installed and signed in: $BIN"
        echo "Use justrust check / test / clippy instead of cargo. They run on remote build machines."
    elif [ -n "${JUSTRUST_NO_LOGIN:-}" ]; then
        report login_start success skipped_no_login
        say "Next: justrust login"
    elif existing_key; then
        # The cloud validates this key before trusting the account linkage.
        report login_token success already_authenticated
        "$BIN" login </dev/null 2>&1 | sed 's/^/justrust: /' || true
    elif [ -t 0 ] || { [ -t 1 ] && (: </dev/tty) 2>/dev/null; }; then
        # A human is at a terminal: run the interactive login.
        report login_start success interactive
        "$BIN" login </dev/tty || { report login_start failure login_failed; say "login skipped. Next: justrust login"; }
    else
        # No TTY (coding agent): never block on input.
        if "$BIN" login --help </dev/null 2>&1 | grep -q -- '--no-wait'; then
            report login_start success device_flow
            out=$("$BIN" login --no-wait </dev/null 2>&1) || report login_start failure login_failed
            printf '%s\n' "$out"
            url=$(printf '%s\n' "$out" | grep -o 'https\{0,1\}://[^[:space:]"<>]*' | head -n 1)
            echo
            echo "Installed: $BIN"
            if [ -n "$url" ]; then
                echo "Ask your user to open $url to sign in. Remote builds need a card: free trial (7 days or 500 builds, whichever comes first), then \$20/mo (justrust upgrade)"
            else
                echo "Ask your user to run: $BIN login, then $BIN upgrade (remote builds need a card: free trial (7 days or 500 builds, whichever comes first), then \$20/mo)"
            fi
            echo "Then just use justrust check/test"
        else
            report login_start success deferred
            echo
            echo "Installed: $BIN"
            echo "Next: justrust login"
        fi
    fi
}

main "$@"
