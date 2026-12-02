#!/usr/bin/env bash
# Publishes an MLX runtime package that cidx runtime package wrote to the project CDN, then
# fetches it back with cidx. Run scripts/publish-runtime.sh --help for the modes.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)
# release.sh defines its CDN, wrangler and upload helpers without running when sourced.
# shellcheck source-path=SCRIPTDIR source=release.sh
source "$here/release.sh"

# Wrangler decides how objects are written, so a release host runs the version this script was
# checked with. Change it only after reading that release's notes for `r2 object put`.
readonly WRANGLER_VERSION=4.118.0
readonly RUNTIME_PREFIX=runtimes

package_dir=""
cidx=""

log() {
    printf 'publish-runtime: %s\n' "$*" >&2
}

usage() {
    cat <<'EOF'
Usage: scripts/publish-runtime.sh [--dry-run] [--resume] --cidx BIN PACKAGE_DIR

Uploads PACKAGE_DIR, a runtimes/<name>/<version> directory that
cidx runtime package wrote, to runtimes/<name>/<version>/ in the fugl-cdn
bucket, every object immutable and manifest.json last. It then fetches the
package from https://cdn.fugl.dev/runtimes with BIN into a scratch data
directory and verifies it.

  --cidx BIN   Absolute path of the mlx cidx build that loads this package.
  --dry-run    Check the package, the binary, wrangler and the CDN, and print
               the uploads instead of making them. With --resume, compare the
               objects the CDN serves and print only the missing ones.
  --resume     Finish an interrupted upload: upload only the objects the CDN
               lacks and require every object it serves to match byte for byte.

Before any upload it installs a copy of PACKAGE_DIR in a scratch data
directory and refuses unless BIN's runtime status selects that copy as
verified against its pinned digests and its manifest lists exactly the
package_files that status names. It also refuses unless every object is
absent from the CDN, or with --resume matches, and unless the installed
wrangler is the pinned version.
CIDX_RELEASE_SCRATCH names the directory that holds this run's scratch
directory. It defaults to target, and the scratch directory is removed on exit.
EOF
}

parse_args() {
    while (($#)); do
        case "$1" in
        --dry-run) dry_run=true ;;
        --resume) resume=true ;;
        --cidx)
            (($# >= 2)) || die "--cidx needs a path"
            cidx=$2
            shift
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        -*)
            usage >&2
            die "unknown option: $1"
            ;;
        *)
            [[ -z "$package_dir" ]] || die "only one package directory"
            package_dir=$1
            ;;
        esac
        shift
    done
    [[ -n "$package_dir" ]] || die "name the package directory, such as <out>/runtimes/mlx/mlx-c-0.8.0-1"
    [[ -n "$cidx" ]] || die "--cidx names the cidx binary that verifies the upload"
    [[ "$cidx" == /* && -x "$cidx" && ! -d "$cidx" ]] || die "--cidx must be an absolute path to an executable: $cidx"
    [[ -d "$package_dir" ]] || die "no package directory at $package_dir"
    package_dir=$(cd "$package_dir" && pwd -P)
    scratch_root=$(absolute_dir "$scratch_root")
}

# cidx with none of the caller's configuration, so neither CIDX_MODEL_BASE_URL nor a runtime
# override can change what it fetches or loads, and with the data dir DATA.
cidx_with_data() {
    local data=$1
    shift
    env -i HOME="$scratch/home" PATH=/usr/bin:/bin TMPDIR="$scratch/tmp" \
        CIDX_DATA_DIR="$data" GEMLET_MLX_DIR="$scratch/no-ollama" "$cidx" "$@"
}

scratch_cidx() {
    cidx_with_data "$scratch/data" "$@"
}

check_wrangler() {
    local actual
    command -v wrangler >/dev/null || die "missing required command: wrangler $WRANGLER_VERSION"
    actual=$(cd "$scratch" && wrangler --version </dev/null) || die "wrangler --version failed"
    actual=$(awk 'NF { print $NF; exit }' <<<"$actual")
    [[ "$actual" == "$WRANGLER_VERSION" ]] ||
        die "wrangler is $actual; this script is pinned to wrangler $WRANGLER_VERSION"
    log "wrangler $actual"
}

# Names each file that only one of the sorted lists REQUIRED and LISTED holds.
differences() {
    LC_ALL=C comm -3 <(printf '%s\n' "$1") <(printf '%s\n' "$2") |
        awk -F '\t' '{ print ($1 == "" ? "unexpected " $2 : "missing " $1) }' | paste -sd ' ' -
}

# The package must be the one this cidx loads: installed as a copy in a scratch data dir, it is
# the runtime cidx selects, verified by SHA-256 against its pinned digests, and its manifest
# lists exactly the files cidx requires a package to hold.
check_cidx() {
    local version_line data="$scratch/check" installed status package required listed
    version_line=$("$cidx" --version) || die "$cidx --version failed"
    [[ "$version_line" == *"features mlx)" ]] || die "$cidx is not an mlx build: $version_line"
    installed="$data/runtimes/$name/$version"
    mkdir -p "$(dirname "$installed")"
    cp -R "$package_dir" "$installed"
    status=$(cidx_with_data "$data" runtime status) || die "$cidx runtime status failed"
    package=$(jq -r '.runtime.package' <<<"$status") || die "$cidx runtime status printed no package"
    [[ "$package" == "$name/$version" ]] || die "$cidx loads $package, not $name/$version"
    jq -e --arg dir "$installed" \
        '.runtime.value == $dir and .runtime.source == "cidx data dir" and .runtime.verification == "sha256"' \
        <<<"$status" >/dev/null ||
        die "$cidx does not verify $package_dir against its pinned digests: $(jq -c .runtime <<<"$status")"
    required=$(jq -r '.package_files[]?' <<<"$status" | LC_ALL=C sort)
    [[ -n "$required" ]] || die "$cidx runtime status lists no package_files"
    listed=$(jq -r '.files[].path' "$package_dir/manifest.json" | LC_ALL=C sort)
    [[ "$listed" == "$required" ]] ||
        die "$package_dir/manifest.json does not list exactly the files $cidx requires: $(differences "$required" "$listed")"
    rm -rf "$data"
    log "verified against the pins of $version_line"
}

# The directory must hold exactly the files its manifest lists, plus the manifest, each a regular
# file with the listed size and SHA-256.
check_package() {
    local manifest="$package_dir/manifest.json" listed present path size sha256
    [[ -f "$manifest" && ! -L "$manifest" ]] || die "no manifest.json in $package_dir"
    listed=$(jq -r '.files[].path' "$manifest" | LC_ALL=C sort) || die "unreadable $manifest"
    [[ -n "$listed" ]] || die "$manifest lists no files"
    present=$(cd "$package_dir" && find . -mindepth 1 ! -name manifest.json | sed 's#^\./##' | LC_ALL=C sort)
    [[ "$listed" == "$present" ]] || die "$package_dir does not hold exactly the files $manifest lists"
    while IFS=$'\t' read -r path size sha256; do
        [[ "$path" != */* && -f "$package_dir/$path" && ! -L "$package_dir/$path" ]] ||
            die "$path is not a regular file at the top of $package_dir"
        [[ "$(file_size "$package_dir/$path")" == "$size" ]] || die "$path does not have the size $manifest lists"
        [[ "$(sha256_of "$package_dir/$path")" == "$sha256" ]] || die "$path does not match $manifest"
    done < <(jq -r '.files[] | [.path, .size, .sha256] | @tsv' "$manifest")
}

content_type() {
    case "$1" in
    manifest.json) printf 'application/json\n' ;;
    *.md) printf 'text/markdown; charset=utf-8\n' ;;
    LICENSE*) printf 'text/plain; charset=utf-8\n' ;;
    *) printf 'application/octet-stream\n' ;;
    esac
}

# Each line: key, local file, cache control, content type. The manifest goes last, so fetch never
# finds a manifest whose files are not all uploaded.
runtime_uploads() {
    local path prefix="$RUNTIME_PREFIX/$name/$version"
    while read -r path; do
        printf '%s\t%s\t%s\t%s\n' "$prefix/$path" "$package_dir/$path" "$IMMUTABLE_CACHE" "$(content_type "$path")"
    done < <(jq -r '.files[].path' "$package_dir/manifest.json")
    printf '%s\t%s\t%s\t%s\n' "$prefix/manifest.json" "$package_dir/manifest.json" \
        "$IMMUTABLE_CACHE" "$(content_type manifest.json)"
}

# Prints the uploads the CDN still lacks. An object it already serves is refused, or with --resume
# must match its local file byte for byte.
pending_uploads() {
    local key file cache type status published
    while IFS=$'\t' read -r key file cache type; do
        status=$(published_status "$key") || exit
        if [[ "$status" == 404 ]]; then
            printf '%s\t%s\t%s\t%s\n' "$key" "$file" "$cache" "$type"
            continue
        fi
        $resume || die "$PUBLIC_URL/$key already exists; finish that upload with --resume or publish a new version"
        published="$scratch/published-$(basename "$key")"
        download "$PUBLIC_URL/$key" "$published"
        cmp -s "$published" "$file" || die "$PUBLIC_URL/$key differs from $file; this version cannot be finished"
    done
}

verify_upload() {
    local base="$PUBLIC_URL/$RUNTIME_PREFIX"
    download "$base/$name/$version/manifest.json" "$scratch/published-manifest.json"
    cmp -s "$scratch/published-manifest.json" "$package_dir/manifest.json" ||
        die "the published manifest differs from $package_dir/manifest.json"
    scratch_cidx runtime fetch --base-url "$base" >/dev/null || die "$cidx could not fetch $name/$version from $base"
    scratch_cidx runtime verify >/dev/null || die "the package $cidx fetched from $base fails verification"
    log "fetched and verified $base/$name/$version with $cidx"
}

print_verify() {
    printf 'env -i HOME=<scratch> CIDX_DATA_DIR=<scratch>/data GEMLET_MLX_DIR=<scratch>/none %q runtime fetch --base-url %q\n' \
        "$cidx" "$PUBLIC_URL/$RUNTIME_PREFIX"
}

main() {
    parse_args "$@"
    require_tools_for_publish
    scratch=$(mktemp -d "$scratch_root/cidx-runtime.XXXXXX")
    trap 'rm -rf "$scratch"' EXIT
    mkdir "$scratch/home" "$scratch/tmp" "$scratch/data" "$scratch/no-ollama"
    cd "$scratch"
    export TMPDIR="$scratch/tmp"
    check_wrangler_context "$scratch"
    check_wrangler
    version=$(basename "$package_dir")
    name=$(basename "$(dirname "$package_dir")")
    check_package
    check_cidx
    local uploads pending
    uploads=$(runtime_uploads)
    pending=$(pending_uploads <<<"$uploads") || exit
    if $dry_run; then
        log "dry run: checked $package_dir; these uploads and the check after them were not made:"
        [[ -z "$pending" ]] || print_uploads <<<"$pending"
        print_verify
        return
    fi
    upload_release_objects <<<"$uploads"
    verify_upload
    log "published $PUBLIC_URL/$RUNTIME_PREFIX/$name/$version/manifest.json"
}

require_tools_for_publish() {
    local tool
    for tool in jq curl shasum cmp; do
        command -v "$tool" >/dev/null || die "missing required command: $tool"
    done
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    main "$@"
fi
