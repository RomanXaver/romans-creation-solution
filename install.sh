#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")"

branch="$(git symbolic-ref --short -q HEAD || true)"

if [ -z "$branch" ]; then
    echo "HEAD is detached, so there is no branch to pull."
elif git remote get-url origin >/dev/null 2>&1; then
    git pull --ff-only origin "$branch"
else
    echo "There is no origin remote, so nothing is pulled."
fi

cargo build --release

bundle=target/release/rcs.app
rm -rf "$bundle"
mkdir -p "$bundle/Contents/MacOS" "$bundle/Contents/Resources"
cp target/release/rcs "$bundle/Contents/MacOS/rcs"
cp assets/rcs.icns "$bundle/Contents/Resources/rcs.icns"
cat > "$bundle/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>dev.rcs</string>
    <key>CFBundleName</key>
    <string>rcs</string>
    <key>CFBundleIconFile</key>
    <string>rcs</string>
    <key>CFBundleExecutable</key>
    <string>rcs</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>LSMinimumSystemVersion</key>
    <string>15.0</string>
</dict>
</plist>
PLIST

rm -rf /Applications/rcs.app.new
cp -R "$bundle" /Applications/rcs.app.new
rm -rf /Applications/rcs.app
mv /Applications/rcs.app.new /Applications/rcs.app
mkdir -p "$HOME/.cargo/bin"
ln -sf /Applications/rcs.app/Contents/MacOS/rcs "$HOME/.cargo/bin/rcs"

if [ -z "$branch" ]; then
    echo "HEAD is detached, so ~/.rcs/install.json is not written and in-app updates stay as they were."
    exit 0
fi

mkdir -p "$HOME/.rcs"
python3 -c 'import json, sys; json.dump({"repo": sys.argv[1], "branch": sys.argv[2]}, open(sys.argv[3], "w"))' \
    "$(pwd -P)" "$branch" "$HOME/.rcs/install.json"
