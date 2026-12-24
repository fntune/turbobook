#!/usr/bin/env bash
# Build a local Linux ARM64 test package from the current working tree.
set -euo pipefail

if [[ $# != 1 ]]; then
    printf 'Usage: bash scripts/package-linux-arm64.sh OUTPUT_DIRECTORY\n' >&2
    exit 2
fi

repo="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
mkdir -p -- "$1"
output="$(cd -- "$1" && pwd)"
stage="$(mktemp -d)"
function cleanup_package_stage() {
    python3 -c 'import shutil, sys; shutil.rmtree(sys.argv[1])' "$stage"
}
trap cleanup_package_stage EXIT
version="$(sed -n 's/^version = "\([^"]*\)".*/\1/p' "$repo/Cargo.toml")"
if [[ -z "$version" ]]; then
    printf 'Could not read the package version from Cargo.toml.\n' >&2
    exit 1
fi
package="turbobook-v$version-linux-arm64"
mkdir -p "$stage/source" "$stage/$package"
git -C "$repo" rev-parse HEAD > "$stage/$package/source-base.txt"

# Include local source changes. Keep .git, credentials, and host build caches outside Docker.
git -C "$repo" ls-files --cached --others --exclude-standard --deduplicate -z -- \
    Cargo.toml Cargo.lock README.md LICENSE rust-toolchain.toml src examples \
    runtime/Dockerfile runtime/turbobook_runtime |
    while IFS= read -r -d '' path; do
        case "$path" in
            Cargo.toml|Cargo.lock|README.md|LICENSE|rust-toolchain.toml|runtime/Dockerfile|examples/*.tb|src/agent_runtime/cli/antigravity.md|*.rs|*.py) ;;
            *) continue ;;
        esac
        [[ -f "$repo/$path" || -L "$repo/$path" ]] || continue
        mkdir -p "$stage/source/$(dirname -- "$path")"
        cp -pP -- "$repo/$path" "$stage/source/$path"
    done

rust_version="$(sed -n 's/^channel = "\([^"]*\)".*/\1/p' "$stage/source/rust-toolchain.toml")"
if [[ -z "$rust_version" ]]; then
    printf 'Could not read the Rust version from rust-toolchain.toml.\n' >&2
    exit 1
fi

docker run --rm --platform linux/arm64 \
    --mount "type=bind,source=$stage/source,target=/source,readonly" \
    --mount "type=bind,source=$stage/$package,target=/output" \
    --mount "type=volume,source=turbobook-linux-arm64-cargo-registry,target=/usr/local/cargo/registry" \
    --mount "type=volume,source=turbobook-linux-arm64-build-target,target=/build-target" \
    --env TURBOBOOK_POSTHOG_KEY --env TURBOBOOK_POSTHOG_HOST \
    --env CARGO_TARGET_DIR=/build-target --workdir /source \
    "rust:$rust_version-bookworm" \
    sh -ec 'cargo build --locked --release --bin turbobook
            install -m 755 /build-target/release/turbobook /output/turbobook
            /output/turbobook --version'

bash "$repo/scripts/install-licenses.sh" cli "$stage/$package"
install -m 644 "$stage/source/README.md" "$stage/$package/README.md"
install -m 644 "$stage/source/runtime/Dockerfile" "$stage/$package/Dockerfile.runtime"
COPYFILE_DISABLE=1 tar --no-xattrs -czf "$stage/$package.tar.gz" -C "$stage" "$package"
install -m 644 "$stage/$package.tar.gz" "$output/$package.tar.gz"
(
    cd "$output"
    shasum -a 256 "$package.tar.gz" > "$package.tar.gz.sha256"
)
printf '%s\n' "$output/$package.tar.gz"
