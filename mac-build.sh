#!/bin/bash
# Syncs the source to the MacBook and builds there (macOS can't be built from Windows).
# Usage: ./mac-build.sh [cargo args...]   default: build --release
set -e
MAC=${MAC:-yve@192.168.1.104}
cd "$(dirname "$0")"
rsync -a --delete --exclude target --exclude .git --exclude 'CLAUDE.md' ./ "$MAC:Compactinator/"
ssh "$MAC" "source ~/.cargo/env && cd ~/Compactinator && cargo ${*:-build --release} 2>&1"
