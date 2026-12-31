#!/usr/bin/env bash
# Builds everything that is needed to serve zed-on-web into `dist/zed-on-web/`.

set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

readonly output_directory="dist/zed-on-web"
readonly target_directory="${CARGO_TARGET_DIR:-target}"

if ! command -v trunk >/dev/null; then
    echo "error: trunk is not installed; see https://trunkrs.dev/#install" >&2
    exit 1
fi

remote_server_arguments=(--release --package remote_server)
# GPUI compiles its shaders at runtime where Apple's compiler for them isn't installed.
if [[ "$(uname -s)" == "Darwin" ]] && ! xcrun --find metal >/dev/null 2>&1; then
    remote_server_arguments+=(--features gpui_platform/runtime_shaders)
fi

echo "==> Building the client"
(cd web && trunk build --release)

# The debug information would take up several gigabytes that nothing here uses.
export CARGO_PROFILE_RELEASE_DEBUG=false

echo "==> Compressing the client, and building remote-server"
cargo build --release --package zed_web_server --bin precompress_web_assets --features precompress
"$target_directory/release/precompress_web_assets" web/dist &
readonly precompress_process=$!
cargo build "${remote_server_arguments[@]}"
wait "$precompress_process"

echo "==> Building zed_web_server with the client embedded"
cargo build --release --package zed_web_server --bin zed_web_server --features embed-web

mkdir -p "$output_directory"
for binary in zed_web_server remote-server; do
    # Overwriting a binary in place would break one that is running.
    rm -f "$output_directory/$binary"
    cp "$target_directory/release/$binary" "$output_directory/$binary"
done

format_size() {
    awk -v bytes="$(wc -c <"$1")" 'BEGIN { printf "%8.1f MB", bytes / 1000000 }'
}

echo
echo "Client (web/dist):"
for file in web/dist/*.wasm web/dist/*.wasm.gz web/dist/*.wasm.br web/dist/*.js; do
    printf '  %s  %s\n' "$(format_size "$file")" "${file##*/}"
done
echo "Release ($output_directory):"
for binary in zed_web_server remote-server; do
    printf '  %s  %s\n' "$(format_size "$output_directory/$binary")" "$binary"
done
cat <<EOF

Start it with:
  $output_directory/zed_web_server --workspace /path/to/project
Then open http://127.0.0.1:7788. See docs/WEB_DEPLOYMENT.md for reaching it from other devices.
EOF
