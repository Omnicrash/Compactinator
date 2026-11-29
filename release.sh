#!/bin/bash
# Builds, signs and publishes a release: ./release.sh 0.2.0
# To only build and sign the downloads into dist/: ./release.sh 0.2.0 --build-only
# - Windows: built here with the native toolchain. Mac: built on the Mac over SSH (MAC=user@host),
#   for Intel and Apple Silicon, zipped as an app.
# - Signs both with the release key, which stays off GitHub: ~/.config/compactinator/release-key.pem
#   (backup: X:\Keys\compactinator). The app's updater only installs signed downloads.
# - Sets the version, commits, tags, pushes and creates the GitHub release with both downloads.
set -euo pipefail
VERSION=${1:?usage: ./release.sh <version> [--build-only]}
BUILD_ONLY=${2:-}
[ $# -le 2 ] && { [ -z "$BUILD_ONLY" ] || [ "$BUILD_ONLY" = --build-only ]; } || { echo "usage: ./release.sh <version> [--build-only]"; exit 1; }
MAC=${MAC:-yve@192.168.1.104}
KEY=${COMPACTINATOR_RELEASE_KEY:-$HOME/.config/compactinator/release-key.pem}
cd "$(dirname "$0")"
# A resumed session can lack the Windows folders.
PATH="$PATH:/mnt/c/Windows/System32/WindowsPowerShell/v1.0"
[ -f "$KEY" ] || { echo "no release key at $KEY"; exit 1; }
[ -z "$(git status --porcelain)" ] || { echo "commit or stash changes first"; exit 1; }

! git rev-parse -q --verify "refs/tags/v$VERSION" >/dev/null || { echo "v$VERSION exists already"; exit 1; }
ssh -o BatchMode=yes -o ConnectTimeout=5 "$MAC" true || { echo "the Mac ($MAC) isn't reachable"; exit 1; }

# Until the release is committed, the version goes back when the script ends.
trap 'git checkout -q -- Cargo.toml Cargo.lock' EXIT
sed -i "0,/^version = .*/s//version = \"$VERSION\"/" Cargo.toml
rm -rf dist && mkdir dist

# In a folder of its own: the normal exe is locked while the app is open.
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$(wslpath -w build.ps1)" -Release -TargetDir target\\dist | tr -d '\r' | tee target/release-build.log | tail -1 | grep -qx 'EXIT 0'
cp target/dist/release/compactinator.exe dist/Compactinator.exe

rsync -a --delete --exclude target --exclude .git --exclude dist --exclude CLAUDE.md ./ "$MAC:Compactinator/"
ssh "$MAC" 'cd ~/Compactinator && caffeinate -ims bash macos/bundle.sh && cd target/mac && rm -f Compactinator-mac.zip && ditto -c -k --keepParent Compactinator.app Compactinator-mac.zip'
scp -q "$MAC:Compactinator/target/mac/Compactinator-mac.zip" dist/

for f in dist/Compactinator.exe dist/Compactinator-mac.zip; do
    ./sign.sh "$KEY" "$VERSION" "$f"
done

if [ "$BUILD_ONLY" = --build-only ]; then
    echo "built and signed $VERSION in dist/, nothing published"
    exit 0
fi

git commit -qam "Release $VERSION"
trap - EXIT
git tag "v$VERSION"
git push -q && git push -q origin "v$VERSION"
gh release create "v$VERSION" dist/* --title "Compactinator $VERSION" --notes-file "${NOTES:-/dev/null}"
