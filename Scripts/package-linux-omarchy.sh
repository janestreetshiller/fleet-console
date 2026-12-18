#!/usr/bin/env bash
# Build and package the Linux/Omarchy FleetConsole release on this machine.
#
#   Scripts/package-linux-omarchy.sh
#
# Output: rust/dist/FleetConsole-omarchy-<version>-<arch>.tar.gz and .sha256
set -euo pipefail
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/rust/fleet-console/Cargo.toml" | head -1)
arch=$(uname -m)
case "$arch" in
  x86_64|aarch64) ;;
  *) echo "package-linux-omarchy.sh: unsupported architecture $arch" >&2; exit 2 ;;
esac

cd "$root/rust"
cargo build --locked --release -p fleet-console
binary="$root/rust/target/release/FleetConsole"
test -x "$binary"

dist="$root/rust/dist"
name="FleetConsole-omarchy-$version-$arch"
stage="$dist/$name"
rm -rf -- "$stage"
mkdir -p "$stage/omarchy-plugin/i18n" "$dist"
install -m755 "$binary" "$stage/FleetConsole"
install -m644 "$root/LICENSE" "$stage/LICENSE"
install -m644 "$root/README.md" "$stage/README.md"
install -m644 "$root/rust/fleet-console/scripts/fleet-console.service" "$stage/fleet-console.service"
install -m755 "$root/install.sh" "$root/uninstall.sh" "$stage/"
install -m644 "$root/rust/fleet-console/omarchy-plugin/manifest.json" \
  "$root/rust/fleet-console/omarchy-plugin/BarWidget.qml" \
  "$root/rust/fleet-console/omarchy-plugin/README.md" \
  "$root/rust/fleet-console/omarchy-plugin/LICENSE" \
  "$stage/omarchy-plugin/"
install -m644 "$root/rust/fleet-console/omarchy-plugin/i18n/en.json" "$stage/omarchy-plugin/i18n/"

tar -C "$dist" -czf "$dist/$name.tar.gz" "$name"
(cd "$dist" && sha256sum "$name.tar.gz" >"$name.tar.gz.sha256")
echo "$dist/$name.tar.gz"
