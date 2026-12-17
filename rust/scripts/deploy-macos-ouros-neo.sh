#!/bin/sh
# Deploys the GPUI FleetConsole to ouros-neo and verifies it on screen.
# Requires: the Server's key in the Mac's authorized_keys (one line, below).
set -eu
MAC=main@ouros-neo
REPO=/home/algorithm/01_Code/HomeLab/fleet-console
MAC_REPO="$HOME/Build/fleet-console"

echo "== 1. sanity: mac reachable"
ssh -o ConnectTimeout=10 -o BatchMode=yes "$MAC" 'uname -m && sw_vers | head -2'

echo "== 2. sync the repository (source + vendor, no build dirs)"
rsync -a --delete \
  --exclude .git --exclude 'rust/target' --exclude .build --exclude build \
  "$REPO/" "$MAC:$MAC_REPO/"

echo "== 3. build the GPUI app (release)"
ssh "$MAC" "set -e; export PATH=\$HOME/.cargo/bin:\$PATH; \
  cd '$MAC_REPO/rust' && cargo build --release -p fleet-console 2>&1 | tail -1 && \
  cargo test -p fleet-console 2>&1 | grep 'test result' | head -1"

echo "== 4. build + ad-hoc sign the macOS bundle (stages fleetd/fleetctl too)"
ssh "$MAC" "set -e; cd '$MAC_REPO' && \
  FLEETCONSOLE_OUTPUT_DIR=\$HOME/Build/fleet-gpui-stage \
  FLEETCONSOLE_IDENTITY=- \
  Scripts/build-app.sh release >/dev/null 2>&1 || \
  rust/fleet-console/scripts/build-macos-app.sh \$HOME/Build/fleet-gpui-stage; \
  find \$HOME/Build/fleet-gpui-stage -maxdepth 2 -name 'FleetConsole.app'"

echo "== 5. launch the bundle in the Aqua session and capture the screen"
ssh "$MAC" 'open "$(find ~/Build/fleet-gpui-stage -maxdepth 2 -name FleetConsole.app | head -1)" --args --dashboard=devices; sleep 20; /usr/sbin/screencapture -x /tmp/fleet-macos-devices.png; echo capture-done'
scp -q "$MAC:/tmp/fleet-macos-devices.png" /tmp/opencode/fleet-shots/macos-devices.png

echo "== 6. capture the Processes tab via the second-launch handoff"
ssh "$MAC" "\"$MAC_REPO/rust/target/release/FleetConsole\" --dashboard=processes || open -a \"\$(find ~/Build/fleet-gpui-stage -maxdepth 2 -name FleetConsole.app | head -1)\" --args --dashboard=processes; sleep 25; /usr/sbin/screencapture -x /tmp/fleet-macos-processes.png"
scp -q "$MAC:/tmp/fleet-macos-processes.png" /tmp/opencode/fleet-shots/macos-processes.png

echo "== done: /tmp/opencode/fleet-shots/macos-{devices,processes}.png"
