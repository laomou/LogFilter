#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 3 ]]; then
    echo "usage: $0 <binary> <version> <output.zip>" >&2
    exit 2
fi

binary=$1
version=$2
output=$3
repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)

if [[ ! -f "$binary" ]]; then
    echo "binary not found: $binary" >&2
    exit 1
fi
if [[ ! -f "$repo_root/assets/icon.icns" ]]; then
    echo "macOS icon not found: $repo_root/assets/icon.icns" >&2
    exit 1
fi

if [[ "$output" != /* ]]; then
    output="$PWD/$output"
fi
output_dir=$(cd "$(dirname "$output")" && pwd)
output="$output_dir/$(basename "$output")"

bundle_version=${version%%[-+]*}
if [[ "$binary" == *aarch64* || "$binary" == *arm64* ]]; then
    min_macos="11.0"
elif [[ $(uname -s) == Darwin ]] && lipo -archs "$binary" 2>/dev/null | grep -qw arm64; then
    min_macos="11.0"
else
    min_macos="10.15"
fi

tmp_dir=$(mktemp -d "${TMPDIR:-/tmp}/logfilter-macos.XXXXXX")
trap 'rm -rf "$tmp_dir"' EXIT

app="$tmp_dir/LogFilter.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
install -m 755 "$binary" "$app/Contents/MacOS/logfilter"
cp "$repo_root/assets/icon.icns" "$app/Contents/Resources/icon.icns"
sed \
    -e "s/@VERSION@/$bundle_version/g" \
    -e "s/@MIN_MACOS@/$min_macos/g" \
    "$repo_root/packaging/macos/Info.plist" > "$app/Contents/Info.plist"

if [[ $(uname -s) == Darwin ]]; then
    codesign --force --deep --sign - "$app"
    (
        cd "$tmp_dir"
        ditto -c -k --sequesterRsrc --keepParent LogFilter.app "$output"
    )
else
    (
        cd "$tmp_dir"
        zip -q -r "$output" LogFilter.app
    )
fi

echo "packaged $output"
