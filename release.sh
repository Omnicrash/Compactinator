#!/bin/bash
# Builds, signs and publishes a release: ./release.sh 0.2.0
# - Windows: built here with the native toolchain. Mac: built on the Mac over SSH (MAC=user@host),
#   for Intel and Apple Silicon, zipped as an app.
# - Signs both with the release key, which stays off GitHub: ~/.config/compactinator/release-key.pem
#   (backup: X:\Keys\compactinator). The app's updater only installs signed downloads.
# - Sets the version, commits, tags, pushes and creates the GitHub release with both downloads.
set -euo pipefail
VERSION=${1:?usage: ./release.sh <version>}
MAC=${MAC:-yve@192.168.1.104}
KEY=${COMPACTINATOR_RELEASE_KEY:-$HOME/.config/compactinator/release-key.pem}
cd "$(dirname "$0")"
# A resumed session can lack the Windows folders.
PATH="$PATH:/mnt/c/Windows/System32/WindowsPowerShell/v1.0"
[ -f "$KEY" ] || { echo "no release key at $KEY"; exit 1; }
[ -z "$(git status --porcelain)" ] || { echo "commit or stash changes first"; exit 1; }

! git rev-parse -q --verify "refs/tags/v$VERSION" >/dev/null || { echo "v$VERSION exists already"; exit 1; }
ssh -o BatchMode=yes -o ConnectTimeout=5 "$MAC" true || { echo "the Mac ($MAC) isn't reachable"; exit 1; }

sed -i "0,/^version = .*/s//version = \"$VERSION\"/" Cargo.toml
rm -rf dist && mkdir dist

# In a folder of its own: the normal exe is locked while the app is open.
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$(wslpath -w build.ps1)" -Release -TargetDir target\\dist | tr -d '\r' | tee target/release-build.log | tail -1 | grep -qx 'EXIT 0'
cp target/dist/release/compactinator.exe dist/Compactinator.exe

rsync -a --delete --exclude target --exclude .git --exclude dist --exclude CLAUDE.md ./ "$MAC:Compactinator/"
ssh "$MAC" 'cd ~/Compactinator && bash macos/bundle.sh && cd target/mac && rm -f Compactinator-mac.zip && ditto -c -k --keepParent Compactinator.app Compactinator-mac.zip'
scp -q "$MAC:Compactinator/target/mac/Compactinator-mac.zip" dist/

for f in dist/Compactinator.exe dist/Compactinator-mac.zip; do
    openssl pkeyutl -sign -rawin -inkey "$KEY" -in "$f" -out "$f.sig"
done

git commit -qam "Release $VERSION"
git tag "v$VERSION"
git push -q && git push -q origin "v$VERSION"
gh release create "v$VERSION" dist/* --title "Compactinator $VERSION" --notes-file "${NOTES:-/dev/null}"
