#!/bin/bash
# Stage 27 success test - pause, and cp.
#
#   sudo bash scripts/stage27-success-test.sh
#
# Two things done to a running container from outside it.
#
# `pause` freezes its cgroup: every process stops where it stands and
# none of them is told. The test is a counter that stops counting.
#
# `cp` moves files in and out, and the part worth testing is where it
# does the work. A container's files are reached by joining its mount
# namespace, not by walking /proc/<pid>/root from the host, because
# from the host a symlink the container made to /etc is a symlink to
# the HOST's /etc. So the assertions that matter here plant exactly
# that symlink and check which file was read, and which was written.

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
contains() { case "$2" in *"$3"*) ok "$1" ;; *) bad "$1 (got '$(echo "$2" | head -c 160)')" ;; esac; }

[ "$(uname -s)" = Linux ] || { echo "needs Linux" >&2; exit 2; }
B="${RUSTAINER_BIN:-}"
if [ -z "$B" ]; then
    cargo build --release --quiet || exit 1
    B="$CARGO_TARGET_DIR/release/rustainer"
fi
[ -x "$B" ] || { echo "no rustainer binary at '$B'" >&2; exit 2; }

SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/rustainer-stage27.XXXXXX")
MOUNTED_TMPFS=no
if [ "$(stat -fc %T "$SCRATCH")" = overlayfs ]; then
    mount -t tmpfs -o size=2g tmpfs "$SCRATCH" 2>/dev/null && MOUNTED_TMPFS=yes
fi
export RUSTAINER_ROOT="$SCRATCH/state"
export RUSTAINER_IMAGE_ROOT="$SCRATCH/images"
mkdir -p "$RUSTAINER_IMAGE_ROOT"
SERVE_PID=
cleanup() {
    [ -n "$SERVE_PID" ] && kill "$SERVE_PID" 2>/dev/null
    "$B" ps -a 2>/dev/null | tail -n +2 | awk '{print $1}' \
        | while read -r c; do [ -n "$c" ] && "$B" rm --force "$c" >/dev/null 2>&1; done
    if [ "$MOUNTED_TMPFS" = yes ]; then
        for _ in 1 2 3 4 5 6; do umount "$SCRATCH" 2>/dev/null && break; sleep 0.5; done
    fi
    rm -rf "$SCRATCH"
}
trap cleanup EXIT
echo "kernel $(uname -r) $(uname -m), uid $(id -u)"

# shellcheck source=scripts/registry-fallback.sh
. "$(dirname "$0")/registry-fallback.sh"
try_pull alpine:3.21
case $? in
    0) IMG=$PULLED ;;
    2) echo "every registry rate-limited this address" >&2; exit 2 ;;
    *) echo "cannot pull an image: $PULL_ERR" >&2; exit 2 ;;
esac


SERVE_PID=
echo
echo "1. Pause"
# The counter is replaced by a rename, so a reader never finds it
# between being emptied and being written.
"$B" run -d --name tick --network none "$IMG" sh -c 'i=0; while true; do i=$((i+1)); echo $i > /count.new; mv /count.new /count; sleep 0.1; done' >/dev/null 2>&1
sleep 1
PAUSE_OUT=$("$B" pause tick 2>&1); PAUSE_RC=$?
if [ "$PAUSE_RC" -ne 0 ] && echo "$PAUSE_OUT" | grep -q "no cgroup of its own"; then
    skip "pause: this user's containers have no cgroup of their own to freeze"
    contains "and the refusal says why" "$PAUSE_OUT" "nothing to freeze it with"
else
    check "pause succeeds" "$PAUSE_RC" "0"
    contains "ps shows it paused" "$("$B" ps 2>&1)" "paused"
    # Read from outside: a command sent in would freeze with the rest.
    PID=$("$B" ps | awk '$1 == "tick" { print $3 }')
    A=$(cat "/proc/$PID/root/count" 2>/dev/null)
    sleep 0.6
    C=$(cat "/proc/$PID/root/count" 2>/dev/null)
    check "a paused container's processes do not run" "$A" "$C"
    check "unpause succeeds" "$("$B" unpause tick >/dev/null 2>&1; echo $?)" "0"
    sleep 0.6
    D=$("$B" exec tick cat /count 2>/dev/null)
    check "and it carries on from where it stood" "$([ "$D" -gt "$C" ] && echo counting)" "counting"
    "$B" pause tick >/dev/null 2>&1
    timeout 30 "$B" stop -t 1 tick >/dev/null 2>&1
    check "a paused container can still be stopped" "$?" "0"
    contains "pausing is in the event log" "$("$B" events --since 900 --limit 200 2>&1)" "pause"
fi
"$B" rm --force tick >/dev/null 2>&1
refused() { if "$@" >/dev/null 2>&1; then bad "$DESC"; else ok "$DESC"; fi; }
DESC="pausing a container that is not there is refused"; refused "$B" pause nosuch

echo
echo "2. Copying out"
"$B" run -d --name box --network none "$IMG" sh -c 'mkdir -p /data/sub; echo one > /data/a; echo two > /data/sub/b; ln -s a /data/link; sleep 300' >/dev/null 2>&1
sleep 0.5
OUT="$SCRATCH/out"; mkdir -p "$OUT"
"$B" cp box:/data/a "$OUT/a.txt" >/dev/null 2>&1
check "a file comes out under the name asked for" "$(cat "$OUT/a.txt" 2>&1)" "one"
"$B" cp box:/data/a "$OUT" >/dev/null 2>&1
check "or into a directory, under its own" "$(cat "$OUT/a" 2>&1)" "one"
"$B" cp box:/data "$OUT/tree" >/dev/null 2>&1
check "a directory comes out whole" "$(cat "$OUT/tree/sub/b" 2>&1)" "two"
check "a symlink comes out as a symlink" "$(readlink "$OUT/tree/link" 2>&1)" "a"
check "to - it is a tar on standard output" \
    "$("$B" cp box:/data/sub - 2>/dev/null | tar -t 2>/dev/null | sort | tr '\n' ' ')" "sub/ sub/b "
DESC="a path that is not there is refused"; refused "$B" cp box:/nosuch "$OUT/x"
check "and leaves nothing half-made behind" "$(ls -A "$OUT" | grep -c rustainer-cp)" "0"

echo
echo "3. Copying in"
mkdir -p "$SCRATCH/src/deep"; echo "from host" > "$SCRATCH/src/f"; echo "deeper" > "$SCRATCH/src/deep/g"
"$B" cp "$SCRATCH/src/f" box:/tmp/renamed >/dev/null 2>&1
check "a file goes in under the name asked for" "$("$B" exec box cat /tmp/renamed 2>&1)" "from host"
"$B" cp "$SCRATCH/src/f" box:/tmp >/dev/null 2>&1
check "or into a directory, under its own" "$("$B" exec box cat /tmp/f 2>&1)" "from host"
"$B" cp "$SCRATCH/src" box:/tmp/tree >/dev/null 2>&1
check "a directory goes in whole" "$("$B" exec box cat /tmp/tree/deep/g 2>&1)" "deeper"
check "from - it is a tar on standard input" \
    "$(tar -c -C "$SCRATCH/src" deep 2>/dev/null | "$B" cp - box:/srv >/dev/null 2>&1; "$B" exec box cat /srv/deep/g 2>&1)" "deeper"

"$B" exec box rm /etc/motd >/dev/null 2>&1
DIFF=$("$B" diff box 2>&1)
contains "diff lists what the container added" "$DIFF" "A /data/sub/b"
contains "what it deleted" "$DIFF" "D /etc/motd"
contains "and the directory that changed under it" "$DIFF" "C /etc"
check "and not what it left alone" "$(echo "$DIFF" | grep -c '/bin/busybox')" "0"
contains "top lists what runs in it" "$("$B" top box 2>&1)" "sleep 300"

echo
echo "4. A container's symlinks stay the container's"
# The host file a careless copy would reach. Absolute, so that the
# same path means something inside the container too.
mkdir -p "$SCRATCH/victim"; echo "host secret" > "$SCRATCH/victim/secret"
"$B" exec box sh -c "mkdir -p '$SCRATCH/victim' /trap && echo 'container file' > '$SCRATCH/victim/secret' && ln -s '$SCRATCH/victim' /trap/dir && ln -s '$SCRATCH/victim/secret' /trap/file" >/dev/null 2>&1
"$B" cp box:/trap/dir/secret "$OUT/read-through" >/dev/null 2>&1
check "reading through a symlinked directory reads the container's file" "$(cat "$OUT/read-through" 2>&1)" "container file"
echo "overwritten" > "$SCRATCH/src/secret"
"$B" cp "$SCRATCH/src/secret" box:/trap/dir >/dev/null 2>&1
check "writing through one writes the container's file" \
    "$("$B" exec box cat "$SCRATCH/victim/secret" 2>&1)" "overwritten"
check "and the host's file of that name is untouched" "$(cat "$SCRATCH/victim/secret")" "host secret"

echo
echo "5. A container that is not running, and export"
"$B" export box 2>/dev/null | tar -t > "$SCRATCH/export-running.txt" 2>/dev/null
contains "export writes the whole filesystem: what the image had" "$(cat "$SCRATCH/export-running.txt")" "bin/busybox"
contains "and what the container wrote" "$(cat "$SCRATCH/export-running.txt")" "data/sub/b"
check "but nothing of what is mounted over it" "$(grep -c 'proc/self\|proc/1/' "$SCRATCH/export-running.txt")" "0"
# Deleted from the image while it ran: a file earlier, and now a whole
# directory. Both are records in its writable layer.
"$B" exec box rm -r /media >/dev/null 2>&1
"$B" stop -t 1 box >/dev/null 2>&1
"$B" cp box:/data/sub/b "$OUT/from-stopped" >/dev/null 2>&1
check "a stopped container's files can still be copied out" "$(cat "$OUT/from-stopped" 2>&1)" "two"
# /trap/dir points at a path that exists on the host and held a file
# only in the container's /tmp, which went with the container's
# processes. So the honest outcomes are "nothing" or the container's
# file - never the host's.
"$B" cp box:/trap/dir/secret "$OUT/stopped-through" >/dev/null 2>&1
check "a symlink in a stopped container still does not lead to the host" \
    "$(cat "$OUT/stopped-through" 2>/dev/null | grep -c 'host secret')" "0"
"$B" cp box:/data/link "$OUT/stopped-link" >/dev/null 2>&1
check "and a symlink copied out is the symlink" "$(readlink "$OUT/stopped-link" 2>&1)" "a"
"$B" export box 2>/dev/null | "$B" import -c 'CMD ["cat", "/data/a"]' - exported:1 >/dev/null 2>&1
check "an export imports as an image that has the container's files" \
    "$(timeout 60 "$B" run --rm --network none exported:1 2>/dev/null)" "one"

echo
echo "6. Copying into a container that is not running"
"$B" cp "$SCRATCH/src/f" box:/data/late >/dev/null 2>&1
check "a file goes into a stopped container" "$?" "0"
"$B" cp "$SCRATCH/src/f" box:/etc/motd >/dev/null 2>&1
"$B" cp "$SCRATCH/src" box:/media >/dev/null 2>&1
"$B" cp "$SCRATCH/src/f" box:/data/sub >/dev/null 2>&1
check "the copy is in what the stopped container holds" "$("$B" cp box:/data/late - 2>/dev/null | tar -xO 2>/dev/null)" "from host"
"$B" start box >/dev/null 2>&1
sleep 0.5
check "and is there when it is started" "$("$B" exec box cat /data/late 2>&1)" "from host"
check "a file put where one was deleted is the new file" "$("$B" exec box cat /etc/motd 2>&1)" "from host"
check "a directory put where one was deleted has only what was copied" \
    "$("$B" exec box ls /media 2>&1 | tr '\n' ' ')" "deep f secret "
check "a file added to a directory joins what was there" "$("$B" exec box ls /data/sub 2>&1 | tr '\n' ' ')" "b f "
check "and the image's own files are still under it all" "$("$B" exec box sh -c 'test -x /bin/busybox && echo there' 2>&1)" "there"

echo
echo "7. Another name"
DESC="a running container is not renamed"; refused "$B" rename box crate
contains "and is told how" "$("$B" rename box crate 2>&1)" "stop it"
"$B" stop -t 1 box >/dev/null 2>&1
check "a stopped one is" "$("$B" rename box crate 2>&1)" "crate"
check "ps knows it by the new name and not the old" \
    "$("$B" ps -a 2>&1 | awk '$1 == "crate" || $1 == "box" { print $1 }' | tr '\n' ' ')" "crate "
"$B" start crate >/dev/null 2>&1
sleep 0.5
check "it starts under the new name, with its files" "$("$B" exec crate cat /data/late 2>&1)" "from host"
"$B" stop -t 1 crate >/dev/null 2>&1
"$B" run -d --name other --network none "$IMG" sleep 300 >/dev/null 2>&1
DESC="a name already taken is refused"; refused "$B" rename crate other
"$B" rm --force other >/dev/null 2>&1
"$B" rm --force crate >/dev/null 2>&1
check "and removing it under the new name leaves nothing" "$("$B" ps -a 2>&1 | tail -n +2 | wc -l | tr -d ' ')" "0"

echo
echo "$PASS passed, $FAIL failed, $SKIP skipped"
[ "$FAIL" -eq 0 ]
