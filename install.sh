#!/bin/sh
# Bootstrap only. The verified native binary owns installation and rollback.
main() {
set +x
set -eu
umask 077
unset GH_DEBUG DEBUG GH_TRACE GIT_TRACE GIT_CURL_VERBOSE TAR_OPTIONS
export GH_PROMPT_DISABLED=1 GH_NO_UPDATE_NOTIFIER=1
PUFFKIP_VERSION=0.13.0
fail() { printf '%s\n' "$*" >&2; exit 1; }
usage() {
    echo 'Usage: sh install.sh [--version X.Y.Z] | --from ARCHIVE.tar.gz | --repo OWNER/REPO [--version X.Y.Z | --run ID]'
}
valid_version() {
    printf '%s' "$1" | LC_ALL=C grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' &&
        case "$1" in *[!0-9.]*) return 1;; esac
}
local_file=
repo=${PUFFKIP_REPO:-}
version=
run_id=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --from|--archive) local_file=${2:?missing archive}; shift 2 ;;
        --run) run_id=${2:?missing Actions run ID}; shift 2 ;;
        --repo) repo=${2:?missing repository}; shift 2 ;;
        --version) version=${2:?missing version}; version=${version#v}; valid_version "$version" || fail "Invalid version."; shift 2 ;;
        --help|-h) usage; exit 0 ;;
        *) usage >&2; exit 2 ;;
    esac
done
case "$(uname -s)-$(uname -m)" in
    Darwin-arm64) target=aarch64-apple-darwin ;;
    Linux-x86_64) target=x86_64-unknown-linux-musl ;;
    Linux-aarch64|Linux-arm64) target=aarch64-unknown-linux-musl ;;
    *) fail 'Supported platforms are Apple Silicon and Linux amd64/arm64.' ;;
esac
tmp=$(mktemp -d "${TMPDIR:-/tmp}/puffkip.XXXXXXXX") || exit 1
trap 'rm -rf -- "$tmp"' EXIT
trap 'exit 1' INT TERM HUP
if [ -n "$local_file" ]; then
    [ -z "$run_id" ] || fail 'Use either --from or --run.'
    case "$local_file" in /*) ;; *) local_file="$PWD/$local_file" ;; esac
    file=${local_file##*/}
    case "$target:$file" in
        x86_64-unknown-linux-musl:*-x86_64-unknown-linux-gnu.tar.gz) target=x86_64-unknown-linux-gnu ;;
        aarch64-unknown-linux-musl:*-aarch64-unknown-linux-gnu.tar.gz) target=aarch64-unknown-linux-gnu ;;
    esac
    [ -f "$local_file" ] && [ -f "$local_file.sha256" ] || fail 'Need archive and adjacent .sha256 file.'
    cp "$local_file" "$tmp/archive"
    cp "$local_file.sha256" "$tmp/digest"
else
    if [ -n "$repo" ]; then
        case "$repo" in -*|*[!A-Za-z0-9_./-]*) fail 'Specify --repo OWNER/REPO or --from ARCHIVE.' ;; esac
        printf '%s' "$repo" | grep -Eq '^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$' || fail 'Invalid repository.'
    fi
    if [ -n "$run_id" ]; then
        [ -n "$repo" ] || fail 'Specify --repo OWNER/REPO or --from ARCHIVE.'
        command -v gh >/dev/null || fail 'Install and authenticate gh or use --from.'
        case "$run_id" in *[!0-9]*) fail 'Expected a numeric Actions run ID.' ;; esac
        gh run download "$run_id" -R "$repo" -n "puffkip-$target" -D "$tmp" >/dev/null 2>&1 ||
            fail 'Actions download failed. Check access, run ID and artifact retention.'
        set -- "$tmp"/puffkip-*-"$target".tar.gz
        [ "$#" = 1 ] && [ -f "$1" ] || fail 'Expected one native archive.'
        file=${1##*/}
    elif [ -n "$repo" ]; then
        command -v gh >/dev/null || fail 'Install and authenticate gh or use --from.'
        if [ -z "$version" ]; then
            tag=$(gh release view -R "$repo" --json tagName --jq .tagName 2>/dev/null) ||
                fail 'Cannot read release. Check gh authentication or use --from.'
            version=${tag#v}
        fi
        valid_version "$version" || fail 'Invalid version.'
        file=puffkip-$version-$target.tar.gz
        gh release download "v$version" -R "$repo" -p "$file" -p "$file.sha256" -D "$tmp" >/dev/null 2>&1 ||
            fail 'Download failed. Check gh authentication and release assets.'
    else
        version=${version:-$PUFFKIP_VERSION}
        valid_version "$version" || fail 'Invalid version.'
        file=puffkip-$version-$target.tar.gz
        command -v curl >/dev/null || fail 'Install curl or use --from.'
        curl -q --connect-timeout 10 --max-time 120 --fail --location --proto '=https' --proto-redir '=https' --silent --show-error \
            -o "$tmp/$file" "https://github.com/scastanoh21/puffkip/releases/download/v$version/$file" ||
            fail 'Download failed. Check network access and release assets.'
        curl -q --connect-timeout 10 --max-time 120 --fail --location --proto '=https' --proto-redir '=https' --silent --show-error \
            -o "$tmp/$file.sha256" "https://github.com/scastanoh21/puffkip/releases/download/v$version/$file.sha256" ||
            fail 'Download failed. Check network access and release assets.'
    fi
    mv "$tmp/$file" "$tmp/archive"
    mv "$tmp/$file.sha256" "$tmp/digest"
fi
selected=${file#puffkip-}
selected=${selected%-$target.tar.gz}
valid_version "$selected" && [ "$file" = "puffkip-$selected-$target.tar.gz" ] ||
    fail 'Unexpected archive name or platform.'
[ -z "$version" ] || [ "$version" = "$selected" ] || fail 'Version mismatch.'
sha256() {
    if command -v sha256sum >/dev/null; then
        sha256sum
    else
        shasum -a 256
    fi
}
hash=$(sha256 < "$tmp/archive")
hash=${hash%% *}
# Compare exact sidecar bytes, including the final newline, using only the
# verifier already required for offline installs. Shell variables lose NULs.
expected=$(printf '%s  %s\n' "$hash" "$file" | sha256)
actual=$(sha256 < "$tmp/digest")
[ "$actual" = "$expected" ] || fail 'SHA-256 mismatch.'
# Stream exactly one regular member to a private path. Never unpack arbitrary paths.
member=${file%.tar.gz}/bin/puffkip
tar -tzf "$tmp/archive" > "$tmp/list"
[ "$(grep -Fxc "$member" "$tmp/list")" = 1 ] || fail 'Missing or duplicate binary.'
tar -xOzf "$tmp/archive" "$member" > "$tmp/puffkip"
chmod 700 "$tmp/puffkip"
[ "$("$tmp/puffkip" --version)" = "puffkip $selected" ] || fail 'Binary version mismatch.'
"$tmp/puffkip" __install "$hash"
printf 'export PATH="$HOME/.local/bin:$PATH"\npuffkip top --demo\n'
}
{ main "$@"; }
