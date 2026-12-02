#!/usr/bin/env bash
# Builds, packages, publishes and verifies a tagged cidx release on the project CDN.
# Run scripts/release.sh --help for the modes.
set -euo pipefail

readonly BUCKET=fugl-cdn
readonly PUBLIC_URL=https://cdn.fugl.dev
readonly KEY_PREFIX=cidx
readonly RELEASE_REF=rust/main
readonly RUST_TARGET=aarch64-apple-darwin
readonly VARIANTS=(mlx cpu)
readonly WRANGLER_AUTH_VARIABLES="CLOUDFLARE_API_TOKEN CLOUDFLARE_ACCOUNT_ID"
readonly IMMUTABLE_CACHE="public, max-age=31536000, immutable"
readonly SHORT_CACHE="public, max-age=300"
readonly CHECK_TIMEOUT=30
readonly VERSION_PATTERN='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$'
readonly NOTICE_SEPARATOR="================================================================"
readonly REQUIRED_NOTICE_CRATES=(clap gemlet rusqlite serde tree-sitter)
readonly PACKAGE_ENTRIES="LICENSE README.md THIRD-PARTY-LICENSES.txt bin/ bin/cidx "
# The only caller variables the build keeps: what cargo, rustup and an SSH git fetch need. Any
# other, such as RUSTFLAGS, CFLAGS, CC or CARGO_BUILD_TARGET, could change what the binary contains.
readonly BUILD_ENVIRONMENT=(HOME PATH TMPDIR USER LOGNAME CARGO_HOME RUSTUP_HOME SSH_AUTH_SOCK)

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
readonly repo
dry_run=false
skip_build=false
allow_untagged=false
force_latest=false
resume=false
update_latest=false
out_dir="$repo/target/release-dist"
scratch_root="${CIDX_RELEASE_SCRATCH:-$repo/target}"
scratch=""
release_dir=""
foreign_code_list="$repo/scripts/licenses/foreign-code.tsv"
foreign_notices_dir="$repo/scripts/licenses/notices"

usage() {
    cat <<'EOF'
Usage: scripts/release.sh [--dry-run] [--skip-build] [--allow-untagged] [--latest] [--out DIR]
       scripts/release.sh --resume [--latest] [--out DIR]

Builds the aarch64-apple-darwin-mlx and aarch64-apple-darwin-cpu packages for
the version in Cargo.toml, uploads them to fugl-cdn/cidx/releases/<version>/,
verifies the uploaded files through https://cdn.fugl.dev, then publishes
cidx/install.sh and cidx/releases/latest.json together. latest.json moves only
forward, and only to a version without a prerelease part unless --latest is
given; when it stays, install.sh stays too.

  --dry-run         Build, package and write the CDN tree under --out, and print
                    the uploads without making them.
  --skip-build      Package the binaries a previous run built for this commit.
  --allow-untagged  With --dry-run only: skip the v<version> tag and rust/main
                    checks so an unreleased commit can be packaged.
  --latest          Point latest.json at this prerelease version.
  --resume          Finish a release whose upload stopped part way, from the
                    CDN tree under --out that the failed run wrote: upload the
                    release files the CDN lacks, never replacing one it has,
                    then verify, and publish install.sh and latest.json
                    when latest.json moves.
  --out DIR         Local CDN tree. Defaults to target/release-dist.

CIDX_RELEASE_SCRATCH names the directory that holds this run's scratch
directory, used for TMPDIR, staging and verification. It defaults to target,
and the scratch directory inside it is removed on exit.
EOF
}

log() {
    printf 'release: %s\n' "$*" >&2
}

die() {
    log "error: $*"
    exit 1
}

parse_args() {
    while (($#)); do
        case "$1" in
        --dry-run) dry_run=true ;;
        --skip-build) skip_build=true ;;
        --allow-untagged) allow_untagged=true ;;
        --latest) force_latest=true ;;
        --resume) resume=true ;;
        --out)
            (($# >= 2)) || die "--out needs a directory"
            out_dir=$2
            shift
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            usage >&2
            die "unknown option: $1"
            ;;
        esac
        shift
    done
    if $allow_untagged && ! $dry_run; then
        die "--allow-untagged is only valid with --dry-run"
    fi
    if $resume && ($dry_run || $skip_build); then
        die "--resume publishes the existing CDN tree and takes neither --dry-run nor --skip-build"
    fi
    out_dir=$(absolute_dir "$out_dir")
    scratch_root=$(absolute_dir "$scratch_root")
}

absolute_dir() {
    mkdir -p "$1"
    (cd "$1" && pwd -P)
}

require_tools() {
    local tool
    local tools=(git cargo jq curl shasum tar otool)
    $dry_run || tools+=(wrangler)
    for tool in "${tools[@]}"; do
        command -v "$tool" >/dev/null || die "missing required command: $tool"
    done
}

check_host() {
    [[ "$(uname -s) $(uname -m)" == "Darwin arm64" ]] ||
        die "releases are built on macOS arm64; this host is $(uname -s) $(uname -m)"
}

git_repo() {
    git -C "$repo" "$@"
}

read_version() {
    cargo metadata --manifest-path "$repo/Cargo.toml" --no-deps --locked --format-version 1 |
        jq -r '.packages[] | select(.name == "cidx") | .version'
}

valid_version() {
    [[ "$1" =~ $VERSION_PATTERN ]]
}

check_clean_tree() {
    [[ -z "$(git_repo status --porcelain)" ]] ||
        die "the working tree has uncommitted or untracked changes; commit or remove them first"
}

remote_tag_commit() {
    local tag=$1
    git_repo ls-remote --tags origin "refs/tags/$tag" "refs/tags/$tag^{}" |
        awk '{ commit = $1 } END { print commit }'
}

check_release_commit() {
    local tag="v$version"
    git_repo tag --points-at HEAD | grep -qxF "$tag" ||
        die "HEAD is not tagged $tag; tag the release commit on $RELEASE_REF first"
    [[ "$(remote_tag_commit "$tag")" == "$commit" ]] ||
        die "origin has no tag $tag at HEAD; push the tag first"
    git_repo fetch --quiet origin "$RELEASE_REF"
    git_repo merge-base --is-ancestor HEAD "origin/$RELEASE_REF" ||
        die "HEAD is not reachable from origin/$RELEASE_REF"
}

# Prints 200 when the CDN serves key $1 and 404 when it does not. This relies on the CDN keying its
# cache on the query string, so a unique query keeps an earlier cached answer from replying.
published_status() {
    local url="$PUBLIC_URL/$1" status
    status=$(curl --silent --head --max-time "$CHECK_TIMEOUT" --proto '=https' --output /dev/null \
        --write-out '%{http_code}' \
        "$url?probe=$$-$(date +%s)-$RANDOM") || die "could not reach $url"
    case "$status" in
    200 | 404) printf '%s\n' "$status" ;;
    *) die "unexpected HTTP $status from $url; refusing to continue" ;;
    esac
}

check_unpublished() {
    local uploads key file cache type status
    uploads=$(release_uploads) || exit
    while IFS=$'\t' read -r key file cache type; do
        status=$(published_status "$key") || exit
        [[ "$status" == 404 ]] ||
            die "$PUBLIC_URL/$key already exists; finish that release with --resume or bump the version"
    done <<<"$uploads"
}

# The CDN tree a failed run left must describe this commit and hold the files it lists.
check_resumable() {
    local manifest="$release_dir/manifest.json" variant tarball expected
    [[ -f "$manifest" ]] || die "no $manifest to resume; rerun the release that wrote it with the same --out"
    [[ "$(jq -r '.version' "$manifest")" == "$version" && "$(jq -r '.git_sha' "$manifest")" == "$commit" ]] ||
        die "$manifest describes another version or commit"
    for variant in "${VARIANTS[@]}"; do
        tarball="$release_dir/$(tarball_name "$variant")"
        [[ -f "$tarball" ]] || die "missing $tarball"
        expected=$(jq -r --arg target "$(variant_target "$variant")" '.targets[$target].sha256' "$manifest")
        [[ "$(sha256_of "$tarball")" == "$expected" ]] || die "$tarball does not match $manifest"
    done
}

# Prints -1, 0 or 1 as semantic-version precedence orders version $1 against version $2.
compare_versions() {
    local a=$1 b=$2 a_pre="" b_pre="" i x y
    local -a a_core b_core a_ids b_ids
    [[ "$a" != *-* ]] || a_pre=${a#*-}
    [[ "$b" != *-* ]] || b_pre=${b#*-}
    IFS=. read -r -a a_core <<<"${a%%-*}"
    IFS=. read -r -a b_core <<<"${b%%-*}"
    for i in 0 1 2; do
        x=$((10#${a_core[i]}))
        y=$((10#${b_core[i]}))
        if ((x != y)); then
            if ((x < y)); then echo -1; else echo 1; fi
            return
        fi
    done
    if [[ -z "$a_pre" || -z "$b_pre" ]]; then
        if [[ "$a_pre" == "$b_pre" ]]; then echo 0; elif [[ -z "$a_pre" ]]; then echo 1; else echo -1; fi
        return
    fi
    IFS=. read -r -a a_ids <<<"$a_pre"
    IFS=. read -r -a b_ids <<<"$b_pre"
    for ((i = 0; i < ${#a_ids[@]} || i < ${#b_ids[@]}; i++)); do
        if ((i >= ${#a_ids[@]})); then echo -1; return; fi
        if ((i >= ${#b_ids[@]})); then echo 1; return; fi
        x=${a_ids[i]}
        y=${b_ids[i]}
        [[ "$x" != "$y" ]] || continue
        if [[ "$x" =~ ^[0-9]+$ && "$y" =~ ^[0-9]+$ ]]; then
            if ((10#$x < 10#$y)); then echo -1; else echo 1; fi
        elif [[ "$x" =~ ^[0-9]+$ ]]; then
            echo -1
        elif [[ "$y" =~ ^[0-9]+$ ]]; then
            echo 1
        elif [[ "$(printf '%s\n%s\n' "$x" "$y" | LC_ALL=C sort | head -n 1)" == "$x" ]]; then
            echo -1
        else
            echo 1
        fi
        return
    done
    echo 0
}

# The version the published latest.json names, or nothing when there is none yet.
published_latest_version() {
    local url="$PUBLIC_URL/$KEY_PREFIX/releases/latest.json" response status latest
    response=$(curl --silent --show-error --max-time "$CHECK_TIMEOUT" --proto '=https' --write-out '\n%{http_code}' \
        "$url?latest-check=$$-$(date +%s)") || die "could not fetch $url"
    status=${response##*$'\n'}
    case "$status" in
    404) return 0 ;;
    200) ;;
    *) die "unexpected HTTP $status from $url; refusing to continue" ;;
    esac
    latest=$(jq -r '.version // empty' <<<"${response%$'\n'*}") || die "$url is not JSON"
    valid_version "$latest" || die "$url names an invalid version '$latest'"
    printf '%s\n' "$latest"
}

# Sets update_latest from the published latest.json, which never moves backward or, unless
# --latest is given, to a prerelease.
decide_latest() {
    local current=$1 order
    if [[ "$version" == *-* ]] && ! $force_latest; then
        log "$version is a prerelease; latest.json stays at ${current:-nothing} (--latest moves it)"
        return 0
    fi
    if [[ -n "$current" ]]; then
        order=$(compare_versions "$version" "$current")
        if [[ "$order" == -1 ]]; then
            ! $force_latest || die "--latest cannot move latest.json back from $current to $version"
            log "latest.json stays at $current, which is newer than $version"
            return 0
        fi
    fi
    update_latest=true
}

variant_target() {
    printf '%s-%s\n' "$RUST_TARGET" "$1"
}

variant_features() {
    case "$1" in
    mlx) echo mlx ;;
    cpu) echo inference ;;
    esac
}

binary_path() {
    printf '%s/target/release-build/%s/%s/release/cidx\n' "$repo" "$1" "$RUST_TARGET"
}

tarball_name() {
    printf 'cidx-%s-%s.tar.gz\n' "$version" "$(variant_target "$1")"
}

expected_version_line() {
    printf 'cidx %s (commit %s, features %s)\n' "$version" "${commit:0:12}" "$(variant_features "$1")"
}

# Bash 3.2 clears errexit inside $(...), so a capture inside a function that may itself run in
# $(...) ends with "|| exit"; the failing function has already printed its error.

# Load commands of a binary; a failed otool must not read as an empty, passing list.
load_commands() {
    local commands
    commands=$(otool -l "$1") || die "otool -l failed on $1"
    [[ -n "$commands" ]] || die "otool -l printed nothing for $1"
    printf '%s\n' "$commands"
}

minimum_macos() {
    local commands minos
    commands=$(load_commands "$1") || exit
    minos=$(awk '/cmd LC_BUILD_VERSION/ { found = 1 } found && $1 == "minos" { print $2; exit }' <<<"$commands")
    [[ "$minos" =~ ^[0-9]+(\.[0-9]+)*$ ]] || die "$1 records no LC_BUILD_VERSION minimum macOS"
    printf '%s\n' "$minos"
}

variant_requirements() {
    local variant=$1 binary=$2 minos
    minos=$(minimum_macos "$binary") || exit
    printf 'macOS %s or later on Apple Silicon (arm64)\n' "$minos"
    if [[ "$variant" == mlx ]]; then
        printf 'For MLX: the MLX runtime cidx was tested with, from Ollama in /Applications or ~/Applications when it matches, or else the package cidx runtime fetch installs\n'
    fi
}

# An empty CARGO_ENCODED_RUSTFLAGS takes precedence over every rustflags setting in cargo config,
# including target.<triple>.rustflags, which build.rustflags=[] would not override. Empty
# wrapper variables disable a wrapper set in cargo config.
build_variant() {
    local variant=$1 name kept=()
    for name in "${BUILD_ENVIRONMENT[@]}"; do
        [[ -z "${!name+set}" ]] || kept+=("$name=${!name}")
    done
    log "building $(variant_target "$variant") with --features $(variant_features "$variant")"
    env -i ${kept[@]+"${kept[@]}"} CARGO_ENCODED_RUSTFLAGS= RUSTC_WRAPPER= RUSTC_WORKSPACE_WRAPPER= \
        CIDX_BUILD_COMMIT="$commit" SOURCE_DATE_EPOCH="$source_date_epoch" \
        cargo build --manifest-path "$repo/Cargo.toml" --release --locked \
        --target "$RUST_TARGET" --features "$(variant_features "$variant")" \
        --target-dir "$repo/target/release-build/$variant"
}

dylib_dependencies() {
    local listing dependencies
    listing=$(otool -L "$1") || die "otool -L failed on $1"
    dependencies=$(tail -n +2 <<<"$listing" | awk '{ print $1 }') || exit
    [[ -n "$dependencies" ]] || die "otool -L lists no libraries for $1; every macOS binary links libSystem"
    printf '%s\n' "$dependencies"
}

binary_rpaths() {
    local commands
    commands=$(load_commands "$1") || exit
    awk '/cmd LC_RPATH/ { found = 1 } found && $1 == "path" { print $2; found = 0 }' <<<"$commands"
}

# Every build links only system libraries. The MLX build opens the MLX runtime at run time, so
# it must neither link libmlxc nor carry an rpath, such as one into Ollama, that could supply it.
check_linkage() {
    local binary=$1 dependency dependencies rpaths
    dependencies=$(dylib_dependencies "$binary")
    while read -r dependency; do
        case "$dependency" in
        *libmlx*) die "$binary links $dependency; the MLX runtime must load at run time" ;;
        /usr/lib/* | /System/Library/*) ;;
        *) die "$binary links an unexpected library: $dependency" ;;
        esac
    done <<<"$dependencies"
    rpaths=$(binary_rpaths "$binary") || exit
    [[ -z "$rpaths" ]] || die "$binary has rpaths it must not need: $(tr '\n' ' ' <<<"$rpaths")"
}

check_binary_version() {
    local variant=$1 binary=$2 actual
    actual=$("$binary" --version) || die "$binary --version failed"
    [[ "$actual" == "$(expected_version_line "$variant")" ]] ||
        die "$binary reports '$actual', expected '$(expected_version_line "$variant")'"
}

check_binary() {
    local variant=$1 binary
    binary=$(binary_path "$variant")
    [[ -x "$binary" ]] || die "no binary at $binary; run without --skip-build"
    check_linkage "$binary"
    check_binary_version "$variant" "$binary"
}

write_variant_metadata() {
    local variant=$1 output=$2
    cargo metadata --manifest-path "$repo/Cargo.toml" --locked --format-version 1 \
        --filter-platform "$RUST_TARGET" --features "$(variant_features "$variant")" >"$output" ||
        die "cargo metadata failed for $(variant_target "$variant")"
    [[ -s "$output" ]] || die "cargo metadata printed nothing for $(variant_target "$variant")"
}

# One record per linked crate from a cargo metadata file, fields separated by the ASCII unit
# separator so empty fields survive read. A proc-macro crate and what it alone depends on run
# in the compiler and never reach the binary. The review key is the version of a crates.io crate,
# whose published versions never change, and the full source of any other crate, so a git
# dependency that moves to another commit under the same version needs a new review.
crate_notices_table() {
    jq -r --arg repo "$repo" '
          def normal_deps: [.deps[] | select(any(.dep_kinds[]; .kind == null)) | .pkg];
          def reach($graph; $frontier; $seen):
            if ($frontier | length) == 0 then $seen
            else ([$frontier[] | $graph[.][]] | unique - $seen) as $next
              | reach($graph; $next; $seen + $next) end;
          def crates_io:
            . == "registry+https://github.com/rust-lang/crates.io-index" or . == "sparse+https://index.crates.io/";
          def review_key:
            if (.source // "" | crates_io) then .version
            elif .source then .source
            else "path+" + (.manifest_path | rtrimstr("/Cargo.toml") | ltrimstr($repo + "/")) end;
          def proc_macro: any(.targets[]; .kind == ["proc-macro"]);
          (.packages | map({key: .id, value: .}) | from_entries) as $packages
          | (.resolve.nodes
             | map({key: .id, value: (if $packages[.id] | proc_macro then [] else normal_deps end)})
             | from_entries) as $graph
          | reach($graph; [.resolve.root]; [])
          | map($packages[.] | select(proc_macro | not))
          | sort_by(.name, .version)[]
          | [.name, .version, review_key, (.license // "unspecified"), (.manifest_path | rtrimstr("/Cargo.toml")),
             (if .authors == [] then "its authors" else .authors | join(", ") end),
             (.repository // "no repository listed"), (.links // "")]
          | join("\u001f")' "$1"
}

# Every license file in a crate's package, as paths inside it, shallowest first. Nested ones cover
# code a crate vendors, such as Unicode tables, so they ship too. Directories that never reach the
# library are skipped, as are source files whose names start with a license word.
license_files() {
    local files
    files=$(cd "$1" && find . \( -type d \( -name tests -o -name benches -o -name examples -o -name fuzz \
        -o -name target -o -name node_modules -o -name .git \) -prune \) -o -type f \( -iname 'LICEN[CS]E*' \
        -o -iname 'COPYING*' -o -iname 'NOTICE*' -o -iname 'COPYRIGHT*' -o -iname 'UNLICENSE*' \
        -o -iname '*[-_]LICEN[CS]E*' \) -print) || die "could not search $1 for license files"
    awk -F / 'NF && tolower($NF) !~ /\.(rs|c|cc|cpp|cxx|h|hh|hpp|m|mm|py|js|ts|go|java|swift|sh|toml|json|ya?ml|lock)$/ {
        print NF "\t" substr($0, 3) }' <<<"$files" | LC_ALL=C sort -t $'\t' -k1,1n -k2 | cut -f 2-
}

# The first license in a plain OR expression whose standard text scripts/licenses holds.
standard_license_for() {
    local expression=$1 id ids
    [[ "$expression" != *AND* && "$expression" != *"("* && "$expression" != *WITH* ]] || return 1
    read -ra ids <<<"$(sed -e 's/ OR / /g' -e 's#/# #g' <<<"$expression")"
    for id in "${ids[@]}"; do
        if [[ -f "$repo/scripts/licenses/$id.txt" ]]; then
            echo "$id"
            return 0
        fi
    done
    return 1
}

# A crate bundles foreign code when it sets links, is named *-sys or *_sys, or ships source in
# another language or a prebuilt object, library or shader library; scripts/licenses/foreign-code.tsv
# records the review of each one.
bundles_foreign_code() {
    local name=$1 links=$2 dir=$3 source
    [[ -z "$links" && "$name" != *-sys && "$name" != *_sys ]] || return 0
    source=$(find "$dir" -type f \( -name '*.c' -o -name '*.cc' -o -name '*.cpp' -o -name '*.cxx' \
        -o -name '*.h' -o -name '*.hh' -o -name '*.hpp' -o -name '*.S' -o -name '*.s' -o -name '*.asm' \
        -o -name '*.m' -o -name '*.mm' -o -name '*.cu' -o -name '*.metal' -o -name '*.a' -o -name '*.o' \
        -o -name '*.lib' -o -name '*.dylib' -o -name '*.so' -o -name '*.dll' -o -name '*.metallib' \
        -o -name '*.wasm' \) -print -quit) ||
        die "could not search $dir for foreign source"
    [[ -n "$source" ]]
}

check_foreign_code_list() {
    [[ -f "$foreign_code_list" ]] || die "missing $foreign_code_list"
    awk -F '\t' '!/^#/ && NF && (NF != 4 || $3 !~ /^(file|text|none)$/ || $4 == "") {
        printf "%s:%d: expected crate, version, file|text|none and a value\n", FILENAME, NR; bad = 1
    } END { exit bad }' "$foreign_code_list" >&2 || die "$foreign_code_list is malformed"
}

foreign_code_entries() {
    awk -F '\t' -v name="$1" -v key="$2" '!/^#/ && $1 == name && $2 == key { print $3 "\t" $4 }' \
        "$foreign_code_list"
}

# A file row that names a license file already printed with the crate's license files is not repeated.
print_foreign_notices() {
    local name=$1 crate_version=$2 key=$3 dir=$4 links=$5 printed=$6 entries kind value
    entries=$(foreign_code_entries "$name" "$key") || die "could not read $foreign_code_list"
    if [[ -z "$entries" ]]; then
        ! bundles_foreign_code "$name" "$links" "$dir" ||
            die "$name $key bundles foreign code and has no reviewed row in $foreign_code_list"
        return 0
    fi
    while IFS=$'\t' read -r kind value; do
        case "$kind" in
        file)
            [[ -f "$dir/$value" ]] || die "$name $crate_version has no $value, which $foreign_code_list names"
            ! grep -qxF -- "$value" <<<"$printed" || continue
            printf '\n--- bundled code: %s ---\n\n' "$value"
            cat "$dir/$value"
            ;;
        text)
            [[ -f "$foreign_notices_dir/$value" ]] || die "missing $foreign_notices_dir/$value"
            printf '\n--- bundled code ---\n\n'
            cat "$foreign_notices_dir/$value"
            ;;
        none) ;;
        esac
    done <<<"$entries"
}

print_crate_license() {
    local name=$1 crate_version=$2 key=$3 license=$4 dir=$5 authors=$6 repository=$7 links=$8 file files id
    [[ -d "$dir" ]] || die "$name $crate_version has no source directory at $dir"
    files=$(license_files "$dir") || exit
    printf '\n%s\n%s %s\nLicense: %s\n' "$NOTICE_SEPARATOR" "$name" "$crate_version" "$license"
    if ! grep -qE '^[^/]+$' <<<"$files"; then
        id=$(standard_license_for "$license") ||
            die "$name $crate_version ships no license file at its root and declares '$license', which has no text in scripts/licenses"
        printf '\nThe crate ships no license file at its root. Copyright %s (%s). Used under %s; its standard text is at the end of this file.\n' \
            "$authors" "$repository" "$id"
        printf '%s\n' "$id" >>"$scratch/standard-licenses"
    fi
    while read -r file; do
        [[ -n "$file" ]] || continue
        printf '\n--- %s ---\n\n' "$file"
        cat "$dir/$file"
    done <<<"$files"
    print_foreign_notices "$name" "$crate_version" "$key" "$dir" "$links" "$files"
}

write_third_party_notices() {
    local variant=$1 output=$2 metadata table name crate_version key license dir authors repository links id
    check_foreign_code_list
    metadata="$scratch/metadata-$variant.json"
    write_variant_metadata "$variant" "$metadata"
    table=$(crate_notices_table "$metadata") || die "could not read the crate graph from cargo metadata"
    : >"$scratch/standard-licenses"
    {
        printf 'Third-party licenses for cidx %s (%s)\n\n' "$version" "$(variant_target "$variant")"
        printf 'The cidx binary statically links the Rust crates below, with the license text each crate ships\n'
        printf 'and the notices for the C, C++, assembly and Metal code that some of them bundle.\n'
        if [[ "$variant" == mlx ]]; then
            printf 'The MLX build loads the MLX runtime at run time, from Ollama or the package cidx runtime fetch\n'
            printf 'installs, and includes no MLX library. That package carries its own notices.\n'
        fi
        while IFS=$'\x1f' read -r name crate_version key license dir authors repository links; do
            print_crate_license "$name" "$crate_version" "$key" "$license" "$dir" "$authors" "$repository" "$links"
        done <<<"$table"
        while read -r id; do
            [[ -n "$id" ]] || continue
            printf '\n%s\nStandard text: %s\n\n' "$NOTICE_SEPARATOR" "$id"
            cat "$repo/scripts/licenses/$id.txt"
        done <<<"$(sort -u "$scratch/standard-licenses")"
    } >"$output"
    check_notices "$output" "$table"
}

# The notices hold one section per crate in the graph, including the crates every build links.
check_notices() {
    local notices=$1 table=$2 crates sections crate
    crates=$(grep -c . <<<"$table" || true)
    sections=$(grep -c "^$NOTICE_SEPARATOR\$" "$notices" || true)
    ((crates >= ${#REQUIRED_NOTICE_CRATES[@]})) || die "cargo metadata lists only $crates crates"
    ((sections >= crates)) || die "$notices has $sections sections for $crates crates"
    for crate in "${REQUIRED_NOTICE_CRATES[@]}"; do
        grep -q "^$crate [0-9]" "$notices" || die "$notices does not name $crate"
    done
}

write_package_readme() {
    local variant=$1 binary=$2 requirement requirements
    requirements=$(variant_requirements "$variant" "$binary")
    printf '# cidx %s (%s)\n\n' "$version" "$(variant_target "$variant")"
    printf 'cidx is a semantic search engine for codebases. Source: https://github.com/smart-knowledge-systems/codeindex\n\n'
    printf '## Requirements\n\n'
    while read -r requirement; do
        printf -- '- %s\n' "$requirement"
    done <<<"$requirements"
    if [[ "$variant" == mlx ]]; then
        printf "\nThe MLX build starts without an MLX runtime. It uses Ollama's only when it matches the runtime\n"
        printf 'cidx was tested with. Without Ollama, or with another Ollama version, run cidx runtime fetch\n'
        printf 'once; until then the light model runs on the CPU and the full model refuses to load. cidx\n'
        printf 'runtime status shows which runtime cidx would load.\n'
    fi
    cat <<'EOF'

## Use

Put `bin/cidx` on your PATH, run `cidx model fetch` to download the default model, and see `cidx --help` and `cidx --llm`.

cidx is licensed under LICENSE. THIRD-PARTY-LICENSES.txt holds the licenses of the libraries built into the binary.
EOF
}

# Fixed modes and the commit time as every mtime, with gzip storing no name or time, so the same
# binaries package to the same bytes.
normalize_stage() {
    local stage=$1 stamp
    stamp=$(TZ=UTC date -r "$source_date_epoch" +%Y%m%d%H%M.%S) || die "invalid SOURCE_DATE_EPOCH"
    chmod 755 "$stage/bin" "$stage/bin/cidx"
    chmod 644 "$stage/LICENSE" "$stage/README.md" "$stage/THIRD-PARTY-LICENSES.txt"
    TZ=UTC touch -h -t "$stamp" "$stage/bin/cidx" "$stage/LICENSE" "$stage/README.md" \
        "$stage/THIRD-PARTY-LICENSES.txt" "$stage/bin"
}

package_variant() {
    local variant=$1 stage
    stage="$scratch/stage/$(variant_target "$variant")"
    mkdir -p "$stage/bin"
    cp "$(binary_path "$variant")" "$stage/bin/cidx"
    cp "$repo/LICENSE" "$stage/LICENSE"
    write_package_readme "$variant" "$stage/bin/cidx" >"$stage/README.md"
    write_third_party_notices "$variant" "$stage/THIRD-PARTY-LICENSES.txt"
    write_tarball "$stage" "$release_dir/$(tarball_name "$variant")"
    log "packaged $(tarball_name "$variant")"
}

write_tarball() {
    local stage=$1 output=$2
    normalize_stage "$stage"
    COPYFILE_DISABLE=1 tar --create --format ustar --no-recursion --no-mac-metadata --uid 0 --gid 0 --uname root --gname wheel \
        --file - -C "$stage" bin bin/cidx LICENSE README.md THIRD-PARTY-LICENSES.txt |
        gzip -n -9 >"$output"
}

sha256_of() {
    shasum -a 256 "$1" | cut -d ' ' -f 1
}

file_size() {
    stat -f %z "$1"
}

check_unpacked_tarball() {
    local variant=$1 tarball=$2 prefix
    prefix="$scratch/check/$(variant_target "$variant")"
    rm -rf "$prefix"
    mkdir -p "$prefix"
    [[ "$(tar -tzf "$tarball" | LC_ALL=C sort | tr '\n' ' ')" == "$PACKAGE_ENTRIES" ]] ||
        die "$tarball does not hold exactly: $PACKAGE_ENTRIES"
    tar -xzf "$tarball" -C "$prefix"
    check_binary_version "$variant" "$prefix/bin/cidx"
    rm -rf "$prefix"
}

target_entry() {
    local variant=$1 tarball requirements sha256 size minos
    tarball="$release_dir/$(tarball_name "$variant")"
    minos=$(minimum_macos "$(binary_path "$variant")") || exit
    requirements=$(variant_requirements "$variant" "$(binary_path "$variant")") || exit
    sha256=$(sha256_of "$tarball") || die "could not hash $tarball"
    size=$(file_size "$tarball") || die "could not stat $tarball"
    jq -n --arg target "$(variant_target "$variant")" --arg file "$(tarball_name "$variant")" \
        --arg sha256 "$sha256" --argjson size "$size" \
        --arg features "$(variant_features "$variant")" \
        --arg requirements "$requirements" --arg minimum_macos "$minos" \
        '{($target): {file: $file, sha256: $sha256, size: $size, features: [$features], minimum_macos: $minimum_macos,
          requirements: ($requirements | split("\n"))}}'
}

write_release_manifest() {
    local variant
    for variant in "${VARIANTS[@]}"; do
        target_entry "$variant"
    done | jq -s --arg version "$version" --arg git_sha "$commit" \
        --arg built_at "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
        '{name: "cidx", version: $version, git_sha: $git_sha, built_at: $built_at, targets: add}' \
        >"$release_dir/manifest.json"
}

write_latest() {
    rm -f "$out_dir/$KEY_PREFIX/releases/latest.json"
    $update_latest || return 0
    jq -n --arg version "$version" \
        --arg manifest "$PUBLIC_URL/$KEY_PREFIX/releases/$version/manifest.json" \
        '{version: $version, manifest: $manifest}' >"$out_dir/$KEY_PREFIX/releases/latest.json"
}

# Each line: key, local file, cache control, content type. Order is upload order.
release_uploads() {
    local variant release_key="$KEY_PREFIX/releases/$version"
    [[ -n "$release_dir" ]] || die "release_dir is unset"
    for variant in "${VARIANTS[@]}"; do
        printf '%s\t%s\t%s\t%s\n' "$release_key/$(tarball_name "$variant")" \
            "$release_dir/$(tarball_name "$variant")" "$IMMUTABLE_CACHE" application/gzip
    done
    printf '%s\t%s\t%s\t%s\n' "$release_key/manifest.json" "$release_dir/manifest.json" \
        "$IMMUTABLE_CACHE" application/json
}

# The installer goes up only with latest.json, so the published one has been checked against the
# version latest.json names.
pointer_uploads() {
    $update_latest || return 0
    printf '%s\t%s\t%s\t%s\n' "$KEY_PREFIX/install.sh" "$out_dir/$KEY_PREFIX/install.sh" \
        "$SHORT_CACHE" "text/plain; charset=utf-8"
    printf '%s\t%s\t%s\t%s\n' "$KEY_PREFIX/releases/latest.json" \
        "$out_dir/$KEY_PREFIX/releases/latest.json" "$SHORT_CACHE" application/json
}

print_uploads() {
    local key file cache type
    while IFS=$'\t' read -r key file cache type; do
        printf 'wrangler r2 object put %q --file %q --remote --cache-control %q --content-type %q\n' \
            "$BUCKET/$key" "$file" "$cache" "$type"
    done
}

wrangler_dir() {
    printf '%s/wrangler\n' "$scratch"
}

# Wrangler takes its account and target from a config file in its working directory or any parent,
# from a .wrangler/deploy/config.json redirect there, and from CLOUDFLARE_* and WRANGLER_* variables.
check_wrangler_context() {
    local dir=$1 config name
    while :; do
        for config in wrangler.toml wrangler.json wrangler.jsonc .wrangler/deploy/config.json; do
            [[ ! -e "$dir/$config" ]] || die "found $dir/$config; wrangler must run without a config"
        done
        [[ "$dir" != / ]] || break
        dir=$(dirname "$dir")
    done
    while read -r name; do
        case " $WRANGLER_AUTH_VARIABLES " in
        *" $name "*) ;;
        *) die "unset $name; wrangler may take only $WRANGLER_AUTH_VARIABLES from the environment" ;;
        esac
    done < <(compgen -e | grep -E '^(CLOUDFLARE|WRANGLER)_' || true)
}

# Release objects are immutable once uploaded: an object the CDN already serves is never put again,
# and on --resume it must match the local file byte for byte.
upload_release_objects() {
    local key file cache type status published
    while IFS=$'\t' read -r key file cache type; do
        status=$(published_status "$key") || exit
        if [[ "$status" == 404 ]]; then
            printf '%s\t%s\t%s\t%s\n' "$key" "$file" "$cache" "$type" | upload_all
            continue
        fi
        $resume || die "$PUBLIC_URL/$key appeared during this run; refusing to replace it"
        published="$scratch/published-$(basename "$key")"
        download "$PUBLIC_URL/$key" "$published"
        cmp -s "$published" "$file" || die "$PUBLIC_URL/$key differs from $file; this version cannot be finished"
        log "keeping $key, which is already uploaded and matches"
    done
}

upload_all() {
    local key file cache type
    while IFS=$'\t' read -r key file cache type; do
        log "uploading $key"
        mkdir -p "$(wrangler_dir)"
        (cd "$(wrangler_dir)" && wrangler r2 object put "$BUCKET/$key" --file "$file" --remote \
            --cache-control "$cache" --content-type "$type" </dev/null)
    done
}

download() {
    curl --fail --silent --show-error --proto '=https' --output "$2" "$1" || die "download failed: $1"
}

verify_published() {
    local variant dir url tarball expected
    dir="$scratch/verify"
    mkdir -p "$dir"
    url="$PUBLIC_URL/$KEY_PREFIX/releases/$version"
    download "$url/manifest.json" "$dir/manifest.json"
    cmp -s "$dir/manifest.json" "$release_dir/manifest.json" ||
        die "the published manifest differs from $release_dir/manifest.json"
    for variant in "${VARIANTS[@]}"; do
        tarball="$dir/$(tarball_name "$variant")"
        download "$url/$(tarball_name "$variant")" "$tarball"
        expected=$(jq -r --arg target "$(variant_target "$variant")" '.targets[$target].sha256' "$dir/manifest.json")
        [[ "$(sha256_of "$tarball")" == "$expected" ]] || die "published $(tarball_name "$variant") fails its sha256"
        check_unpacked_tarball "$variant" "$tarball"
        log "verified $url/$(tarball_name "$variant")"
    done
}

check_installer() {
    local variant prefix flags
    for variant in "${VARIANTS[@]}"; do
        prefix="$scratch/install/$variant"
        flags=()
        [[ "$variant" == cpu ]] && flags=(--cpu)
        sh "$out_dir/$KEY_PREFIX/install.sh" --base-url "$PUBLIC_URL/$KEY_PREFIX" \
            --version "$version" --prefix "$prefix" ${flags[@]+"${flags[@]}"}
        check_binary_version "$variant" "$prefix/bin/cidx"
    done
}

prepare_dirs() {
    $resume || rm -rf "$release_dir"
    mkdir -p "$release_dir" "$scratch_root"
    scratch=$(mktemp -d "$scratch_root/cidx-release.XXXXXX")
    trap 'rm -rf "$scratch"' EXIT
    mkdir "$scratch/tmp"
    export TMPDIR="$scratch/tmp"
    cp "$repo/scripts/install.sh" "$out_dir/$KEY_PREFIX/install.sh"
}

main() {
    parse_args "$@"
    # Cargo reads .cargo/config.toml, which fetches the SSH gemlet dependency, from the working directory.
    cd "$repo"
    check_host
    require_tools
    version=$(read_version)
    valid_version "$version" || die "Cargo.toml version '$version' is not X.Y.Z or X.Y.Z-prerelease"
    commit=$(git_repo rev-parse HEAD)
    source_date_epoch=$(git_repo show -s --format=%ct HEAD)
    [[ "$source_date_epoch" =~ ^[0-9]+$ ]] || die "could not read the commit time of HEAD"
    check_clean_tree
    $dry_run || check_wrangler_context "$scratch_root"
    if $allow_untagged; then
        log "dry run of untagged commit $commit; tag and rust/main checks skipped"
    else
        check_release_commit
    fi
    release_dir="$out_dir/$KEY_PREFIX/releases/$version"
    if $resume; then
        check_resumable
    else
        check_unpublished
    fi
    local current_latest
    current_latest=$(published_latest_version)
    decide_latest "$current_latest"
    prepare_dirs

    local variant
    if ! $resume; then
        for variant in "${VARIANTS[@]}"; do
            $skip_build || build_variant "$variant"
            check_binary "$variant"
            package_variant "$variant"
            check_unpacked_tarball "$variant" "$release_dir/$(tarball_name "$variant")"
        done
        write_release_manifest
    fi
    write_latest

    if $dry_run; then
        log "dry run: wrote $out_dir/$KEY_PREFIX; these uploads were not made:"
        { release_uploads; pointer_uploads; } | print_uploads
        return
    fi
    release_uploads | upload_release_objects
    verify_published
    check_installer
    pointer_uploads | upload_all
    log "published cidx $version: $PUBLIC_URL/$KEY_PREFIX/releases/$version/manifest.json"
}

# Sourcing defines the functions without running a release, which the script tests rely on.
if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    main "$@"
fi
