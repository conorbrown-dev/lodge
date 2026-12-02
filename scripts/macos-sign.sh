#!/bin/sh
# Signs the lodge binary with the virtualization entitlement. macOS refuses
# to create VMs from a process without it. "-" means an ad-hoc signature,
# which is fine for running on your own Mac (no Apple developer account).
# Run again after every build, because building replaces the binary.
set -eu
here="$(cd "$(dirname "$0")" && pwd)"
bin="${1:-$here/../target/release/lodge}"
codesign --force --sign - --entitlements "$here/../packaging/macos/lodge.entitlements" "$bin"
echo "Signed $bin"
