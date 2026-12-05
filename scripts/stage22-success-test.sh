#!/bin/bash
# Stage 22 success test - pushing an image to a registry.
#
#   sudo bash scripts/stage22-success-test.sh
#
# RND.md §19 predicted this would be "strictly additive; shares the auth
# and transport code that pull already needs", and it was: three requests
# and a credential header on the token exchange.
#
# The ordering is the one thing that is not negotiable. BLOBS FIRST,
# MANIFEST LAST - a manifest naming blobs the registry does not have is a
# tag that resolves to a broken image, and not every registry checks.
# scripts/fake-registry.py does check, so getting it backwards fails here
# rather than six months later against somebody's Harbor.
#
# The test is a ROUND TRIP: build, push, pull into a clean store, run.
# Anything less proves the request succeeded, not that the right bytes
# arrived - and the first version of this code pushed an image whose
# manifest omitted the base layers, which passed every "did it 201?"
# check and produced a diff_id mismatch on the way back.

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
contains() { case "$2" in *"$3"*) ok "$1" ;; *) bad "$1 (got '$(echo "$2" | head -c 130)')" ;; esac; }
refuses() {
    local label=$1 want=$2; shift 2
    local out rc
    out=$("$@" 2>&1); rc=$?
    if [ "$rc" -ne 0 ] && echo "$out" | grep -q "$want"; then ok "$label"
    else bad "$label (rc=$rc, said: $(echo "$out" | tail -1 | cut -c1-110))"; fi
}

[ "$(uname -s)" = Linux ] || { echo "needs Linux" >&2; exit 2; }
command -v python3 >/dev/null 2>&1 || { echo "needs python3" >&2; exit 2; }

B="${RUSTAINER_BIN:-}"
if [ -z "$B" ]; then
    cargo build --release --quiet || exit 1
    B="$CARGO_TARGET_DIR/release/rustainer"
fi
[ -x "$B" ] || { echo "no rustainer binary at '$B'" >&2; exit 2; }

SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/rustainer-stage22.XXXXXX")
MOUNTED_TMPFS=no
if [ "$(stat -fc %T "$SCRATCH")" = overlayfs ]; then
    mount -t tmpfs -o size=4g tmpfs "$SCRATCH" 2>/dev/null && MOUNTED_TMPFS=yes
fi
export RUSTAINER_ROOT="$SCRATCH/state"
export RUSTAINER_IMAGE_ROOT="$SCRATCH/images"
mkdir -p "$RUSTAINER_IMAGE_ROOT"
REG_PID=
cleanup() {
    [ -n "$REG_PID" ] && kill "$REG_PID" 2>/dev/null
    [ -n "${OSV_PID:-}" ] && kill "$OSV_PID" 2>/dev/null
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

PORT=$((23000 + ($$ % 12000)))
python3 scripts/fake-registry.py "$SCRATCH/reg" "$PORT" > "$SCRATCH/reg.out" 2>&1 &
REG_PID=$!
for _ in $(seq 60); do grep -q '^ready ' "$SCRATCH/reg.out" 2>/dev/null && break; sleep 0.2; done
grep -q '^ready ' "$SCRATCH/reg.out" || { echo "the test registry did not start"; cat "$SCRATCH/reg.out"; exit 2; }
REG="127.0.0.1:$PORT"

CTX="$SCRATCH/ctx"
mkdir -p "$CTX"
echo "round-tripped" > "$CTX/payload.txt"
cat > "$CTX/Dockerfile" <<EOF
FROM $IMG
COPY payload.txt /payload.txt
ENV PUSHED=yes
CMD ["/bin/sh", "-c", "cat /payload.txt; echo \$PUSHED"]
EOF
timeout 600 "$B" build -t local/pushable:1 "$CTX" >/dev/null 2>&1 \
    || { echo "the build failed" >&2; exit 2; }

echo
echo "0. A scan asks about packages, and says nothing else"
# Against a stand-in for api.osv.dev, so this needs no network and the
# answer is known. What the stand-in logs is the half worth asserting:
# a scanner's job is to tell a third party something, and the claim is
# that it tells them package names and versions and nothing more.
OPORT=$((36000 + ($$ % 12000)))
python3 scripts/fake-osv.py "$SCRATCH/osv.log" "$OPORT" > "$SCRATCH/osv.out" 2>&1 &
OSV_PID=$!
for _ in $(seq 60); do grep -q '^ready ' "$SCRATCH/osv.out" 2>/dev/null && break; sleep 0.2; done
SCAN=$(RUSTAINER_OSV_URL="http://127.0.0.1:$OPORT" timeout 120 "$B" scan --json local/pushable:1 2>&1)
contains "the release is read from the image" "$SCAN" '"ecosystem":"Alpine:v3.21"'
contains "the one known flaw is found" "$SCAN" '"id":"FAKE-2026-0001"'
contains "under the name people search for" "$SCAN" '"cve":"CVE-2026-0001"'
contains "with a score computed from its vector" "$SCAN" '"score":9.8'
contains "and the fix for THIS release, not another" "$SCAN" '"fixed":"9.9.9-r0"'
SENT=$(cat "$SCRATCH/osv.log" 2>/dev/null)
contains "package names were sent" "$SENT" '"name":"busybox"'
LEAK=
for needle in "pushable" "$SCRATCH" "sha256" "payload" "$(hostname)"; do
    case "$SENT" in *"$needle"*) LEAK="$LEAK $needle" ;; esac
done
check "and no image name, path, digest or host" "$LEAK" ""
KEYS=$(python3 -c 'import json,sys
keys=set()
for line in open(sys.argv[1]):
    for q in json.loads(line)["queries"]:
        keys |= set(q) | {"package."+k for k in q["package"]}
print(",".join(sorted(keys)))' "$SCRATCH/osv.log")
check "a query is a name, a release and a version" "$KEYS" "package,package.ecosystem,package.name,version"
kill "$OSV_PID" 2>/dev/null

echo
echo "0b. Signed in, a namespace lists its private repositories"
# Against a stand-in for hub.docker.com that hides one repository behind
# a sign-in AND a second page, which anonymous callers are refused.
HPORT=$((OPORT + 1))
python3 scripts/fake-hub.py "$HPORT" > "$SCRATCH/hub.out" 2>&1 &
OSV_PID=$!   # reuses the cleanup slot: the scan's stand-in is gone
for _ in $(seq 60); do grep -q '^ready ' "$SCRATCH/hub.out" 2>/dev/null && break; sleep 0.2; done
HUB="http://127.0.0.1:$HPORT"
ANON=$(RUSTAINER_REGISTRY_AUTH= RUSTAINER_HUB_URL=$HUB "$B" repos tester 2>&1)
check "anonymous sees the public one only" "$ANON" "$(printf 'tester/open\t9\t2026-01-01')"
MINE=$(RUSTAINER_REGISTRY_AUTH=tester:secret RUSTAINER_HUB_URL=$HUB "$B" repos 2>&1)
contains "signed in, the namespace defaults to the user" "$MINE" "tester/open"
contains "and the private one on the next page is there, marked" "$MINE" "$(printf 'tester/hidden\t3\t2026-02-02\tprivate')"
WRONG=$(RUSTAINER_REGISTRY_AUTH=tester:hunter2 RUSTAINER_HUB_URL=$HUB "$B" repos 2>&1)
contains "a refused sign-in says so" "$WRONG" "refused the sign-in for tester"
case "$WRONG" in *hunter2*) bad "and does not repeat the secret" ;; *) ok "and does not repeat the secret" ;; esac
check "with no namespace and no sign-in there is nothing to list" \
    "$(RUSTAINER_REGISTRY_AUTH= "$B" repos >/dev/null 2>&1; echo $?)" "1"
kill "$OSV_PID" 2>/dev/null
refuses "an image that was never pulled cannot be scanned" "not in the local store" \
    "$B" scan nosuchimage:9

echo
echo "1. Refusals before any bytes move"
refuses "an image that is not in the store" "no image" \
    "$B" push nosuchimage:1 --to "$REG/x/y:1"
refuses "a reference that cannot be parsed" "" \
    "$B" push local/pushable:1 --to "$REG/BAD NAME:1"

echo
echo "2. A push uploads every blob the manifest names"
OUT=$(timeout 600 "$B" push local/pushable:1 --to "$REG/team/app:v1" 2>&1)
RC=$?
[ $RC -eq 0 ] && ok "the push succeeded" || bad "the push failed: $(echo "$OUT" | tail -1)"
UPLOADED=$(echo "$OUT" | grep -c '^uploaded ')
# Alpine's one layer, the layer COPY made, and the config.
check "three blobs were uploaded" "$UPLOADED" "3"
contains "and then the manifest" "$OUT" "uploading the manifest"
# Order matters: the registry refuses a manifest naming blobs it lacks.
contains "the tag is reported" "$OUT" "pushed $REG/team/app:v1"

echo
echo "3. The round trip: pull it into a CLEAN store and run it"
# The assertion that matters. The first version of this code pushed an
# image whose manifest omitted the base layers, which satisfied every
# "did it 201?" check and failed only here.
export RUSTAINER_IMAGE_ROOT="$SCRATCH/images2"
mkdir -p "$RUSTAINER_IMAGE_ROOT"
RAN=$(timeout 600 "$B" run --network none "$REG/team/app:v1" 2>&1)
contains "the file we copied in came back" "$RAN" "round-tripped"
contains "and so did the environment" "$RAN" "yes"
check "the base image's own files came back too" \
    "$(timeout 120 "$B" run --network none "$REG/team/app:v1" /bin/sh -c 'test -x /bin/busybox && echo yes' 2>&1 | tail -1)" \
    "yes"
export RUSTAINER_IMAGE_ROOT="$SCRATCH/images"

echo
echo "4. A second push skips the blobs already there"
# Every layer but one is already on the registry for any image built
# FROM something, so a push that re-uploads them takes minutes instead
# of seconds.
OUT2=$(timeout 600 "$B" push local/pushable:1 --to "$REG/team/app:v2" 2>&1)
check "nothing was uploaded the second time" "$(echo "$OUT2" | grep -c '^uploaded ')" "0"
check "all three were reported as already present" \
    "$(echo "$OUT2" | grep -c 'is already there')" "3"
contains "the manifest still goes, because the tag is new" "$OUT2" "uploading the manifest"

echo
echo "5. The registry refuses a manifest naming blobs it does not have"
# Asserted on the test registry rather than on us: it is what makes
# "blobs first, manifest last" a property this test can prove rather
# than a comment.
BOGUS='{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:0000000000000000000000000000000000000000000000000000000000000000","size":1},"layers":[]}'
CODE=$(printf '%s' "$BOGUS" | curl -sS -o /dev/null -w '%{http_code}' -X PUT \
    -H 'Content-Type: application/vnd.oci.image.manifest.v1+json' \
    --data-binary @- "http://$REG/v2/team/app/manifests/bogus" 2>/dev/null)
check "a manifest with a missing blob is rejected" "$CODE" "400"

echo
echo "6. A pulled image can be pushed on, not only a built one"
# Both keep a manifest in the store now; before this stage neither did,
# and push had nothing to work from.
timeout 600 "$B" push "$IMG" --to "$REG/mirror/alpine:3.21" >/dev/null 2>&1 \
    && ok "an image that was pulled can be pushed elsewhere" \
    || bad "pushing a pulled image failed"
export RUSTAINER_IMAGE_ROOT="$SCRATCH/images3"
mkdir -p "$RUSTAINER_IMAGE_ROOT"
check "and it runs when pulled back" \
    "$(timeout 600 "$B" run --network none "$REG/mirror/alpine:3.21" /bin/echo mirrored 2>&1 | tail -1)" \
    "mirrored"
export RUSTAINER_IMAGE_ROOT="$SCRATCH/images"

echo
echo "6b. --platform pulls the other architecture's build"
# Checked by reading the ELF header rather than by running it, so this
# holds on a host with no emulator registered.
case "$(uname -m)" in x86_64) OTHER=arm64 WANT=b7 ;; *) OTHER=amd64 WANT=3e ;; esac
export RUSTAINER_IMAGE_ROOT="$SCRATCH/images4"
mkdir -p "$RUSTAINER_IMAGE_ROOT"
timeout 600 "$B" pull --platform "linux/$OTHER" alpine:3.21 >/dev/null 2>&1 \
    || bad "pulling linux/$OTHER failed"
BB=$(find "$RUSTAINER_IMAGE_ROOT" -type f -path "*/bin/busybox" | head -1)
check "the binary in it is $OTHER" "$(od -An -tx1 -j18 -N1 "$BB" | tr -d ' ')" "$WANT"
refuses "a platform the image was never built for is refused" "no build for linux/sparc" \
    "$B" pull --platform linux/sparc alpine:3.21
# The image pushed in 6 is one manifest with no index to choose from.
refuses "and so is one a single-manifest image is not" "no build for linux/$OTHER" \
    "$B" pull --platform "linux/$OTHER" "$REG/mirror/alpine:3.21"
check "which still pulls as what it is" \
    "$("$B" pull --platform "linux/$(uname -m)" "$REG/mirror/alpine:3.21" >/dev/null 2>&1; echo $?)" "0"

echo
echo "6b2. One name, an image a platform"
# This machine's alpine:3.21, brought into the store that so far holds
# only the other platform's: by archive, so no registry is asked twice.
RUSTAINER_IMAGE_ROOT="$SCRATCH/images" "$B" save alpine:3.21 2>/dev/null | "$B" load >/dev/null 2>&1
contains "this machine's image is listed" "$("$B" images 2>&1)" "alpine_3.21"
contains "and the other platform's, under the same name, beside it" \
    "$("$B" images --platform "linux/$OTHER" 2>&1)" "alpine_3.21"
check "the two are different images" \
    "$([ "$("$B" images | grep alpine_3.21 | awk '{print $2}')" != "$("$B" images --platform "linux/$OTHER" | grep alpine_3.21 | awk '{print $2}')" ] && echo different)" "different"
check "asked for plainly, the name is still this machine's" \
    "$(timeout 60 "$B" run --rm --network none alpine:3.21 uname -m 2>/dev/null | tail -1)" "$(uname -m)"
mkdir -p "$SCRATCH/cross"; echo "copied" > "$SCRATCH/cross/f"
printf 'FROM alpine:3.21\nCOPY f /f\n' > "$SCRATCH/cross/Dockerfile"
timeout 300 "$B" build --network none --platform "linux/$OTHER" -t cross:1 "$SCRATCH/cross" >/dev/null 2>&1
contains "build --platform builds the other platform's image" "$("$B" images --platform "linux/$OTHER" 2>&1)" "cross_1"
check "and leaves this machine's names alone" "$("$B" images 2>&1 | grep -c cross_1)" "0"
CROSSBB=$("$B" save --platform "linux/$OTHER" cross:1 2>/dev/null | tar -xO manifest.json 2>/dev/null | grep -c blobs/sha256)
check "save --platform writes that platform's image" "$CROSSBB" "1"
"$B" save --platform "linux/$OTHER" -o "$SCRATCH/cross.tar" cross:1 >/dev/null 2>&1
"$B" rmi --platform "linux/$OTHER" cross:1 >/dev/null 2>&1
check "rmi --platform removes it" "$("$B" images --platform "linux/$OTHER" 2>&1 | grep -c cross_1)" "0"
"$B" load -i "$SCRATCH/cross.tar" >/dev/null 2>&1
contains "an archive of another platform's image loads as that platform's" \
    "$("$B" images --platform "linux/$OTHER" 2>&1)" "cross_1"
check "and not as this machine's" "$("$B" images 2>&1 | grep -c cross_1)" "0"
# Both platforms in one build, and then one push: a multi-platform
# image, which is an index naming each platform's manifest.
case "$(uname -m)" in x86_64) HOST_WANT=3e ;; *) HOST_WANT=b7 ;; esac
timeout 600 "$B" build --network none --platform linux/amd64,linux/arm64 -t "$REG/multi:1" "$SCRATCH/cross" >/dev/null 2>&1
check "build --platform a,b builds the image for each" \
    "$( ("$B" images; "$B" images --platform "linux/$OTHER") 2>&1 | grep -c 'multi_1')" "2"
PUSHED=$(timeout 300 "$B" push "$REG/multi:1" 2>&1); RC=$?
check "push of a name with two platforms succeeds" "$RC" "0"
contains "and sends both, under one index" "$PUSHED" "pushed $REG/multi:1"
check "the registry holds an index naming two platforms" \
    "$(curl -fsS -H 'Accept: application/vnd.oci.image.index.v1+json' "http://$REG/v2/multi/manifests/1" 2>&1 | grep -o '"architecture"' | wc -l | tr -d ' ')" "2"
export RUSTAINER_IMAGE_ROOT="$SCRATCH/images5"
mkdir -p "$RUSTAINER_IMAGE_ROOT"
timeout 300 "$B" pull "$REG/multi:1" >/dev/null 2>&1
timeout 300 "$B" pull --platform "linux/$OTHER" "$REG/multi:1" >/dev/null 2>&1
elf() { od -An -tx1 -j18 -N1 "$1" 2>/dev/null | tr -d ' '; }
# Each pulled image's own busybox, found through its newest layer set.
MINE=$(find "$RUSTAINER_IMAGE_ROOT" -type f -path "*/bin/busybox" -exec sh -c 'od -An -tx1 -j18 -N1 "$1" | tr -d " "' _ {} \; | sort -u | tr '\n' ' ')
check "pulled back, there is a build for each platform" "$MINE" "$(printf '%s\n%s\n' "$HOST_WANT" "$WANT" | sort | tr '\n' ' ')"
check "and the plain name is this machine's" \
    "$("$B" images 2>&1 | grep -c multi_1) $("$B" images --platform "linux/$OTHER" 2>&1 | grep -c multi_1)" "1 1"
export RUSTAINER_IMAGE_ROOT="$SCRATCH/images4"
timeout 300 "$B" push --platform "linux/$OTHER" "$REG/multi:1" --to "$REG/single:1" >/dev/null 2>&1
check "push --platform sends one platform's image, as a plain manifest" \
    "$(curl -fsS -H 'Accept: application/vnd.oci.image.manifest.v1+json, application/vnd.oci.image.index.v1+json' "http://$REG/v2/single/manifests/1" 2>&1 | grep -c '"layers"')" "1"

# Running another platform's programs needs an emulator the kernel
# knows about, which is the machine's business and not this engine's.
case "$OTHER" in amd64) OTHER_M=x86_64 ;; *) OTHER_M=aarch64 ;; esac
if [ "$(timeout 60 "$B" run --rm --network none --platform "linux/$OTHER" alpine:3.21 uname -m 2>/dev/null | tail -1)" = "$OTHER_M" ]; then
    ok "with an emulator registered, the other platform's image runs"
    printf 'FROM alpine:3.21\nRUN uname -m > /built-on\nCMD ["cat", "/built-on"]\n' > "$SCRATCH/cross/Dockerfile"
    timeout 300 "$B" build --network none --platform "linux/$OTHER" -t cross:2 "$SCRATCH/cross" >/dev/null 2>&1
    check "and a build for it runs its steps as that platform" \
        "$(timeout 60 "$B" run --rm --network none --platform "linux/$OTHER" cross:2 2>/dev/null | tail -1)" "$OTHER_M"
else
    skip "running linux/$OTHER: no emulator registered on this machine"
fi
export RUSTAINER_IMAGE_ROOT="$SCRATCH/images"

echo
echo "6c. A pulled image keeps its files' owners and times"
# Both were once dropped: everything belonged to root and was dated from
# the pull. /etc/shadow is root:shadow (gid 42) in alpine.
META=$(timeout 60 "$B" run --network none alpine:3.21 /bin/stat -c '%u:%g %Y' /etc/shadow 2>/dev/null | tail -1)
# Only where the id exists: a user namespace with one id mapped has no
# gid 42 to give it, and the extractor counts that instead of failing.
if [ "$(awk '{print $3}' /proc/self/uid_map)" = 4294967295 ]; then
    check "/etc/shadow has its group" "${META%% *}" "0:42"
else
    check "/etc/shadow is root's, there being no other id here" "${META%% *}" "0:0"
fi
AGE=$(( $(date +%s) - ${META##* } ))
[ "$AGE" -gt 86400 ] && ok "and the date the image gave it, not today's" \
    || bad "/etc/shadow is dated $AGE seconds ago"

echo
echo "6d. A build cache that travels through a registry"
# What makes a second machine's first build as fast as the first
# machine's second: the steps' layers and the record of which step made
# which, pushed after a build and fetched before one. The second machine
# here is a second, empty image store.
CB="$SCRATCH/cachectx"; mkdir -p "$CB"
echo "context" > "$CB/file.txt"
cat > "$CB/Dockerfile" <<EOF
FROM $REG/mirror/alpine:3.21 AS build
RUN head -c 8 /dev/urandom | od -An -tx1 | tr -d ' \n' > /made-once
FROM $REG/mirror/alpine:3.21
COPY file.txt /file.txt
COPY --from=build /made-once /made-once
RUN cat /made-once /file.txt | wc -c > /size
EOF
OUT=$(timeout 600 "$B" build --network none --cache-to "$REG/team/app:cache" -t cache:1 "$CB" 2>&1); RC=$?
check "a build that pushes its cache succeeds" "$RC" "0"
[ "$RC" -eq 0 ] || echo "$OUT" | tail -4
contains "and says how many steps it wrote" "$OUT" "cache: 3 step(s) written"
MADE=$(timeout 60 "$B" run --network none cache:1 cat /made-once 2>/dev/null | tail -1)

SECOND="$SCRATCH/second"; mkdir -p "$SECOND/images" "$SECOND/state"; chmod 700 "$SECOND/state"
S2() { RUSTAINER_IMAGE_ROOT="$SECOND/images" RUSTAINER_ROOT="$SECOND/state" timeout 600 "$B" "$@"; }
OUT=$(S2 build --network none --cache-from "type=registry,ref=$REG/team/app:cache" -t cache:2 "$CB" 2>&1); RC=$?
check "a build elsewhere, given the cache, succeeds" "$RC" "0"
[ "$RC" -eq 0 ] || echo "$OUT" | tail -4
contains "it learns the steps from the registry" "$OUT" "cache: 3 step(s) known"
contains "and runs none of them" "$OUT" "3 step(s) reused"
check "the image is the first machine's, to the byte a step chose at random" \
    "$(S2 run --network none cache:2 cat /made-once 2>/dev/null | tail -1)" "$MADE"
echo "changed" > "$CB/file.txt"
OUT=$(S2 build --network none --cache-from "$REG/team/app:cache" -t cache:3 "$CB" 2>&1)
# file.txt is copied before the stage copy and the last RUN, so those
# two are done again; the build stage, which never saw it, is not.
contains "a changed input still reuses the stage it did not touch" "$OUT" "1 step(s) reused"
check "and still gives the right answer for what came after" \
    "$(S2 run --network none cache:3 cat /size 2>/dev/null | tail -1 | tr -d ' ')" "24"
OUT=$(S2 build --network none --cache-from "$REG/team/nothing:here" -t cache:4 "$CB" 2>&1); RC=$?
check "a cache that is not there is not an error" "$RC" "0"
contains "it is said, and the build goes on without it" "$OUT" "building without it"
S2 ps -a 2>/dev/null | tail -n +2 | awk '{print $1}' | while read -r c; do S2 rm --force "$c" >/dev/null 2>&1; done
echo "context" > "$CB/file.txt"

echo
echo "7. The push is in the event log"
contains "a push is recorded" "$("$B" events --since 900 --limit 400)" "push"

echo
echo "$PASS passed, $FAIL failed, $SKIP skipped"
[ "$FAIL" -eq 0 ]
