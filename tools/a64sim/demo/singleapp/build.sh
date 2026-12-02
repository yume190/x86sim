#!/bin/bash
# Usage: build.sh <out-dir> [extra swiftc flags...]; produces <out-dir>/SingleApp.app.
# Linux default: build/linux-swiftc.sh and sdks/iPhoneSimulator.sdk, with ld64.lld signing.
# SWIFTC and SDK_IOS (or SDKROOT) override the compiler and simulator SDK for comparison builds.
# SINGLEAPP_LIFECYCLE=swiftui builds the @main App / WindowGroup variant (bundle ID suffix .swiftui).
# UIKit lifecycle is the default; --mode swiftui or SINGLEAPP_MODE=swiftui embeds a SwiftUI hosting controller.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../../../.." && pwd)
OUT=${1:?usage: build.sh <out-dir> [extra swiftc flags...]}
shift
SWIFTC=${SWIFTC:-$ROOT/build/linux-swiftc.sh}
SDK=${SDK_IOS:-${SDKROOT:-iphonesimulator}}
APP=$OUT/SingleApp.app
mkdir -p "$APP" "$OUT/module-cache"
case ${SINGLEAPP_LIFECYCLE:-uikit} in
    uikit) ;;
    swiftui) set -- -D SWIFTUI_APP "$@" ;;
    *) echo 'SINGLEAPP_LIFECYCLE must be uikit or swiftui' >&2; exit 2 ;;
esac
"$SWIFTC" -sdk "$SDK" -target arm64-apple-ios17.0-simulator \
    -parse-as-library -module-name SingleApp -module-cache-path "$OUT/module-cache" \
    -O "$HERE/App.swift" -o "$APP/SingleApp" "$@"
python3 - "$HERE/Info.plist" "$APP/Info.plist" "${SINGLEAPP_LIFECYCLE:-uikit}" <<'PY'
import plistlib, sys
with open(sys.argv[1], 'rb') as source:
    info = plistlib.load(source)
if sys.argv[3] == 'swiftui':
    info['CFBundleIdentifier'] += '.swiftui'
    info['UIApplicationSceneManifest'].pop('UISceneConfigurations', None)
with open(sys.argv[2], 'wb') as output:
    plistlib.dump(info, output)
PY
printf '%s\n' "$APP"
