#!/bin/bash
# Signs a download the way the updater checks it: ./sign.sh <key.pem> <version> <file>
# Writes <file>.sig, a raw Ed25519 signature over a header (file name and version) and the file.
set -euo pipefail
KEY=$1 VERSION=$2 FILE=$3
MESSAGE=$(mktemp)
trap 'rm -f "$MESSAGE"' EXIT
printf 'Compactinator update\n%s\n%s\n' "$(basename "$FILE")" "$VERSION" | cat - "$FILE" > "$MESSAGE"
openssl pkeyutl -sign -rawin -inkey "$KEY" -in "$MESSAGE" -out "$FILE.sig"
