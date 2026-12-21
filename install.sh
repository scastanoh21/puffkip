#!/bin/sh
# Bootstrap only. The verified native binary owns installation and rollback.
#
# Environment:
#   PUFFKIP_REPO=OWNER/REPO       Read releases from another repository through
#                                 an authenticated gh, exactly like --repo. The
#                                 flag wins. The value is validated and echoed
#                                 to stderr, and it never changes the pinned
#                                 signing key. Unset it for the public release.
#   PUFFKIP_REQUIRE_SIGNATURE=1   Refuse to run or install anything unless the
#                                 archive carries a valid minisign signature or
#                                 a GitHub build provenance attestation.
#   PUFFKIP_MINISIGN_PUBKEY=KEY   Trust this minisign public key instead of the
#                                 pinned one, for forks that sign their own.
#
# SHA-256 detects corruption. Only the signature authenticates the publisher.
main() {
set +x
set -eu
umask 077
unset GH_DEBUG DEBUG GH_TRACE GIT_TRACE GIT_CURL_VERBOSE TAR_OPTIONS
export GH_PROMPT_DISABLED=1 GH_NO_UPDATE_NOTIFIER=1
PUFFKIP_VERSION=0.17.0
# Minisign public key of the release signer. Empty until a release key is
# provisioned. The release workflow refuses to sign with any other key.
PUFFKIP_PUBKEY=
PUFFKIP_OFFICIAL_REPO=scastanoh21/puffkip
fail() { printf '%s\n' "$*" >&2; exit 1; }
# Exit status 3 is reserved for a failed publisher check. The updater reads it.
unsigned() { printf '%s\n' "$*" >&2; exit 3; }
usage() {
    echo 'Usage: sh install.sh [--version X.Y.Z] | --from ARCHIVE.tar.gz | --repo OWNER/REPO [--version X.Y.Z | --run ID]'
}
valid_version() {
    printf '%s' "$1" | LC_ALL=C grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' &&
        case "$1" in *[!0-9.]*) return 1;; esac
}
valid_repo() {
    case "$1" in -*|.*|*[!A-Za-z0-9_./-]*|*/.|*/..|*/-*) return 1 ;; esac
    printf '%s' "$1" | LC_ALL=C grep -Eq '^[A-Za-z0-9_.-]{1,39}/[A-Za-z0-9_.-]{1,100}$'
}
local_file=
repo=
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
require=${PUFFKIP_REQUIRE_SIGNATURE:-0}
case "$require" in 0|1) ;; *) fail 'PUFFKIP_REQUIRE_SIGNATURE must be 0 or 1.' ;; esac
pubkey=${PUFFKIP_MINISIGN_PUBKEY:-$PUFFKIP_PUBKEY}
if [ -n "$pubkey" ]; then
    # A minisign public key is 42 bytes, 56 base64 characters, Ed25519 tagged.
    case "$pubkey" in RW*) ;; *) fail 'Invalid minisign public key.' ;; esac
    printf '%s' "$pubkey" | LC_ALL=C grep -Eq '^[A-Za-z0-9+/]{56}$' || fail 'Invalid minisign public key.'
fi
if [ -z "$repo" ] && [ -z "$local_file" ] && [ -n "${PUFFKIP_REPO:-}" ]; then
    # The environment can outlive the shell that set it. Say where bytes come from.
    repo=$PUFFKIP_REPO
    valid_repo "$repo" || fail 'Invalid PUFFKIP_REPO. Expected OWNER/REPO.'
    printf 'Using releases from %s (PUFFKIP_REPO). Unset it for the public release.\n' "$repo" >&2
fi
# Fetch a detached signature only when something here can check it.
want_signature=0
if [ -n "$pubkey" ] && command -v minisign >/dev/null; then want_signature=1; fi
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
    if [ -f "$local_file.minisig" ]; then cp "$local_file.minisig" "$tmp/minisig"; fi
else
    if [ -n "$repo" ]; then
        valid_repo "$repo" || fail 'Invalid repository. Specify --repo OWNER/REPO or --from ARCHIVE.'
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
        # Optional asset. Its absence is judged below, after the checksum.
        [ "$want_signature" = 0 ] ||
            gh release download "v$version" -R "$repo" -p "$file.minisig" -D "$tmp" >/dev/null 2>&1 || true
    else
        version=${version:-$PUFFKIP_VERSION}
        valid_version "$version" || fail 'Invalid version.'
        file=puffkip-$version-$target.tar.gz
        command -v curl >/dev/null || fail 'Install curl or use --from.'
        curl -q --connect-timeout 10 --max-time 120 --fail --location --proto '=https' --proto-redir '=https' --silent --show-error \
            -o "$tmp/$file" "https://github.com/$PUFFKIP_OFFICIAL_REPO/releases/download/v$version/$file" ||
            fail 'Download failed. Check network access and release assets.'
        curl -q --connect-timeout 10 --max-time 120 --fail --location --proto '=https' --proto-redir '=https' --silent --show-error \
            -o "$tmp/$file.sha256" "https://github.com/$PUFFKIP_OFFICIAL_REPO/releases/download/v$version/$file.sha256" ||
            fail 'Download failed. Check network access and release assets.'
        [ "$want_signature" = 0 ] ||
            curl -q --connect-timeout 10 --max-time 120 --fail --location --proto '=https' --proto-redir '=https' --silent \
                -o "$tmp/$file.minisig" "https://github.com/$PUFFKIP_OFFICIAL_REPO/releases/download/v$version/$file.minisig" 2>/dev/null ||
            rm -f -- "$tmp/$file.minisig"
    fi
    mv "$tmp/$file" "$tmp/archive"
    mv "$tmp/$file.sha256" "$tmp/digest"
    if [ -f "$tmp/$file.minisig" ]; then mv "$tmp/$file.minisig" "$tmp/minisig"; fi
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
# Authenticate the publisher before any downloaded byte is executed. A detached
# minisign signature is checked against the pinned key. A present signature that
# does not verify always fails. Required mode also accepts GitHub build
# provenance from the release workflow of the selected repository.
signed=none
if [ -n "$pubkey" ] && [ -f "$tmp/minisig" ] && command -v minisign >/dev/null; then
    minisign -Vq -P "$pubkey" -x "$tmp/minisig" -m "$tmp/archive" >/dev/null 2>&1 ||
        unsigned 'Signature mismatch. The archive is not signed by the pinned release key.'
    signed=minisign
elif [ "$require" = 1 ] && command -v gh >/dev/null; then
    attested=${repo:-$PUFFKIP_OFFICIAL_REPO}
    if gh attestation verify "$tmp/archive" --repo "$attested" \
        --signer-workflow "$attested/.github/workflows/packages.yml" >/dev/null 2>&1; then
        signed=attestation
    fi
fi
if [ "$signed" = none ]; then
    [ "$require" = 0 ] || unsigned 'Signature required but not verified. Need a .minisig, the pinned key and minisign, or gh with a build provenance attestation.'
    [ -z "$pubkey" ] || printf '%s\n' 'Signature not verified. Check minisign and the matching .minisig file. Set PUFFKIP_REQUIRE_SIGNATURE=1 to require proof.' >&2
fi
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
