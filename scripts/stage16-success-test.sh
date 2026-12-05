#!/bin/bash
# Stage 16 success test - volumes and bind mounts.
#
#   sudo bash scripts/stage16-success-test.sh
#   unshare --user --map-root-user bash scripts/stage16-success-test.sh
#
# A volume is a deliberate hole in the container's filesystem isolation.
# That is what it is for, and it is why the assertions here are as much
# about what does NOT happen as about what does: the target is created
# inside the container and never on the host, `:ro` is read-only through
# submounts and not merely at the top, a volume nobody mounted is not
# visible, and mounting over `/` is refused rather than attempted.
#
# The two mechanics worth knowing, because both have a wrong version that
# appears to work:
#
#   - The SOURCE is resolved by the parent, before the pivot. The container
#     never influences it, so no symlink inside the image can redirect the
#     mount. Resolving device and volume sources through the container's
#     own tree is the vector CVE-2025-31133 used.
#   - The TARGET and every directory above it are created by the CHILD,
#     above the overlay. Created parent-side they land underneath the
#     overlay, which then hides them, and the mount fails with ENOENT
#     pointing at a path that plainly exists.

set -u
cd "$(dirname "$0")/.." || exit 1
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/tmp/rustainer-target}"

PASS=0
FAIL=0
SKIP=0
ok() { PASS=$((PASS + 1)); echo "  PASS  $1"; }
bad() { FAIL=$((FAIL + 1)); echo "  FAIL  $1"; }
skip() { SKIP=$((SKIP + 1)); echo "  SKIP  $1"; }
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1 (got '$2', want '$3')"; fi; }
refuses() { # label, expected substring, command...
    local label=$1 want=$2; shift 2
    local out rc
    out=$("$@" 2>&1); rc=$?
    if [ "$rc" -ne 0 ] && echo "$out" | grep -q "$want"; then
        ok "$label"
    else
        bad "$label (rc=$rc, said: $(echo "$out" | tail -1 | cut -c1-110))"
    fi
}

[ "$(uname -s)" = Linux ] || { echo "needs Linux" >&2; exit 2; }

B="${RUSTAINER_BIN:-}"
if [ -z "$B" ]; then
    cargo build --release --quiet || exit 1
    B="$CARGO_TARGET_DIR/release/rustainer"
fi
[ -x "$B" ] || { echo "no rustainer binary at '$B'" >&2; exit 2; }

SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/rustainer-stage16.XXXXXX")
MOUNTED_TMPFS=no
if [ "$(stat -fc %T "$SCRATCH")" = overlayfs ]; then
    mount -t tmpfs -o size=2g tmpfs "$SCRATCH" 2>/dev/null && MOUNTED_TMPFS=yes
fi
export RUSTAINER_ROOT="$SCRATCH/state"
export RUSTAINER_IMAGE_ROOT="$SCRATCH/images"
cleanup() {
    "$B" ps -a 2>/dev/null | tail -n +2 | awk '{print $1}' \
        | while read -r c; do [ -n "$c" ] && "$B" rm --force "$c" >/dev/null 2>&1; done
    umount "$SCRATCH/host/sub" 2>/dev/null
    [ "$MOUNTED_TMPFS" = yes ] && umount "$SCRATCH" 2>/dev/null
    rm -rf "$SCRATCH"
}
trap cleanup EXIT
echo "kernel $(uname -r) $(uname -m), uid $(id -u)"

case "$(uname -m)" in
    x86_64) ARCH=x86_64 ;; aarch64) ARCH=aarch64 ;;
    *) echo "unsupported arch" >&2; exit 2 ;;
esac
CACHE="${TMPDIR:-/tmp}/rustainer-alpine-$ARCH.tar.gz"
if [ ! -s "$CACHE" ]; then
    ALPINE="https://dl-cdn.alpinelinux.org/alpine/v3.21/releases/$ARCH"
    NAME=$(curl -fsS "$ALPINE/" | grep -o "alpine-minirootfs-[0-9.]*-$ARCH\.tar\.gz" | sort -uV | tail -1)
    curl -fsS -o "$CACHE" "$ALPINE/$NAME" || exit 2
fi
BASE="$SCRATCH/base"; mkdir -p "$BASE"
tar --same-owner -xzf "$CACHE" -C "$BASE" 2>/dev/null || tar --no-same-owner -xzf "$CACHE" -C "$BASE" || exit 2

HOST="$SCRATCH/host"
mkdir -p "$HOST"
echo "from-the-host" > "$HOST/file.txt"

R() { timeout 60 "$B" run --network none --layer "$BASE" "$@" 2>&1 | tail -1; }

echo
echo "1. A bind mount is the same directory, seen from both sides"
check "the container reads what the host wrote" \
    "$(R -v "$HOST:/data" /bin/cat /data/file.txt)" "from-the-host"
R -v "$HOST:/data" /bin/sh -c 'echo from-the-container > /data/written.txt' >/dev/null
check "and the host reads what the container wrote" \
    "$(cat "$HOST/written.txt" 2>/dev/null)" "from-the-container"

echo
echo "2. :ro is read-only, and read-only through submounts"
check "a write is refused" \
    "$(R -v "$HOST:/data:ro" /bin/sh -c '( echo x > /data/nope ) 2>/dev/null && echo wrote || echo refused')" \
    "refused"
# Read-only means read-only. It used to mean noexec as well, because the
# attribute set written for /sys was reused here, and a script on a
# read-only volume could be read and not run.
printf '#!/bin/sh\necho ran\n' > "$HOST/tool.sh"; chmod +x "$HOST/tool.sh"
check "a program on a read-only volume still runs" "$(R -v "$HOST:/data:ro" /data/tool.sh)" "ran"
# --privileged takes the read-only attribute off /sys. It took it off
# volumes too.
if grep -q '^ *0 *0 *4294967295' /proc/self/uid_map; then
    check "--privileged does not make a read-only volume writable" \
        "$(R --privileged -v "$HOST:/data:ro" /bin/sh -c '( echo x > /data/nope ) 2>/dev/null && echo wrote || echo refused')" \
        "refused"
else
    skip "--privileged needs real root"
fi
# A plain read-only remount leaves every submount of the source writable,
# which is the trap /sys hit: the top looks right and the inside is not.
mkdir -p "$HOST/sub"
if mount -t tmpfs tmpfs "$HOST/sub" 2>/dev/null; then
    echo seed > "$HOST/sub/seed"
    check "a submount of the source is read-only too" \
        "$(R -v "$HOST:/data:ro" /bin/sh -c '( echo x > /data/sub/nope ) 2>/dev/null && echo wrote || echo refused')" \
        "refused"
    check "and still readable" "$(R -v "$HOST:/data:ro" /bin/cat /data/sub/seed)" "seed"
    umount "$HOST/sub" 2>/dev/null
else
    skip "cannot create a submount here, so recursive read-only is untested"
fi

echo
echo "3. A named volume outlives the container that made it"
R -v keeper:/v /bin/sh -c 'echo persisted > /v/a' >/dev/null
check "a second container sees the first one's writes" \
    "$(R -v keeper:/v /bin/cat /v/a)" "persisted"
check "a container that does not mount it cannot see it" \
    "$(R /bin/sh -c 'ls /v >/dev/null 2>&1 && echo visible || echo absent')" "absent"

echo
echo "4. The mount point is created inside the container, never on the host"
# Every directory above the target too: `-v v:/var/lib/app/data` has to
# work on an image with no /var/lib/app.
check "a nested target the image lacks is created" \
    "$(R -v keeper:/var/lib/app/data /bin/cat /var/lib/app/data/a)" "persisted"
R -v "$HOST:/etc/mountpoint" /bin/true >/dev/null
[ -e /etc/mountpoint ] \
    && bad "the container's mount point was created on the HOST" \
    || ok "no mount point appeared on the host"
check "and it did not appear in the image's layer either" \
    "$([ -e "$BASE/etc/mountpoint" ] && echo leaked || echo clean)" "clean"

echo
echo "5. A volume shadows the image's content, and only while it is mounted"
mkdir -p "$BASE/shadowed" && echo from-the-image > "$BASE/shadowed/which"
check "without a volume the image's file is there" \
    "$(R /bin/cat /shadowed/which)" "from-the-image"
mkdir -p "$SCRATCH/hostdir"
check "a host directory mounted there hides the image's file" \
    "$(R -v "$SCRATCH/hostdir:/shadowed" /bin/sh -c 'cat /shadowed/which 2>/dev/null || echo hidden')" "hidden"
check "and the image is unchanged afterwards" \
    "$(cat "$BASE/shadowed/which")" "from-the-image"

echo
echo "6. Removing a container does not remove its volumes"
# The opposite would be a data-loss bug, and `rm` is the command people
# run most freely.
ID=$(timeout 60 "$B" run -d --network none --layer "$BASE" -v keeper:/v /bin/sleep 30 2>/dev/null)
[ -n "$ID" ] && timeout 60 "$B" stop -t 0 "$ID" >/dev/null 2>&1 && "$B" rm "$ID" >/dev/null 2>&1
check "the volume survives rm" "$(R -v keeper:/v /bin/cat /v/a)" "persisted"

echo
echo "7. volume ls and volume rm"
"$B" volume ls | grep -q keeper && ok "volume ls lists it" || bad "volume ls did not list it"
# Containers from the sections above still name it, stopped or not, and
# one of them started again would expect its data.
HELD=$("$B" volume rm keeper 2>&1)
case "$HELD" in *"in use by container"*) ok "volume rm refuses while a container still has it" ;; *) bad "volume rm did not refuse a volume in use (got '$HELD')" ;; esac
for c in $(echo "$HELD" | sed -n 's/.*container(s): \(.*\)\. Remove.*/\1/p' | tr -d ','); do "$B" rm -f "$c" >/dev/null 2>&1; done
"$B" volume rm keeper >/dev/null 2>&1 && ok "volume rm removes it" || bad "volume rm failed"
"$B" volume ls | grep -q keeper && bad "it is still listed after rm" || ok "it is gone after rm"
refuses "volume rm refuses a path, not just a name" "not a volume name" \
    "$B" volume rm ../../etc
refuses "volume rm refuses one that does not exist" "no such volume" \
    "$B" volume rm neverexisted

echo
echo "8. Refusals say what is wrong"
refuses "a relative destination" "absolute path" \
    timeout 60 "$B" run --network none --layer "$BASE" -v "$HOST:relative" /bin/true
refuses "mounting over /" "whole" \
    timeout 60 "$B" run --network none --layer "$BASE" -v "$HOST:/" /bin/true
refuses "a destination containing .." "may not contain" \
    timeout 60 "$B" run --network none --layer "$BASE" -v "$HOST:/a/../b" /bin/true
refuses "an unusable volume name" "usable volume name" \
    timeout 60 "$B" run --network none --layer "$BASE" -v "bad name:/x" /bin/true
refuses "an unknown mount option" "not a mount option" \
    timeout 60 "$B" run --network none --layer "$BASE" -v "$HOST:/data:z" /bin/true
refuses "a one-field volume spec" "is not" \
    timeout 60 "$B" run --network none --layer "$BASE" -v "/data" /bin/true

echo
echo "9. A missing host directory is created, a missing host FILE is not"
# Docker creates a missing directory and scripts depend on it. A missing
# file is far more likely to be a typo than an intention, so binding one
# that does not exist produces an empty file rather than a confusing
# mount error - we create the directory, and the leaf becomes a file only
# when the source already is one.
NEW="$SCRATCH/created-on-demand"
R -v "$NEW:/d" /bin/sh -c 'echo made > /d/f' >/dev/null
check "a missing host directory is created" "$(cat "$NEW/f" 2>/dev/null)" "made"
echo hostfile > "$SCRATCH/single.txt"
check "a host FILE binds as a file" \
    "$(R -v "$SCRATCH/single.txt:/etc/single.txt" /bin/cat /etc/single.txt)" "hostfile"
check "--tmpfs is a tmpfs of the size asked for, at a path the image does not have" \
    "$(R --tmpfs /made/up:size=2m /bin/sh -c 'grep " /made/up tmpfs " /proc/mounts | grep -c size=2048k')" "1"
case "$(R --tmpfs /x:bogus /bin/true 2>&1)" in
*"not an option"*) ok "--tmpfs refuses an option it does not know" ;;
*) bad "--tmpfs refuses an option it does not know" ;;
esac
# A socket and a device node need a file as their mount point too;
# is_file() is false for both, which once made `-v docker.sock` fail.
python3 -c 'import socket,sys; socket.socket(socket.AF_UNIX).bind(sys.argv[1])' "$SCRATCH/s.sock"
check "a host SOCKET binds as a socket" \
    "$(R -v "$SCRATCH/s.sock:/run/s.sock" /bin/sh -c 'test -S /run/s.sock && echo socket' 2>&1)" "socket"
check "--device gives the container the host's node, under the name asked for" \
    "$(R --device /dev/zero:/dev/myzero /bin/sh -c 'test -c /dev/myzero && head -c 3 /dev/myzero | wc -c' 2>&1)" "3"
case "$(R --device "$SCRATCH/single.txt" /bin/true 2>&1)" in
*"is not a device"*) ok "--device refuses something that is not a device" ;;
*) bad "--device refuses something that is not a device" ;;
esac
# An image may list one layer several times (an empty one per
# metadata-only instruction is the usual case), the store keeps a layer
# once, and the kernel refuses a directory twice in one overlay.
check "a layer listed twice still mounts" "$(R --layer "$BASE" /bin/echo twice)" "twice"

echo
echo "10. /dev/shm, resource limits, and the kernel settings a container owns"
check "--shm-size is how big /dev/shm is" \
    "$(R --shm-size 128m /bin/sh -c 'grep -c " /dev/shm tmpfs .*size=131072k" /proc/mounts')" "1"
check "and it is still everyone's to write to" \
    "$(R --shm-size 8m /bin/sh -c 'stat -c %a /dev/shm')" "1777"
check "--ulimit sets the soft and the hard limit" \
    "$(R --ulimit nofile=1234:2345 /bin/sh -c 'echo $(ulimit -Sn) $(ulimit -Hn)')" "1234 2345"
check "one number is both" \
    "$(R --ulimit nofile=999 /bin/sh -c 'echo $(ulimit -Sn) $(ulimit -Hn)')" "999 999"
case "$(R --ulimit files=1 /bin/true 2>&1)" in
*"is not a limit"*) ok "a limit that does not exist is refused by name" ;;
*) bad "a limit that does not exist is refused by name" ;;
esac
check "--sysctl sets a network setting in the container's own network" \
    "$(R --sysctl net.core.somaxconn=1234 /bin/cat /proc/sys/net/core/somaxconn)" "1234"
check "and an IPC one in its own IPC namespace" \
    "$(R --sysctl kernel.msgmax=16384 /bin/cat /proc/sys/kernel/msgmax)" "16384"
HOST_SWAP=$(cat /proc/sys/vm/swappiness)
case "$(timeout 60 "$B" run --network none --layer "$BASE" --sysctl vm.swappiness=1 /bin/true 2>&1)" in
*"the host's"*) ok "a setting that is the host's is refused" ;;
*) bad "a setting that is the host's is refused" ;;
esac
check "and the host's value is untouched" "$(cat /proc/sys/vm/swappiness)" "$HOST_SWAP"
case "$(timeout 60 "$B" run --network none --layer "$BASE" --ipc host --sysctl kernel.msgmax=1 /bin/true 2>&1)" in
*"the host's"*) ok "as is an IPC setting when the IPC namespace is the host's" ;;
*) bad "as is an IPC setting when the IPC namespace is the host's" ;;
esac
check "--ipc host is the host's IPC namespace" \
    "$(R --ipc host /bin/sh -c 'readlink /proc/self/ns/ipc')" "$(readlink /proc/self/ns/ipc)"
if [ "$(R /bin/sh -c 'readlink /proc/self/ns/ipc')" != "$(readlink /proc/self/ns/ipc)" ]; then
    ok "and without it the container has its own"
else
    bad "and without it the container has its own"
fi

# A container on the host's network resolves names the way the host
# does. It used to have no resolv.conf at all.
check "--network host has the host's resolv.conf" \
    "$(timeout 60 "$B" run --network host --layer "$BASE" /bin/sh -c 'grep -c "" /etc/resolv.conf' 2>/dev/null | tail -1)" \
    "$(grep -c "" /etc/resolv.conf)"
check "and the host's names" \
    "$(timeout 60 "$B" run --network host --layer "$BASE" /bin/sh -c 'grep -c "" /etc/hosts' 2>/dev/null | tail -1)" \
    "$(grep -c "" /etc/hosts)"

echo
echo "10b. A device as its vendor describes it (CDI)"
# What makes a GPU usable is not its node but the driver libraries that
# match this host's kernel module, and the vendor's CDI spec is where
# those are listed. A made-up device with a real shared library stands
# in for one here.
if command -v cc >/dev/null 2>&1; then
    mkdir -p "$SCRATCH/cdi" "$SCRATCH/drv"
    echo 'int fake_gpu(void) { return 1; }' > "$SCRATCH/drv/f.c"
    cc -shared -fPIC -Wl,-soname,libfakegpu.so.1 -o "$SCRATCH/drv/libfakegpu.so.550.1" "$SCRATCH/drv/f.c" 2>/dev/null
    cat > "$SCRATCH/cdi/fake.json" <<CDIEND
{"cdiVersion": "0.6.0", "kind": "example.com/gpu",
 "devices": [{"name": "all", "containerEdits": {"deviceNodes": [{"path": "/dev/fakegpu0", "hostPath": "/dev/zero"}]}}],
 "containerEdits": {
   "env": ["FAKE_GPU=present", "OVERRIDDEN=by-the-spec"],
   "mounts": [{"hostPath": "$SCRATCH/drv/libfakegpu.so.550.1", "containerPath": "/usr/lib/libfakegpu.so.550.1", "options": ["ro", "nosuid", "nodev", "bind"]}],
   "hooks": [
     {"hookName": "createContainer", "path": "/usr/bin/vendor-hook", "args": ["vendor-hook", "update-ldcache", "--folder", "/usr/lib"]},
     {"hookName": "createContainer", "path": "/usr/bin/vendor-hook", "args": ["vendor-hook", "create-symlinks", "--link", "libfakegpu.so.1::/usr/lib/libfakegpu.so"]},
     {"hookName": "createContainer", "path": "/usr/bin/vendor-hook", "args": ["vendor-hook", "something-else"]}]}}
CDIEND
    C() { RUSTAINER_CDI_DIRS="$SCRATCH/cdi" timeout 60 "$B" run --network none --layer "$BASE" "$@" 2>&1; }
    check "the device's node is there" "$(C --device example.com/gpu=all /bin/sh -c 'test -c /dev/fakegpu0 && echo node' | tail -1)" "node"
    check "its driver library is mounted, read-only" \
        "$(C --device example.com/gpu=all /bin/sh -c 'test -s /usr/lib/libfakegpu.so.550.1 && grep -c " /usr/lib/libfakegpu.so.550.1 ro" /proc/self/mountinfo' | tail -1)" "1"
    check "under the name programs are linked against" \
        "$(C --device example.com/gpu=all /bin/sh -c 'readlink /usr/lib/libfakegpu.so.1' | tail -1)" "libfakegpu.so.550.1"
    check "and the link the spec asked for" \
        "$(C --device example.com/gpu=all /bin/sh -c 'readlink /usr/lib/libfakegpu.so' | tail -1)" "libfakegpu.so.1"
    check "its environment is set, and -e still wins" \
        "$(C --device example.com/gpu=all -e OVERRIDDEN=by-the-user /bin/sh -c 'echo $FAKE_GPU $OVERRIDDEN' | tail -1)" "present by-the-user"
    contains "a hook it does not know is named, and not run" \
        "$(C --device example.com/gpu=all /bin/true)" 'hook "something-else" is not run'
    contains "a device nobody described is refused" \
        "$(C --device example.com/gpu=7 /bin/true)" "has no device"
    contains "as is a kind with no spec" \
        "$(C --device other.com/fpga=0 /bin/true)" "no CDI spec"
    check "an ordinary --device still works beside it" \
        "$(C --device /dev/zero:/dev/myzero --device example.com/gpu=all /bin/sh -c 'test -c /dev/myzero && test -c /dev/fakegpu0 && echo both' | tail -1)" "both"
else
    for _ in 1 2 3 4 5 6 7 8 9; do skip "no C compiler to make a library with"; done
fi

echo
echo "11. Sharing another container's network and IPC"
# What a sidecar is: a second container in the first one's network, so
# `localhost` is the same place for both.
if [ "$(awk '{print $1, $2, $3}' /proc/self/uid_map 2>/dev/null)" = "0 0 4294967295" ]; then
    FIRST=$("$B" run -d --network none --layer "$BASE" /bin/sleep 300 2>/dev/null | tail -1)
    sleep 0.5
    NS() { timeout 30 "$B" exec "$FIRST" /bin/sh -c "readlink /proc/self/ns/$1" 2>/dev/null | tail -1; }
    check "--network container:<id> is that container's network" \
        "$(R2() { timeout 60 "$B" run --network "container:$FIRST" --layer "$BASE" "$@" 2>&1 | tail -1; }; R2 /bin/sh -c 'readlink /proc/self/ns/net')" "$(NS net)"
    check "--ipc container:<id> is that container's IPC namespace" \
        "$(R --ipc "container:$FIRST" /bin/sh -c 'readlink /proc/self/ns/ipc')" "$(NS ipc)"
    if [ "$(R /bin/sh -c 'readlink /proc/self/ns/net')" != "$(NS net)" ]; then
        ok "and a container that does not ask has its own"
    else
        bad "and a container that does not ask has its own"
    fi
    "$B" rm --force "$FIRST" >/dev/null 2>&1
    case "$(timeout 60 "$B" run --network "container:$FIRST" --layer "$BASE" /bin/true 2>&1)" in
    *"is not running"*) ok "sharing with a container that is gone says so" ;;
    *) bad "sharing with a container that is gone says so" ;;
    esac
else
    for _ in 1 2 3 4; do skip "joining another container's namespace needs the initial user namespace"; done
fi

echo
echo "$PASS passed, $FAIL failed, $SKIP skipped"
[ "$FAIL" -eq 0 ]
