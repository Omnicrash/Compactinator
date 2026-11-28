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
[ -f "$KEY" ] || { echo "no release key at $KEY"; exit 1; }
[ -z "$(git status --porcelain)" ] || { echo "commit or stash changes first"; exit 1; }

sed -i "0,/^version = .*/s//version = \"$VERSION\"/" Cargo.toml
rm -rf dist && mkdir dist

powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$(wslpath -w build.ps1)" -Release | tr -d '\r' | grep -q 'EXIT 0'
cp target/release/compactinator.exe dist/Compactinator.exe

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
