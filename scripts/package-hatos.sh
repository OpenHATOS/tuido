#!/usr/bin/env bash
set -euo pipefail

# Package a native HATOS guest build using the shared repository format tool.
: "${HATOS_SOURCE:?Set HATOS_SOURCE to a HATOS checkout with scripts/rack-pack.py}"
builder=$(realpath "$HATOS_SOURCE/scripts/rack-pack.py")
cd "$(dirname "$0")/.."
target=x86_64-unknown-linux-musl
build_dir=$(realpath -m "${CARGO_TARGET_DIR:-target}")
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
mkdir "$stage/bin"

export CC_x86_64_unknown_linux_musl=${CC_x86_64_unknown_linux_musl:-musl-gcc}
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=${CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER:-musl-gcc}
cargo build --locked --release --target "$target" --target-dir "$build_dir" -p tuido-cli -p tuido-service -p tuido-mcp
install -m 0755 "$build_dir/$target/release/tuido" "$stage/bin/tuido"
install -m 0755 "$build_dir/$target/release/tuido-mcp" "$stage/bin/tuido-mcp"
install -m 0755 "$build_dir/$target/release/tuido-service" "$stage/bin/tuido-service"
install -m 0644 LICENSE "$stage/LICENSE"
version=$(cargo metadata --locked --no-deps --format-version 1 | python3 -c '
import json, sys
print(next(package["version"] for package in json.load(sys.stdin)["packages"]
           if package["name"] == sys.argv[1]))
' 'tuido-cli')
output="${1:-$build_dir/hatos/tuido-$version.tar.gz}"
python3 "$builder" --id tuido --version "$version" --base-min 1 --base-max 1 \
    --licenses MIT --source-revision "$(git rev-parse HEAD)" \
    --cli tuido bin/tuido --cli tuido-mcp bin/tuido-mcp --payload "$stage" --output "$output"
printf 'Package %s\n' "$output"
