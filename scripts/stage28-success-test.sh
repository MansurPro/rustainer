#!/bin/bash
# Stage 28 success test - commit, save and load.
#
#   sudo bash scripts/stage28-success-test.sh
#
# Images that came from neither a registry nor a Dockerfile.
#
# `commit` makes an image of a container: what it wrote becomes one more
# layer on the image it was started from, deletions included. `save`
# writes images to an archive and `load` takes one in - and since an
# archive is somebody else's bytes, the test that matters is the one
# that changes a byte and checks the load is refused.
#
# Where a Docker daemon is running, the archive is also carried across:
# saved here and run there, saved there and run here.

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

SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/rustainer-stage28.XXXXXX")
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
refused() { if "$@" >/dev/null 2>&1; then bad "$DESC"; else ok "$DESC"; fi; }
R() { timeout 120 "$B" run --rm --network none "$@" 2>/dev/null; }

echo
echo "1. Commit"
"$B" run -d --name box --network none "$IMG" sh -c 'echo made > /made; rm /etc/hostname 2>/dev/null; rm /bin/arch; sleep 300' >/dev/null 2>&1
sleep 0.5
DIGEST=$("$B" commit box snap:1 2>&1)
contains "commit prints the new image's digest" "$DIGEST" "sha256:"
contains "the image is in the store" "$("$B" images 2>&1)" "snap"
check "a container of it has what the first one wrote" "$(R snap:1 cat /made)" "made"
check "and lacks what the first one deleted" "$(R snap:1 sh -c 'test -e /bin/arch && echo there || echo gone')" "gone"
check "the rest of the image is under it" "$(R snap:1 sh -c 'test -x /bin/busybox && echo there')" "there"
check "the original image is unchanged" "$(R "$IMG" sh -c 'test -e /made && echo there || echo absent')" "absent"
check "the container it was made from carries on" "$("$B" exec box cat /made 2>&1)" "made"
"$B" rm --force box >/dev/null 2>&1
DESC="committing a container that is not there is refused"; refused "$B" commit nosuch snap:2

echo
echo "2. Save"
AR="$SCRATCH/images.tar"
"$B" save -o "$AR" snap:1 >/dev/null 2>&1
check "save writes an archive" "$([ -s "$AR" ] && echo written)" "written"
LIST=$(tar -tf "$AR" 2>/dev/null)
contains "an OCI image layout" "$LIST" "index.json"
contains "with the file Docker's loader reads" "$LIST" "manifest.json"
check "to standard output it is the same archive" "$("$B" save snap:1 2>/dev/null | tar -t 2>/dev/null | grep -c '^blobs/sha256/')" \
    "$(echo "$LIST" | grep -c '^blobs/sha256/')"
DESC="saving an image that is not there is refused"; refused "$B" save -o "$SCRATCH/none.tar" nosuch:1

echo
echo "3. Load"
"$B" rmi snap:1 >/dev/null 2>&1
check "the image is gone before it is loaded" "$("$B" images 2>&1 | grep -c snap)" "0"
contains "load names what it loaded" "$("$B" load -i "$AR" 2>&1)" "Loaded image:"
check "and it runs" "$(R snap:1 cat /made)" "made"
"$B" rmi snap:1 >/dev/null 2>&1
check "load reads standard input too" "$("$B" load < "$AR" >/dev/null 2>&1; R snap:1 cat /made)" "made"

echo
echo "4. An archive is somebody else's bytes"
mkdir -p "$SCRATCH/bad"; tar -xf "$AR" -C "$SCRATCH/bad"
BIGGEST=$(ls -S "$SCRATCH/bad/blobs/sha256" | head -1)
printf 'x' >> "$SCRATCH/bad/blobs/sha256/$BIGGEST"
tar -cf "$SCRATCH/bad.tar" -C "$SCRATCH/bad" .
"$B" rmi snap:1 >/dev/null 2>&1
contains "a blob that is not what its name says is refused" "$("$B" load -i "$SCRATCH/bad.tar" 2>&1)" "not what its name says"
check "and nothing of it is tagged" "$("$B" images 2>&1 | grep -c snap)" "0"
# The archive Docker wrote before version 25: a manifest.json, a config
# file and a plain tar a layer, with no digests anywhere. Made here
# from the layout, since no such Docker is at hand.
OLD="$SCRATCH/old"; mkdir -p "$OLD"
CFG=$(sed 's/.*"Config":"\([^"]*\)".*/\1/' "$SCRATCH/bad/manifest.json")
cp "$SCRATCH/bad/$CFG" "$OLD/config.json"
N=0; LAYERS=""
for L in $(sed 's/.*"Layers":\[\([^]]*\)\].*/\1/' "$SCRATCH/bad/manifest.json" | tr -d '"' | tr ',' ' '); do
    N=$((N + 1)); mkdir -p "$OLD/l$N"
    tar -xOf "$AR" "$L" | gzip -dc > "$OLD/l$N/layer.tar" 2>/dev/null
    LAYERS="$LAYERS${LAYERS:+,}\"l$N/layer.tar\""
done
echo "[{\"Config\":\"config.json\",\"RepoTags\":[\"oldstyle:1\"],\"Layers\":[$LAYERS]}]" > "$OLD/manifest.json"
tar -cf "$SCRATCH/old.tar" -C "$OLD" .
contains "an archive in Docker's older format loads too" "$("$B" load -i "$SCRATCH/old.tar" 2>&1)" "oldstyle"
check "and runs" "$(R oldstyle:1 cat /made)" "made"
echo "tampered" >> "$OLD/l$N/layer.tar"; tar -cf "$SCRATCH/old-bad.tar" -C "$OLD" .
"$B" rmi oldstyle:1 >/dev/null 2>&1
DESC="one whose layer is not what its config says is refused"; refused "$B" load -i "$SCRATCH/old-bad.tar"
sed -i 's#"config.json"#"../../etc/hostname"#' "$OLD/manifest.json"; tar -cf "$SCRATCH/old-escape.tar" -C "$OLD" .
contains "and one that names a file outside itself" "$("$B" load -i "$SCRATCH/old-escape.tar" 2>&1)" "not a path inside the archive"
echo "not a tar" > "$SCRATCH/junk"
DESC="a file that is no archive is refused"; refused "$B" load -i "$SCRATCH/junk"
"$B" load -i "$AR" >/dev/null 2>&1

echo
echo "5. Changing the configuration, and importing a filesystem"
"$B" run -d --name box --network none "$IMG" sleep 300 >/dev/null 2>&1
"$B" commit -c 'CMD ["sh", "-c", "echo $GREETING from $(pwd)"]' -c 'ENV GREETING=hello' -c 'WORKDIR /tmp' box changed:1 >/dev/null 2>&1
check "commit --change sets the command, environment and directory" "$(R changed:1)" "hello from /tmp"
DESC="a change that would run something is refused"; refused "$B" commit -c 'RUN touch /x' box changed:2
"$B" rm --force box >/dev/null 2>&1
# A root filesystem to import: the base image's own layer, which for a
# one-layer image is exactly that.
mkdir -p "$SCRATCH/layout"; "$B" save "$IMG" 2>/dev/null | tar -x -C "$SCRATCH/layout" 2>/dev/null
LAYER="$SCRATCH/layout/blobs/sha256/$(ls -S "$SCRATCH/layout/blobs/sha256" | head -1)"
gzip -dc "$LAYER" 2>/dev/null | "$B" import -c 'CMD ["sh", "-c", "echo imported and running"]' - imported:1 >/dev/null 2>&1
contains "import makes an image of a tar of a filesystem" "$("$B" images 2>&1)" "imported"
check "which runs, with the command it was given" "$(R imported:1)" "imported and running"
check "and holds the files the tar held" "$(R imported:1 sh -c 'test -x /bin/busybox && echo there')" "there"
"$B" stats --no-stream >/dev/null 2>&1
check "stats --no-stream gives one reading and returns" "$?" "0"
"$B" run -d --name busy --network none "$IMG" sh -c 'while true; do :; done' >/dev/null 2>&1
contains "and names what is running" "$(timeout 30 "$B" stats --no-stream 2>&1)" "busy"
check "with a CPU share that shows it working" \
    "$(timeout 30 "$B" stats --no-stream busy 2>&1 | awk '$1 == "busy" { print ($2 + 0 > 1) ? "busy" : "idle:" $2 }')" "busy"
"$B" rm --force busy >/dev/null 2>&1

echo
echo "6. To Docker and back"
if (unset DOCKER_HOST; docker info >/dev/null 2>&1); then
    NAME="rustainer-stage28-$$"
    "$B" commit "$( "$B" run -d --network none snap:1 sleep 30 2>/dev/null | tail -1)" "$NAME:1" >/dev/null 2>&1
    "$B" ps -a 2>/dev/null | tail -n +2 | awk '{print $1}' | while read -r c; do "$B" rm --force "$c" >/dev/null 2>&1; done
    contains "docker load takes an archive saved here" "$("$B" save "$NAME:1" 2>/dev/null | docker load 2>&1)" "Loaded image"
    check "and Docker runs it" "$(docker run --rm --network none "$NAME:1" cat /made 2>&1)" "made"
    "$B" rmi "$NAME:1" >/dev/null 2>&1
    docker save "$NAME:1" 2>/dev/null | "$B" load >/dev/null 2>&1
    check "an archive Docker saved loads here, and runs" "$(R "$NAME:1" cat /made)" "made"
    docker rmi "$NAME:1" >/dev/null 2>&1
else
    skip "no Docker daemon here to exchange an archive with"
fi

echo
echo "$PASS passed, $FAIL failed, $SKIP skipped"
[ "$FAIL" -eq 0 ]
