#!/bin/bash
# Lodge's end-to-end test for Windows 11 on an Apple Silicon Mac.
#
# It builds Lodge, installs Windows 11 into a new VM with no typing, lets
# Windows report back (drivers found, its own disk/memory/CPU benchmarks),
# then times an everyday boot, a suspend and a resume, and writes everything
# to a summary file.
#
# You need two files first (Lodge can't download them for you):
#   - the Windows 11 Arm64 ISO, from Microsoft's "Download Windows 11 Arm64"
#     page (pick English (United States) unless you pass --language);
#   - virtio-win.iso, the free virtio drivers, from the Fedora project's
#     virtio-win download page ("Latest" build).
#
# Usage:
#   scripts/win11-e2e.sh --iso ~/Downloads/Win11_Arm64.iso \
#                        --drivers ~/Downloads/virtio-win.iso
# Options:
#   --name NAME                 VM name (default win11-e2e)
#   --accept-windows-license    skip Setup's license page: only if you've read
#                               and accept Microsoft's terms. Without it, Setup
#                               stops once on that page for you to click Accept.
#   --language CODE             the ISO's language (default en-US)
#   --keep                      keep the VM afterwards (default: keep too; pass
#                               --delete to remove it at the end)
#   --delete                    delete the VM at the end
#
# Lodge asks for a password for the Windows account it creates (or set
# LODGE_WINDOWS_PASSWORD). It's on the VM's setup CD only until Windows
# finishes installing; Lodge deletes that disk then.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
repo="$here/.."
name=win11-e2e
iso=""
drivers=""
license=""
language=en-US
delete=0

while [ $# -gt 0 ]; do
    case "$1" in
        --iso) iso="$2"; shift 2 ;;
        --drivers) drivers="$2"; shift 2 ;;
        --name) name="$2"; shift 2 ;;
        --accept-windows-license) license="--accept-windows-license"; shift ;;
        --language) language="$2"; shift 2 ;;
        --keep) delete=0; shift ;;
        --delete) delete=1; shift ;;
        -h|--help) sed -n '2,32p' "$0"; exit 0 ;;
        *) echo "unknown option: $1 (see --help)" >&2; exit 2 ;;
    esac
done
[ -f "$iso" ] || { echo "Pass the Windows 11 Arm64 ISO with --iso" >&2; exit 2; }
[ -f "$drivers" ] || { echo "Pass virtio-win.iso with --drivers" >&2; exit 2; }
[ "$(uname -s)-$(uname -m)" = "Darwin-arm64" ] || { echo "This test is for Apple Silicon Macs" >&2; exit 2; }

now() { perl -MTime::HiRes=time -e 'printf "%.2f", time'; }
since() { perl -e 'printf "%.1f", $ARGV[1] - $ARGV[0]' "$1" "$(now)"; }

# True once Windows' Remote Desktop service answers. QEMU accepts the
# connection itself as soon as it starts, so a plain "is the port open"
# check would lie; this sends the first message of the Remote Desktop
# protocol and waits for Windows' reply, which always starts with byte 3.
rdp_up() {
    perl -MIO::Socket::INET -e '
        my $s = IO::Socket::INET->new(PeerAddr => "127.0.0.1", PeerPort => $ARGV[0], Timeout => 2) or exit 1;
        $s->send(pack("H*", "030000130ee000000000000100080003000000"));
        my $r = "";
        eval { local $SIG{ALRM} = sub { die }; alarm 3; $s->sysread($r, 4); alarm 0 };
        exit(substr($r, 0, 1) eq "\x03" ? 0 : 1);
    ' "$1"
}

wait_rdp() {
    local port="$1" limit="$2" start
    start=$(date +%s)
    until rdp_up "$port"; do
        if [ $(( $(date +%s) - start )) -gt "$limit" ]; then
            return 1
        fi
        sleep 0.2
    done
}

echo "== Building and signing Lodge"
(cd "$repo" && cargo build --release -p lodge-cli)
"$here/macos-sign.sh" "$repo/target/release/lodge"
lodge="$repo/target/release/lodge"
"$lodge" doctor

if "$lodge" info "$name" >/dev/null 2>&1; then
    echo "A VM called '$name' already exists. Delete it with \`$lodge delete $name\` or pass --name." >&2
    exit 1
fi

summary="$HOME/lodge-e2e-$(date +%Y%m%d-%H%M%S).txt"
log() { echo "$*" | tee -a "$summary"; }
log "Lodge Windows 11 end-to-end test, $(date)"
log "Mac: $(sysctl -n hw.model), $(sysctl -n hw.perflevel0.physicalcpu) performance + $(sysctl -n hw.perflevel1.physicalcpu 2>/dev/null || echo 0) efficiency cores, $(( $(sysctl -n hw.memsize) / 1073741824 )) GB, macOS $(sw_vers -productVersion)"
log "QEMU: $(qemu-system-aarch64 --version | head -1)"
log "Lodge: $(cd "$repo" && git rev-parse --short HEAD)"

echo "== Creating '$name'"
# shellcheck disable=SC2086
"$lodge" create "$name" --os windows --iso "$iso" --drivers-iso "$drivers" \
    --unattended --benchmark --language "$language" $license
"$lodge" info "$name" | tee -a "$summary"
port=$("$lodge" info "$name" | sed -n 's/.*Remote Desktop on 127.0.0.1:\([0-9]*\).*/\1/p')

echo
echo "== Installing Windows. A window opens; Windows installs, restarts a few"
echo "   times, signs in once, runs its benchmarks and shuts down by itself."
[ -n "$license" ] || echo "   Setup will stop once at Microsoft's license page for you to read and accept."
t=$(now)
"$lodge" start "$name"
install_s=$(since "$t")
log "Install, from start to Windows shutting down after its benchmarks: $install_s s"
"$lodge" report "$name" | tee -a "$summary"
if ! "$lodge" report "$name" | grep -q "Windows is ready"; then
    log "Windows didn't report back; stopping here. The VM is kept for a look."
    exit 1
fi

echo
echo "== Everyday boot"
t=$(now)
"$lodge" start "$name" > /dev/null &
job=$!
if [ -n "$port" ] && wait_rdp "$port" 300; then
    log "Boot to Remote Desktop answering: $(since "$t") s"
else
    log "Remote Desktop didn't answer within 5 minutes"
fi
echo "   Letting Windows settle for 60 seconds..."
sleep 60

echo "== Suspend"
"$lodge" suspend "$name" | tee -a "$summary"
wait "$job" || true

echo "== Resume"
t=$(now)
"$lodge" start "$name" | tee -a "$summary" &
job=$!
if [ -n "$port" ] && wait_rdp "$port" 120; then
    log "Resume to Remote Desktop answering: $(since "$t") s"
fi
sleep 5

echo "== Shutting down"
"$lodge" stop "$name"
for _ in $(seq 1 120); do
    kill -0 "$job" 2>/dev/null || break
    sleep 1
done
if kill -0 "$job" 2>/dev/null; then
    "$lodge" stop "$name" --force
fi
wait "$job" || true

if [ "$delete" = 1 ]; then
    "$lodge" delete "$name"
fi
echo
echo "Done. Summary: $summary"
echo "Open the VM any time with \`$lodge start $name\`, or \`$lodge rdp $name\` for Remote Desktop."
