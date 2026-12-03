#!/bin/sh
# Builds Sonora for Linux and packs it as dist/sonora-<version>-linux-x86_64.tar.gz.
#
# The binary runs on systems with at least the glibc it's built against, so
# release builds come from the oldest supported base (Ubuntu 22.04, as the
# release workflow uses). Needs Rust, Python 3 (for the third-party
# notices) and libpulse (the dev package, or just libpulse.so.0).
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' crates/app/Cargo.toml | head -n 1)
target_dir="${CARGO_TARGET_DIR:-$root/target}"

name="sonora-$version-linux-x86_64"
# Staged in a temporary folder, where file modes stick (they don't on a
# Windows drive under WSL).
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
stage="$work/$name"
mkdir -p "$stage" "$root/dist"

# The licenses go in the archive and inside the program (About and bug
# reports > Open-source licenses).
python3 scripts/third_party_notices.py --target x86_64-unknown-linux-gnu > "$stage/THIRD-PARTY-NOTICES.txt"
# Packages update themselves from GitHub's releases; builds from source don't.
SONORA_NOTICES="$stage/THIRD-PARTY-NOTICES.txt" SONORA_UPDATES=1 cargo build --release --locked -p app

cp "$target_dir/release/sonora" "$stage/"
cp crates/app/assets/icon.png "$stage/sonora.png"
cp packaging/linux/sonora.desktop packaging/linux/install.sh packaging/linux/uninstall.sh "$stage/"
cp README.md CHANGELOG.md LICENSE "$stage/"
chmod 644 "$stage"/*
chmod 755 "$stage/sonora" "$stage/install.sh" "$stage/uninstall.sh"
tar -C "$work" -czf "$root/dist/$name.tar.gz" "$name"
echo "$root/dist/$name.tar.gz"
