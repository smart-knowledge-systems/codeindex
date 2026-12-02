#!/bin/sh
# Installs a cidx release from the project CDN:
#   curl -fsSL https://cdn.fugl.dev/cidx/install.sh | sh -s -- [--version X.Y.Z] [--cpu] [--prefix DIR]
# Everything is defined before main runs, and main runs inside a brace group on the last line, which
# the shell parses whole before running, so a download truncated anywhere installs nothing. The
# trap below fails such a download, and main clears it.
set -eu
trap 'printf "cidx-install: error: the installer is incomplete; download it again\n" >&2; exit 1' EXIT

DEFAULT_BASE_URL="https://cdn.fugl.dev/cidx"

usage() {
    cat <<'EOF'
Usage: install.sh [--version X.Y.Z] [--cpu] [--prefix DIR] [--base-url URL]

  --version X.Y.Z  Release to install. Defaults to the latest release.
  --cpu            Install the CPU build instead of the MLX build.
  --prefix DIR     Install bin/cidx under DIR. Defaults to ~/.local.
  --base-url URL   Release host. Defaults to CIDX_RELEASE_BASE_URL or
                   https://cdn.fugl.dev/cidx. Use HTTPS or loopback HTTP.
EOF
}

say() {
    printf 'cidx-install: %s\n' "$*" >&2
}

die() {
    say "error: $*"
    exit 1
}

require_command() {
    command -v "$1" >/dev/null 2>&1 || die "missing required command: $1"
}

# uname -m reports x86_64 in a shell running under Rosetta on Apple Silicon, so ask the hardware.
check_platform() {
    os=$(uname -s)
    [ "$os" = Darwin ] || die "unsupported platform $os; cidx releases support macOS on Apple Silicon (arm64) only"
    [ "$(sysctl -n hw.optional.arm64 2>/dev/null)" = 1 ] ||
        die "unsupported platform $os $(uname -m); cidx releases support macOS on Apple Silicon (arm64) only"
    if [ "$(sysctl -n sysctl.proc_translated 2>/dev/null)" = 1 ]; then
        say "this shell runs under Rosetta; installing the native arm64 build"
    fi
}

# Whether dotted version $1 is at least dotted version $2.
version_at_least() {
    have=$1.
    need=$2.
    while [ -n "$need" ]; do
        have_part=${have%%.*}
        need_part=${need%%.*}
        have=${have#*.}
        need=${need#*.}
        [ "${have_part:-0}" -eq "$need_part" ] || {
            [ "${have_part:-0}" -gt "$need_part" ]
            return
        }
    done
}

check_macos_version() {
    minimum=$(json_value "$1" "targets.$2.minimum_macos") ||
        die "release $version lists no minimum macOS for $2"
    current=$(sw_vers -productVersion) || die "could not read the macOS version"
    for value in "$minimum" "$current"; do
        case "$value" in "" | *[!0-9.]* | .* | *. | *..*) die "unreadable macOS version '$value'" ;; esac
    done
    version_at_least "$current" "$minimum" || die "cidx $version ($2) needs macOS $minimum or later; this Mac runs $current"
}

check_version() {
    case "$1" in
    "" | *[!0-9A-Za-z.-]*) die "invalid version '$1'; expected X.Y.Z or X.Y.Z-prerelease" ;;
    esac
    printf '%s\n' "$1" | grep -Eq '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$' ||
        die "invalid version '$1'; expected X.Y.Z or X.Y.Z-prerelease"
}

refuse_base_url() {
    die "refusing base URL '$1'; use HTTPS or an HTTP loopback address"
}

# Userinfo in the authority would let a loopback-looking prefix name another host, so the
# authority must hold no @ and an HTTP host must be exactly a loopback name with an optional port.
check_base_url() {
    case "$1" in
    https://*) rest=${1#https://} ;;
    http://*) rest=${1#http://} ;;
    *) refuse_base_url "$1" ;;
    esac
    authority=${rest%%/*}
    case "$authority" in
    "" | *@* | *[!A-Za-z0-9.:\[\]_~%-]*) refuse_base_url "$1" ;;
    esac
    case "$1" in https://*) return 0 ;; esac
    case "$authority" in
    127.0.0.1 | localhost | "[::1]") ;;
    127.0.0.1:* | localhost:* | "[::1]:"*)
        case "${authority##*:}" in "" | *[!0-9]*) refuse_base_url "$1" ;; esac
        ;;
    *) refuse_base_url "$1" ;;
    esac
}

download() {
    curl --fail --silent --show-error --proto '=https,http' --retry 2 --output "$2" "$1" ||
        die "download failed: $1"
}

json_value() {
    plutil -extract "$2" raw -o - "$1" 2>/dev/null
}

latest_version() {
    download "$base_url/releases/latest.json" "$work/latest.json"
    json_value "$work/latest.json" version || die "latest.json names no version"
}

sha256_of() {
    shasum -a 256 "$1" | cut -d ' ' -f 1
}

print_requirements() {
    index=0
    while requirement=$(json_value "$1" "targets.$2.requirements.$index"); do
        say "requires: $requirement"
        index=$((index + 1))
    done
}

install_files() {
    mkdir -p "$prefix/bin" "$prefix/share/doc/cidx"
    staged="$prefix/bin/.cidx.install.$$"
    cp "$work/unpacked/bin/cidx" "$staged"
    chmod 755 "$staged"
    mv -f "$staged" "$prefix/bin/cidx"
    staged=""
    for doc in LICENSE README.md THIRD-PARTY-LICENSES.txt; do
        cp "$work/unpacked/$doc" "$prefix/share/doc/cidx/$doc"
    done
}

# The installed cidx checks the runtime itself, so the installer holds no copy of the pinned digests.
report_runtime() {
    if ! runtime_status=$("$prefix/bin/cidx" runtime status 2>/dev/null); then
        say "warning: cidx runtime status failed, so the installer could not tell whether cidx finds"
        say "an MLX runtime. Run cidx runtime status to see why."
        return
    fi
    case "$runtime_status" in
    *'"verification": "sha256"'*)
        say "cidx found an MLX runtime that matches the one it was tested with."
        ;;
    *'"verification": "unpinned"'*)
        say "CIDX_MLX_DIR names the MLX runtime cidx loads; cidx runs it without checking its digests."
        ;;
    *'"error": "no usable MLX runtime: CIDX_MLX_DIR'*)
        say "cidx cannot use the MLX runtime CIDX_MLX_DIR names, and tries no other place while it is"
        say "set. Set CIDX_MLX_DIR to the absolute path of a complete runtime, or unset it so cidx uses"
        say "Ollama's runtime or the one cidx runtime fetch installs. cidx runtime status shows why."
        ;;
    *)
        say "cidx found no MLX runtime that matches the one it was tested with: Ollama is missing from"
        say "/Applications and ~/Applications, or its runtime is from another Ollama version. Run"
        say "cidx runtime fetch to install the tested runtime. Until then the light model runs on the CPU"
        say "and the full model refuses to load. cidx runtime status shows what cidx found."
        ;;
    esac
}

report_installed() {
    say "installed $prefix/bin/cidx and its notices in $prefix/share/doc/cidx"
    if installed=$("$prefix/bin/cidx" --version 2>/dev/null); then
        say "$installed"
    else
        say "warning: $prefix/bin/cidx --version failed"
    fi
    [ "$build" != mlx ] || report_runtime
    case ":$PATH:" in
    *":$prefix/bin:"*) ;;
    *) say "add $prefix/bin to PATH, for example: export PATH=\"$prefix/bin:\$PATH\"" ;;
    esac
    say "remove cidx by deleting $prefix/bin/cidx and $prefix/share/doc/cidx"
}

main() {
    trap - EXIT
    version=""
    build=mlx
    prefix="$HOME/.local"
    base_url="${CIDX_RELEASE_BASE_URL:-$DEFAULT_BASE_URL}"
    while [ $# -gt 0 ]; do
        case "$1" in
        --version) [ $# -ge 2 ] || die "--version needs a value"; version=$2; shift 2 ;;
        --prefix) [ $# -ge 2 ] || die "--prefix needs a value"; prefix=$2; shift 2 ;;
        --base-url) [ $# -ge 2 ] || die "--base-url needs a value"; base_url=$2; shift 2 ;;
        --cpu) build=cpu; shift ;;
        -h | --help) usage; exit 0 ;;
        *) usage >&2; die "unknown option: $1" ;;
        esac
    done
    check_platform
    for tool in curl shasum tar plutil sw_vers; do require_command "$tool"; done
    base_url=${base_url%/}
    check_base_url "$base_url"
    [ -n "$prefix" ] || die "--prefix needs a directory"
    case "$prefix" in /*) ;; *) prefix="$PWD/$prefix" ;; esac

    staged=""
    work=$(mktemp -d "${TMPDIR:-/tmp}/cidx-install.XXXXXX")
    trap 'rm -rf "$work"; [ -z "$staged" ] || rm -f "$staged"' EXIT
    trap 'exit 1' HUP INT TERM

    [ -n "$version" ] || version=$(latest_version)
    check_version "$version"
    target="aarch64-apple-darwin-$build"
    release_url="$base_url/releases/$version"

    say "installing cidx $version ($target) into $prefix"
    download "$release_url/manifest.json" "$work/manifest.json"
    [ "$(json_value "$work/manifest.json" version)" = "$version" ] ||
        die "manifest at $release_url does not describe version $version"
    file=$(json_value "$work/manifest.json" "targets.$target.file") ||
        die "release $version has no $target build"
    expected=$(json_value "$work/manifest.json" "targets.$target.sha256") ||
        die "release $version lists no sha256 for $target"
    case "$file" in */* | .*) die "manifest names an unsafe file '$file'" ;; esac
    check_macos_version "$work/manifest.json" "$target"

    download "$release_url/$file" "$work/$file"
    actual=$(sha256_of "$work/$file")
    [ "$actual" = "$expected" ] || die "sha256 mismatch for $file: expected $expected, got $actual"
    # A link in the tarball could point an installed file anywhere on this Mac.
    listing=$(tar -tvzf "$work/$file") || die "could not list $file"
    if printf '%s\n' "$listing" | grep -qv '^[-d]'; then
        die "$file holds a link or special file; only regular files and directories are allowed"
    fi

    mkdir "$work/unpacked"
    tar -xzf "$work/$file" -C "$work/unpacked" bin/cidx LICENSE README.md THIRD-PARTY-LICENSES.txt
    [ -f "$work/unpacked/bin/cidx" ] && [ ! -L "$work/unpacked/bin/cidx" ] ||
        die "$file does not contain a regular bin/cidx"

    install_files
    print_requirements "$work/manifest.json" "$target"
    report_installed
}

{ main "$@"; }
