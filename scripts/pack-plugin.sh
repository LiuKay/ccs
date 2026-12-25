#!/bin/sh
# Build ccs for macOS and pack it with the Magpie plugin: dist/magpie-ccs-<version>.tgz.
# Publishes nothing. TARGETS picks the architectures (default: both, as one universal binary).
set -eu
cd "$(dirname "$0")/.."

targets="${TARGETS:-aarch64-apple-darwin x86_64-apple-darwin}"
out=magpie-plugin/bin/ccs-darwin

set --
for t in $targets; do
  cargo build --release --locked --target "$t"
  set -- "$@" "target/$t/release/ccs"
done
rm -rf magpie-plugin/bin dist
mkdir -p magpie-plugin/bin dist
lipo -create "$@" -output "$out"
chmod 755 "$out"
codesign --verify "$out"
lipo -info "$out"
npm pack ./magpie-plugin --pack-destination dist
