#!/bin/bash
# Run on the Mac as admin: sudo bash macos/admin-test.sh <test program> <person>
# Only changes files in two folders it makes itself and removes again. Run as admin directly, and
# once more through launchd, which is how scheduled passes run and may have other permissions.
set -u
TESTS=$1; PERSON=$2
[ "$(id -u)" = 0 ] || { echo "Run this with sudo."; exit 1; }
HOME_DIR=$(dscl . -read "/Users/$PERSON" NFSHomeDirectory | awk '{print $2}')
GROUP=$(id -g "$PERSON")
APP=/Applications/CompactinatorAdminTest.app
DOCS="$HOME_DIR/Documents/CompactinatorAdminTest"
LABEL=re.omnicrash.compactinator.admintest
for d in "$APP" "$DOCS"; do [ -e "$d" ] && { echo "$d already exists: stopping."; exit 1; }; done
WORK=$(mktemp -d /private/var/tmp/compactinator-admin.XXXXXX) || exit 1
chmod 700 "$WORK"
# A copy only admin can change, so what runs is what was checked.
cp "$TESTS" "$WORK/tests" && chmod 755 "$WORK/tests" || exit 1

clean() {
    rm -rf "$APP" "$DOCS"
}
finish() {
    launchctl bootout "system/$LABEL" 2>/dev/null
    clean
    rm -rf "$WORK"
}
trap finish EXIT

make_files() {
    clean
    mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources" "$DOCS/sub" || exit 1
    cp /bin/ls "$APP/Contents/MacOS/CompactinatorAdminTest"
    cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>CompactinatorAdminTest</string>
<key>CFBundleIdentifier</key><string>$LABEL.app</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>
PLIST
    yes "a line that repeats a lot" | head -40000 > "$APP/Contents/Resources/data.txt"
    codesign --force --deep --sign - "$APP" 2>/dev/null
    for f in mine admin staff sub/deep; do yes "a line that repeats a lot" | head -40000 > "$DOCS/$f.txt"; done
    chown -R "$PERSON:$GROUP" "$DOCS" "$APP"
    chown root:wheel "$DOCS/admin.txt"; chown "$PERSON:admin" "$DOCS/staff.txt"; chmod 600 "$DOCS/mine.txt"
}
check_app() {
    codesign --verify --deep --strict "$APP" && echo "app signature still valid"
}

echo "=== Directly as admin"
make_files
COMPACTINATOR_ADMIN_TEST="$APP:$DOCS" "$WORK/tests" --ignored --exact --nocapture mac::replace::tests::admin_session 2>&1 | grep -E 'ADMIN|panicked|test result|isn.t|running'
check_app

echo "=== Through launchd"
make_files
cat > "$WORK/job.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>$LABEL</string>
<key>ProgramArguments</key><array>
<string>$WORK/tests</string><string>--ignored</string><string>--exact</string><string>--nocapture</string>
<string>mac::replace::tests::admin_session</string></array>
<key>EnvironmentVariables</key><dict><key>COMPACTINATOR_ADMIN_TEST</key><string>$APP:$DOCS</string></dict>
<key>RunAtLoad</key><true/>
<key>StandardOutPath</key><string>$WORK/job.log</string>
<key>StandardErrorPath</key><string>$WORK/job.log</string>
</dict></plist>
PLIST
chmod 644 "$WORK/job.plist"
if launchctl bootstrap system "$WORK/job.plist"; then
    for _ in $(seq 60); do grep -q '^test result' "$WORK/job.log" 2>/dev/null && break; sleep 1; done
    grep -E 'ADMIN|panicked|test result|isn.t|running' "$WORK/job.log" || echo "no result within a minute"
    check_app
else
    echo "launchd refused the job"
fi

echo "=== Old leftovers from the first version (only looked at)"
find /private/var/folders /private/var/tmp /private/tmp /private/var/root -name 'applesauce_tmp*' -exec ls -ldO {} \; 2>/dev/null | head -40
echo "(end of list)"
echo "=== Done. Removing the test folders."
