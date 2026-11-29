#!/bin/sh
set -eu

cd "$(dirname "$0")/.."
output=${CARGO_TARGET_DIR:-target}
ble=
case ${1:-} in
    "") ;;
    --ble) ble="experimental-ble"; shift ;;
    *) echo "Usage: $0 [--ble]" >&2; exit 2 ;;
esac
if [ "$#" -ne 0 ]; then
    echo "Usage: $0 [--ble]" >&2
    exit 2
fi

cargo build --locked --bin detent --target-dir "$output" --features "$ble"
bundle="$output/Detent.app"
mkdir -p "$bundle/Contents/MacOS"
install -m 644 assets/macos/Info.plist "$bundle/Contents/Info.plist"
install -m 755 "$output/debug/detent" "$bundle/Contents/MacOS/detent"
codesign --force --sign - "$bundle"
printf '%s\n' "$bundle"
