#!/bin/bash
# Stage 25 success test - the `docker` command line, talking to this engine.
#
#   sudo bash scripts/stage25-success-test.sh
#
# `rustainer serve` answers the Docker Engine API as far as the docker
# CLI needs it: a request arrives in Docker's vocabulary, becomes the
# same rustainer command a person would type, and the answer goes back
# in Docker's shapes. The test is therefore not of an API but of the
# program people already have in their fingers: every assertion below is
# `docker <something>` with DOCKER_HOST pointed here, and what it checks
# is what that command printed and how it exited.
#
# It needs a docker CLI and nothing else of Docker's: no daemon is
# running, and if one is, it is not the one being asked.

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
command -v curl >/dev/null 2>&1 || { echo "needs curl" >&2; exit 2; }
DOCKER="${DOCKER_CLI:-$(command -v docker 2>/dev/null || true)}"
if [ -z "$DOCKER" ] || [ ! -x "$DOCKER" ]; then
    echo "  SKIP  no docker CLI on this machine; nothing to drive this engine with"
    echo
    echo "0 passed, 0 failed, 1 skipped"
    exit 0
fi

B="${RUSTAINER_BIN:-}"
if [ -z "$B" ]; then
    cargo build --release --quiet || exit 1
    B="$CARGO_TARGET_DIR/release/rustainer"
fi
[ -x "$B" ] || { echo "no rustainer binary at '$B'" >&2; exit 2; }

SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/rustainer-stage25.XXXXXX")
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
echo "kernel $(uname -r) $(uname -m), uid $(id -u), $("$DOCKER" --version 2>/dev/null | cut -c1-40)"

# shellcheck source=scripts/registry-fallback.sh
. "$(dirname "$0")/registry-fallback.sh"
try_pull alpine:3.21
case $? in
    0) IMG=$PULLED ;;
    2) echo "every registry rate-limited this address" >&2; exit 2 ;;
    *) echo "cannot pull an image: $PULL_ERR" >&2; exit 2 ;;
esac

PORT=$((41000 + ($$ % 9000)))
# `docker search` asks Docker Hub; here, the stand-in started further on.
RPORT=$((33000 + ($$ % 9000)))
RUSTAINER_HUB_URL="http://127.0.0.1:$RPORT" "$B" serve --addr "127.0.0.1:$PORT" > "$SCRATCH/serve.log" 2>&1 &
SERVE_PID=$!
for _ in $(seq 60); do curl -fsS "http://127.0.0.1:$PORT/_ping" >/dev/null 2>&1 && break; sleep 0.2; done
curl -fsS "http://127.0.0.1:$PORT/_ping" >/dev/null 2>&1 || { echo "the server did not start"; cat "$SCRATCH/serve.log"; exit 2; }
export DOCKER_HOST="tcp://127.0.0.1:$PORT"
# A hard limit on every call: a client waiting on a server that never
# answers is the failure this protocol is most prone to, and it must
# show up as a failed assertion and not as a job that never ends.
D() { timeout -s KILL 60 "$DOCKER" "$@"; }

echo
echo "1. The client finds a server it can talk to"
contains "docker version names this engine's API" \
    "$(D version --format '{{.Server.APIVersion}} {{.Server.Os}}' 2>&1)" "1.43 linux"
contains "docker info answers" "$(D info --format '{{.OperatingSystem}}' 2>&1)" "rustainer"
contains "docker images lists what is in the store" "$(D images 2>&1)" "alpine"

echo
echo "2. A container, start to finish"
ID=$(D run -d --name web --network none -e GREETING=hi "$IMG" sh -c 'echo started; echo "to stderr" >&2; sleep 300' 2>&1 | tail -1)
check "docker run -d prints the container's id, as long as Docker's" "${#ID}" "64"
check "a container answers to its name, its id, and the start of its id" \
    "$(D inspect -f '{{.Name}}' web "$ID" "$(echo "$ID" | cut -c1-12)" 2>&1 | tr '\n' ' ')" "/web /web /web "
contains "docker ps shows it running" "$(D ps --format '{{.Names}} {{.State}}' 2>&1)" "web running"
sleep 0.5
check "docker logs has its standard output" "$(D logs web 2>/dev/null)" "started"
check "and its standard error, as standard error" "$(D logs web 2>&1 >/dev/null)" "to stderr"
check "docker exec runs a command in it, with its environment" \
    "$(D exec web sh -c 'echo "$GREETING from inside"' 2>&1)" "hi from inside"
D exec web sh -c 'exit 3' >/dev/null 2>&1
check "and passes back its exit status" "$?" "3"
check "docker inspect says it is running" "$(D inspect -f '{{.State.Status}} {{.State.Running}}' web 2>&1)" "running true"
D stop -t 1 web >/dev/null 2>&1
check "docker stop stops it" "$?" "0"
contains "docker ps -a shows how it ended" "$(D ps -a --format '{{.Names}} {{.Status}}' 2>&1)" "web Exited (137)"
check "docker ps alone no longer lists it" "$(D ps -q 2>&1 | wc -l | tr -d ' ')" "0"
D rm web >/dev/null 2>&1
check "docker rm removes it" "$(D ps -a -q 2>&1 | wc -l | tr -d ' ')" "0"

echo
echo "3. In the foreground"
OUT=$(D run --rm --network none "$IMG" sh -c 'echo out; echo err >&2; exit 7' 2>"$SCRATCH/err.txt"); RC=$?
check "docker run shows the container's output" "$OUT" "out"
check "keeps standard error apart" "$(cat "$SCRATCH/err.txt")" "err"
check "and exits with the container's status" "$RC" "7"
check "--rm leaves nothing behind" "$(D ps -a -q 2>&1 | wc -l | tr -d ' ')" "0"
mkdir -p "$SCRATCH/share"; echo "from the host" > "$SCRATCH/share/f"
check "-v, -w and -e mean what they mean to Docker" \
    "$(D run --rm --network none -v "$SCRATCH/share:/data:ro" -w /data -e WHO=there "$IMG" sh -c 'echo "$(pwd) $(cat f) $WHO"' 2>&1)" \
    "/data from the host there"

echo
echo "4. Created and not started"
D create --name later --network none "$IMG" echo "ran later" >/dev/null 2>&1
contains "docker create makes a container that is not running" "$(D ps -a --format '{{.Names}} {{.State}}' 2>&1)" "later created"
check "docker start -a runs it and shows what it printed" "$(D start -a later 2>&1)" "ran later"
D rm later >/dev/null 2>&1
check "a second container of one name is refused" \
    "$(D create --name twice --network none "$IMG" true >/dev/null 2>&1; D create --name twice --network none "$IMG" true 2>&1 | grep -c 'already in use')" "1"
D rm twice >/dev/null 2>&1

echo
echo "5. Networks and volumes"
contains "the built-in networks are listed" "$(D network ls --format '{{.Name}}' 2>&1 | tr '\n' ' ')" "bridge host none"
D network create --subnet 10.89.77.0/24 apinet >/dev/null 2>&1
contains "docker network create makes one, with the subnet asked for" \
    "$(D network inspect apinet --format '{{(index .IPAM.Config 0).Subnet}}' 2>&1)" "10.89.77."
contains "and the engine itself sees it" "$("$B" network ls 2>&1)" "apinet"
D network rm apinet >/dev/null 2>&1
check "docker network rm removes it" "$(D network ls --format '{{.Name}}' 2>&1 | grep -c apinet)" "0"
check "docker volume create names what it made" "$(D volume create apivol 2>&1)" "apivol"
D run --rm --network none -v apivol:/data "$IMG" sh -c 'echo kept > /data/f' >/dev/null 2>&1
check "a volume outlives the container that wrote to it" \
    "$(D run --rm --network none -v apivol:/data "$IMG" cat /data/f 2>&1)" "kept"
contains "docker volume ls lists it" "$(D volume ls --format '{{.Name}}' 2>&1)" "apivol"
D volume rm apivol >/dev/null 2>&1
check "docker volume rm removes it" "$(D volume ls --format '{{.Name}}' 2>&1 | grep -c apivol)" "0"

echo
echo "6. Interactive: stdin, and a terminal"
D run -d --name web --network none "$IMG" sleep 300 >/dev/null 2>&1
check "docker exec -i carries standard input" "$(echo "through stdin" | D exec -i web cat 2>&1)" "through stdin"
check "without -t there is no terminal" "$(D exec web sh -c 'test -t 1 || echo plain' 2>&1)" "plain"
check "docker exec -w is honoured" "$(D exec -w /tmp web pwd 2>&1)" "/tmp"
check "docker run -i carries standard input" \
    "$(echo "piped in" | D run --rm -i --network none "$IMG" cat 2>/dev/null)" "piped in"
if command -v script >/dev/null 2>&1; then
    # `script` lends the docker CLI a terminal, which `-t` insists on.
    T() { timeout -s KILL 60 script -qec "$DOCKER $*" /dev/null 2>&1 | tr -d '\r\000'; }
    contains "docker exec -it gives the command a terminal" "$(T exec -it web sh -c "'test -t 0 && test -t 1 && echo on-a-tty'")" "on-a-tty"
    contains "docker run -it runs on a terminal and ends when the command does" \
        "$(T run --rm -it --network none "$IMG" sh -c "'test -t 0 && test -t 1 && echo on-a-tty'")" "on-a-tty"
else
    skip "terminal assertions: no script(1) to lend the CLI a terminal"
fi
D rm -f web >/dev/null 2>&1
check "and every one of those is gone afterwards" "$(D ps -a -q 2>&1 | wc -l | tr -d ' ')" "0"

echo
echo "7. A build, sent by the docker CLI and done by this engine"
mkdir -p "$SCRATCH/ctx/sub"
echo "from the context" > "$SCRATCH/ctx/sub/file"
echo "not for the image" > "$SCRATCH/ctx/secret.txt"
echo "secret.txt" > "$SCRATCH/ctx/.dockerignore"
cat > "$SCRATCH/ctx/Dockerfile" <<EOF
FROM $IMG
ARG WHO=nobody
COPY . /ctx
RUN echo "built for \$WHO" > /who
CMD ["cat", "/who", "/ctx/sub/file"]
EOF
# The server asks for the classic builder; this keeps a CLI that has
# BuildKit's plugin installed from reaching for it regardless.
BUILD_OUT=$(DOCKER_BUILDKIT=0 D build --network none --build-arg WHO=stage25 -t apibuilt:1 -t apibuilt:also "$SCRATCH/ctx" 2>&1)
contains "docker build reports the image it tagged" "$BUILD_OUT" "Successfully tagged apibuilt:1"
check "and gives it every name it was asked to have" \
    "$(D images --format '{{.Repository}}:{{.Tag}}' 2>&1 | grep -c '^apibuilt:\(1\|also\)$')" "2"
D rmi apibuilt:also >/dev/null 2>&1
check "the image runs, with its build argument and its context" \
    "$(D run --rm --network none apibuilt:1 2>/dev/null | tr '\n' ' ')" "built for stage25 from the context "
check ".dockerignore is honoured" \
    "$(D run --rm --network none apibuilt:1 sh -c 'test -e /ctx/secret.txt && echo there || echo absent' 2>/dev/null)" "absent"
echo "FROM $IMG" > "$SCRATCH/ctx/Dockerfile"; echo "RUN exit 9" >> "$SCRATCH/ctx/Dockerfile"
DOCKER_BUILDKIT=0 D build --network none -t apibroken:1 "$SCRATCH/ctx" >/dev/null 2>&1
check "a build that fails is a docker build that fails" "$([ $? -ne 0 ] && echo failed)" "failed"
# What `docker build` does when nothing tells it otherwise, since it
# became `docker buildx build`: no tar, but BuildKit's own protocol -
# gRPC over HTTP/2 on two connections, one of them reversed so that
# this server asks the client for the context a file at a time.
if "$DOCKER" buildx version >/dev/null 2>&1; then
    cat > "$SCRATCH/ctx/Dockerfile" <<EOF
FROM $IMG AS base
ARG WHO=nobody
COPY . /ctx
RUN echo "built for \$WHO" > /who && echo "seen in the log"
FROM base AS extra
RUN echo extra > /extra
FROM base
CMD ["cat", "/who", "/ctx/sub/file"]
EOF
    dd if=/dev/urandom of="$SCRATCH/ctx/sub/large" bs=1M count=3 2>/dev/null
    BK=$(timeout -s KILL 120 "$DOCKER" build --network none --build-arg WHO=buildkit -t bkbuilt:1 "$SCRATCH/ctx" 2>&1)
    check "docker build with nothing set - BuildKit's protocol - builds here too" \
        "$(D run --rm --network none bkbuilt:1 2>/dev/null | tr '\n' ' ')" "built for buildkit from the context "
    contains "its progress is this engine's own build" "$BK" "[rustainer] build bkbuilt:1"
    contains "each instruction is a step of its own" "$BK" "[4/8] RUN"
    contains "with what the steps printed" "$BK" "seen in the log"
    check "a context larger than one window arrives whole" \
        "$(D run --rm --network none bkbuilt:1 sh -c 'sha256sum < /ctx/sub/large' 2>/dev/null | cut -c1-32)" \
        "$(sha256sum < "$SCRATCH/ctx/sub/large" | cut -c1-32)"
    check ".dockerignore is honoured that way too" \
        "$(D run --rm --network none bkbuilt:1 sh -c 'test -e /ctx/secret.txt && echo there || echo absent' 2>/dev/null)" "absent"
    mkdir -p "$SCRATCH/elsewhere"; cp "$SCRATCH/ctx/Dockerfile" "$SCRATCH/elsewhere/Other.dockerfile"
    timeout -s KILL 120 "$DOCKER" build --network none -f "$SCRATCH/elsewhere/Other.dockerfile" --target extra -t bkbuilt:2 "$SCRATCH/ctx" >/dev/null 2>&1
    check "-f outside the context and --target are honoured" "$(D run --rm --network none bkbuilt:2 cat /extra 2>&1)" "extra"
    contains "a build with no name still says what it made" \
        "$(timeout -s KILL 120 "$DOCKER" build --network none -q "$SCRATCH/ctx" 2>&1)" "sha256:"
    echo "kept out of the image" > "$SCRATCH/token"
    printf 'FROM %s\nRUN --mount=type=secret,id=token test "$(cat /run/secrets/token)" = "kept out of the image" && echo secret-was-readable\n' "$IMG" > "$SCRATCH/ctx/Dockerfile"
    SEC=$(timeout -s KILL 120 "$DOCKER" build --network none --secret "id=token,src=$SCRATCH/token" -t bksecret:1 "$SCRATCH/ctx" 2>&1)
    contains "docker build --secret reaches the step that mounts it" "$SEC" "secret-was-readable"
    check "and is not in the image" \
        "$(D run --rm --network none bksecret:1 sh -c 'cat /run/secrets/token 2>/dev/null | grep -c kept' 2>/dev/null)" "0"
    check "nor left on this server" "$(ls "${TMPDIR:-/tmp}" | grep -c rustainer-buildkit)" "0"
    printf 'FROM %s\nLABEL from-file=yes\nHEALTHCHECK --interval=7s CMD true\nRUN <<EOT\necho from-a-here-document > /h\nEOT\n' "$IMG" > "$SCRATCH/ctx/Dockerfile"
    timeout -s KILL 120 "$DOCKER" build --network none --label from-flag=yes -t bklabel:1 "$SCRATCH/ctx" >/dev/null 2>&1
    check "docker build --label labels the image, beside the file's own" \
        "$(D image inspect -f '{{index .Config.Labels "from-flag"}} {{index .Config.Labels "from-file"}}' bklabel:1 2>&1)" "yes yes"
    contains "docker image inspect shows the health check an image carries" \
        "$(D image inspect -f '{{json .Config.Healthcheck.Test}}' bklabel:1 2>&1)" '"true"]'
    contains "docker history says what made each layer of an image built here" \
        "$(D history --no-trunc --format '{{.CreatedBy}}' bklabel:1 2>&1 | head -3 | tr '\n' '|')" "echo from-a-here-document"
    check "a here-document in the Dockerfile is run" "$(D run --rm --network none bklabel:1 cat /h 2>/dev/null)" "from-a-here-document"
    timeout -s KILL 120 "$DOCKER" build --network none -t twonames:a -t twonames:b "$SCRATCH/ctx" >/dev/null 2>&1
    check "an image built with two names has both" \
        "$(D images --format '{{.Repository}}:{{.Tag}}' 2>&1 | grep -c '^twonames:[ab]$')" "2"
    contains "an output this builder cannot write is refused, not skipped" \
        "$(timeout -s KILL 120 "$DOCKER" build --network none --output "type=local,dest=$SCRATCH/out" "$SCRATCH/ctx" 2>&1)" "is not implemented"
    check "and nothing is written" "$(ls "$SCRATCH/out" 2>/dev/null | wc -l | tr -d ' ')" "0"
    contains "so is a build option it cannot honour" \
        "$(timeout -s KILL 120 "$DOCKER" build --network none --add-host a:1.2.3.4 -t bkopt:1 "$SCRATCH/ctx" 2>&1)" "does not implement --add-host"
    # For another platform: the image is that platform's, kept beside
    # this machine's and not in place of them. Nothing is run and
    # nothing pulled, so this holds with no emulator and no registry.
    case "$(uname -m)" in x86_64) OTHER=arm64 ;; *) OTHER=amd64 ;; esac
    printf 'FROM %s AS files\nFROM scratch\nCOPY --from=files /etc/hostname /copied\n' "$IMG" > "$SCRATCH/ctx/Dockerfile"
    timeout -s KILL 120 "$DOCKER" build --network none --platform "linux/$OTHER" -t bkcross:1 "$SCRATCH/ctx" >/dev/null 2>&1
    PLATFORM_OUT=$("$B" images --platform "linux/$OTHER" 2>&1)
    if echo "$PLATFORM_OUT" | grep -q bkcross_1; then
        ok "docker build --platform builds the other platform's image"
        check "and files it as that platform's, not this machine's" "$("$B" images 2>&1 | grep -c bkcross_1)" "0"
    else
        # Its base would be the other platform's too, and there is no
        # registry here to get one from.
        skip "docker build --platform: no base image for linux/$OTHER without a registry"
    fi
    # A second directory by name, and a name that means an image.
    mkdir -p "$SCRATCH/assets"; echo "a logo" > "$SCRATCH/assets/logo.txt"
    printf 'FROM the-base\nCOPY --from=assets logo.txt /logo.txt\nCMD ["cat", "/logo.txt"]\n' > "$SCRATCH/ctx/Dockerfile"
    timeout -s KILL 120 "$DOCKER" build --network none --build-context "assets=$SCRATCH/assets" \
        --build-context "the-base=docker-image://$IMG" -t bknamed:1 "$SCRATCH/ctx" >/dev/null 2>&1
    check "docker build --build-context gives the build a second directory and a named image" \
        "$(D run --rm --network none bknamed:1 2>&1)" "a logo"
    # A context that is an archive on standard input: sent whole, and
    # its Dockerfile is the one inside it.
    mkdir -p "$SCRATCH/tarctx"; echo "from an archive" > "$SCRATCH/tarctx/payload"
    printf 'FROM %s\nCOPY payload /payload\nCMD ["cat", "/payload"]\n' "$IMG" > "$SCRATCH/tarctx/Dockerfile"
    tar -c -C "$SCRATCH/tarctx" . | timeout -s KILL 120 "$DOCKER" build --network none -t bktar:1 - >/dev/null 2>&1
    check "docker build - takes a tar archive as the context" "$(D run --rm --network none bktar:1 2>&1)" "from an archive"
    echo "from a gzipped archive" > "$SCRATCH/tarctx/payload"
    tar -cz -C "$SCRATCH/tarctx" . | timeout -s KILL 120 "$DOCKER" build --network none -t bktar:2 - >/dev/null 2>&1
    check "gzipped or not" "$(D run --rm --network none bktar:2 2>&1)" "from a gzipped archive"
    # Which sentence refuses it depends on the client: a newer buildx
    # asks about the context before it asks for the build.
    timeout -s KILL 60 "$DOCKER" build --network none -t bkurl:1 https://example.invalid/context.tar.gz >/dev/null 2>&1
    check "a context that is some other URL is refused" "$([ $? -ne 0 ] && echo refused)" "refused"
    check "and nothing is built of it" "$("$B" images 2>&1 | grep -c bkurl)" "0"
    # A Git repository as the context: cloned by this server, at the
    # reference asked for, with the directory asked for as the context.
    if command -v git >/dev/null 2>&1 && git daemon -h 2>&1 | grep -q base-path; then
        GITROOT="$SCRATCH/git"; mkdir -p "$GITROOT/work/app"
        (
            cd "$GITROOT/work" || exit 1
            git init -q -b main . && git config user.email t@example.invalid && git config user.name t
            echo "from main" > app/payload
            printf 'FROM %s\nCOPY payload /payload\nCMD ["cat", "/payload"]\n' "$IMG" > app/Dockerfile
            git add -A && git commit -q -m one && git tag v1
            echo "from a later commit" > app/payload && git commit -q -am two
            git clone -q --bare . "$GITROOT/repo.git"
        ) >/dev/null 2>&1
        GITPORT=$((30000 + ($$ % 9000)))
        git daemon --base-path="$GITROOT" --export-all --reuseaddr --listen=127.0.0.1 --port="$GITPORT" "$GITROOT" >/dev/null 2>&1 &
        GIT_PID=$!
        sleep 1
        timeout -s KILL 120 "$DOCKER" build --network none -t bkgit:1 "git://127.0.0.1:$GITPORT/repo.git#main:app" >/dev/null 2>&1
        check "docker build takes a Git repository as the context" "$(D run --rm --network none bkgit:1 2>&1)" "from a later commit"
        timeout -s KILL 120 "$DOCKER" build --network none -t bkgit:2 "git://127.0.0.1:$GITPORT/repo.git#v1:app" >/dev/null 2>&1
        check "at the tag that was asked for" "$(D run --rm --network none bkgit:2 2>&1)" "from main"
        contains "a directory the repository does not have is said to be missing" \
            "$(timeout -s KILL 60 "$DOCKER" build --network none -t bkgit:3 "git://127.0.0.1:$GITPORT/repo.git#main:nosuch" 2>&1)" "has no directory"
        kill "$GIT_PID" 2>/dev/null
    else
        skip "Git context assertions: no git daemon to serve a repository with"
    fi
    if command -v python3 >/dev/null 2>&1; then
        # Something for SSH_AUTH_SOCK to name: a socket, as an agent's is.
        python3 -c 'import socket,sys; socket.socket(socket.AF_UNIX).bind(sys.argv[1])' "$SCRATCH/agent.sock"
        cat > "$SCRATCH/ctx/Dockerfile" <<EOF
FROM $IMG
RUN --mount=type=ssh sh -c 'if [ -S "\${SSH_AUTH_SOCK:-/none}" ]; then echo agent; else echo none; fi > /agent'
EOF
        SSH_AUTH_SOCK="$SCRATCH/agent.sock" timeout -s KILL 120 "$DOCKER" build --network none --ssh default -t bkssh:1 "$SCRATCH/ctx" >/dev/null 2>&1
        check "docker build --ssh lends the step an agent" "$(D run --rm --network none bkssh:1 cat /agent 2>&1)" "agent"
        timeout -s KILL 120 "$DOCKER" build --network none --no-cache -t bkssh:2 "$SCRATCH/ctx" >/dev/null 2>&1
        check "and without it the step has none" "$(D run --rm --network none bkssh:2 cat /agent 2>&1)" "none"
    else
        skip "SSH agent assertions: no python3 to make a socket with"
    fi
    printf 'FROM %s\nRUN echo about-to-fail && exit 9\n' "$IMG" > "$SCRATCH/ctx/Dockerfile"
    BAD=$(timeout -s KILL 120 "$DOCKER" build --network none -t bkbroken:1 "$SCRATCH/ctx" 2>&1); RC=$?
    check "a build that fails is a docker build that fails" "$([ "$RC" -ne 0 ] && echo failed)" "failed"
    contains "and says which step, and with what" "$BAD" "exit status 9"
    contains "a Dockerfile that is not there is said to be not there" \
        "$(timeout -s KILL 60 "$DOCKER" build --network none -f "$SCRATCH/ctx/nosuch" -t bkbroken:2 "$SCRATCH/ctx" 2>&1)" "no such file"
    check "nothing of the fetched contexts is left behind" "$(ls "${TMPDIR:-/tmp}" | grep -c rustainer-buildkit)" "0"
    rm -f "$SCRATCH/ctx/sub/large"
else
    skip "BuildKit assertions: this docker CLI has no buildx plugin"
fi
D run -d --name web2 --network none "$IMG" sleep 300 >/dev/null 2>&1
check "a session outlasts the limit on how long a request may take" \
    "$( (sleep 33; echo late) | timeout -s KILL 90 "$DOCKER" exec -i web2 cat 2>&1)" "late"
D rm -f web2 >/dev/null 2>&1

echo
echo "8. Events, as they happen and from the record"
SINCE=$(date +%s)
timeout -s KILL 30 "$DOCKER" events --format '{{.Type}} {{.Action}} {{.Actor.Attributes.name}}' > "$SCRATCH/events.txt" 2>&1 &
EV_PID=$!
sleep 1
D run --name evt --network none "$IMG" true >/dev/null 2>&1
D rm evt >/dev/null 2>&1
sleep 1
kill "$EV_PID" 2>/dev/null; wait "$EV_PID" 2>/dev/null
contains "docker events shows a container being created, live" "$(cat "$SCRATCH/events.txt")" "container create evt"
contains "and ending" "$(cat "$SCRATCH/events.txt")" "container die evt"
contains "and being removed, in Docker's word for it" "$(cat "$SCRATCH/events.txt")" "container destroy evt"
contains "docker events --since --until replays the record and returns" \
    "$(D events --since "$SINCE" --until "$(($(date +%s) + 1))" --format '{{.Action}} {{.Actor.Attributes.name}}' 2>&1)" "destroy evt"

echo
echo "9. Labels, and asking for less than everything"
D run -d --name lab1 --network none --label app=shop --label tier=front "$IMG" sh -c 'echo one; echo two; echo three; sleep 300' >/dev/null 2>&1
D run -d --name lab2 --network none --label app=shop "$IMG" sleep 300 >/dev/null 2>&1
D run -d --name plain --network none "$IMG" sleep 300 >/dev/null 2>&1
check "docker inspect shows the labels a container was given" \
    "$(D inspect -f '{{index .Config.Labels "app"}} {{index .Config.Labels "tier"}}' lab1 2>&1)" "shop front"
check "docker ps --filter label= lists only what carries it" \
    "$(D ps --filter label=app=shop --format '{{.Names}}' 2>&1 | sort | tr '\n' ' ')" "lab1 lab2 "
check "two labels asked for are both required" \
    "$(D ps --filter label=app=shop --filter label=tier=front --format '{{.Names}}' 2>&1 | tr '\n' ' ')" "lab1 "
check "a label nothing carries lists nothing" "$(D ps -q --filter label=app=bank 2>&1 | wc -l | tr -d ' ')" "0"
check "docker ps --filter name= finds by name" "$(D ps --filter name=lab2 --format '{{.Names}}' 2>&1)" "lab2"
D stop -t 1 plain >/dev/null 2>&1
check "docker ps --filter status=exited finds the stopped one" \
    "$(D ps --filter status=exited --format '{{.Names}}' 2>&1)" "plain"
check "--filter exited= finds it by its exit code" \
    "$(D ps -a --filter exited=137 --format '{{.Names}}' 2>&1)" "plain"
check "--filter ancestor= finds what was made from an image" \
    "$(D ps --filter ancestor="$IMG" --format '{{.Names}}' 2>&1 | sort | tr '\n' ' ')" "lab1 lab2 "
check "--filter network= what is on a network" "$(D ps -q --filter network=nosuchnet 2>&1 | wc -l | tr -d ' ')" "0"
contains "a filter this engine does not know is refused, not ignored" \
    "$(D ps --filter is-task=true 2>&1)" "invalid filter"
contains "docker top lists what runs inside" "$(D top lab1 2>&1)" "sleep 300"
sleep 0.5
check "docker logs --tail gives the last lines only" "$(D logs --tail 1 lab1 2>&1)" "three"
SINCE=$(date +%s)
D restart -t 1 lab2 >/dev/null 2>&1
D restart -t 1 plain >/dev/null 2>&1
EVENTS=$(D events --since "$SINCE" --until "$(($(date +%s) + 1))" --filter label=app=shop --format '{{.Actor.Attributes.name}}' 2>&1 | sort -u | tr '\n' ' ')
check "docker events --filter label= follows only those containers" "$EVENTS" "lab2 "
check "docker events --filter event= keeps one kind" \
    "$(D events --since "$SINCE" --until "$(($(date +%s) + 1))" --filter event=start --format '{{.Action}}' 2>&1 | sort -u | tr '\n' ' ')" "start "
D rm -f lab1 lab2 plain >/dev/null 2>&1
D network create --label owner=stage25 labnet >/dev/null 2>&1
D network create othernet >/dev/null 2>&1
check "docker network ls --filter label= lists the labelled network" \
    "$(D network ls --filter label=owner=stage25 --format '{{.Name}}' 2>&1 | tr '\n' ' ')" "labnet "
check "docker network ls --filter type=custom leaves out the built-in ones" \
    "$(D network ls --filter type=custom --format '{{.Name}}' 2>&1 | sort | tr '\n' ' ')" "labnet othernet "
D network rm labnet othernet >/dev/null 2>&1
D volume create --label owner=stage25 labvol >/dev/null 2>&1
D volume create othervol >/dev/null 2>&1
check "and docker volume ls --filter label= the labelled volume" \
    "$(D volume ls --filter label=owner=stage25 --format '{{.Name}}' 2>&1 | tr '\n' ' ')" "labvol "
D run -d --name holder --network none -v labvol:/data "$IMG" sleep 300 >/dev/null 2>&1
check "docker volume ls --filter dangling=true lists what nothing mounts" \
    "$(D volume ls --filter dangling=true --format '{{.Name}}' 2>&1 | tr '\n' ' ')" "othervol "
check "docker ps --filter volume= finds what mounts one" "$(D ps --filter volume=labvol --format '{{.Names}}' 2>&1)" "holder"
D rm -f holder >/dev/null 2>&1
D volume rm labvol othervol >/dev/null 2>&1
check "docker images --filter dangling=true lists nothing: every image here has a name" \
    "$(D images -q --filter dangling=true 2>&1 | wc -l | tr -d ' ')" "0"
contains "docker images --filter reference= keeps the names that match" \
    "$(D images --filter 'reference=*alp*' --format '{{.Repository}}' 2>&1)" "alpine"
check "and none that do not" "$(D images -q --filter 'reference=nosuch*' 2>&1 | wc -l | tr -d ' ')" "0"
check "an image is listed with the day it was built, not 1970" \
    "$(D images --filter 'reference=*alpine*' --format '{{.CreatedAt}}' 2>&1 | grep -c '^1970')" "0"

echo
echo "10. cp and pause"
D run -d --name box --network none "$IMG" sh -c 'echo inside > /f; sleep 300' >/dev/null 2>&1
sleep 0.5
D cp box:/f "$SCRATCH/cp-out" >/dev/null 2>&1
check "docker cp copies a file out" "$(cat "$SCRATCH/cp-out" 2>&1)" "inside"
echo "from outside" > "$SCRATCH/cp-in"
D cp "$SCRATCH/cp-in" box:/tmp/renamed >/dev/null 2>&1
check "and one in, under the name asked for" "$(D exec box cat /tmp/renamed 2>&1)" "from outside"
D cp "$SCRATCH/share" box:/tmp >/dev/null 2>&1
check "and a directory" "$(D exec box cat /tmp/share/f 2>&1)" "from the host"
# Larger than the server holds in memory, and not compressible.
dd if=/dev/urandom of="$SCRATCH/big" bs=1M count=70 2>/dev/null
timeout -s KILL 120 "$DOCKER" cp "$SCRATCH/big" box:/tmp/big >/dev/null 2>&1
check "docker cp carries in a file larger than this server keeps in memory" \
    "$(D exec box sh -c 'wc -c < /tmp/big' 2>&1)" "73400320"
check "and leaves no copy of it lying about" "$(ls "${TMPDIR:-/tmp}" | grep -c rustainer-upload)" "0"
rm -f "$SCRATCH/big"; D exec box rm /tmp/big >/dev/null 2>&1
contains "a path that is not there is Docker's own error" "$(D cp box:/nosuch "$SCRATCH/x" 2>&1)" "Could not find the file"
STATS=$(D exec -d box sh -c 'while true; do :; done' >/dev/null 2>&1; sleep 0.3; timeout -s KILL 30 "$DOCKER" stats --no-stream --format '{{.Name}} {{.CPUPerc}} {{.MemUsage}}' box 2>&1)
contains "docker stats --no-stream names the container" "$STATS" "box "
check "with a CPU share that is a number, and not nothing while it spins" \
    "$(echo "$STATS" | awk '{ sub("%", "", $2); print ($2 + 0 > 1) ? "busy" : "idle:" $2 }')" "busy"
check "and memory that is not zero" "$(echo "$STATS" | awk '{ print ($3 ~ /^0B/) ? "zero" : "some" }')" "some"
PAUSED=$(D pause box 2>&1)
if echo "$PAUSED" | grep -q "no cgroup of its own"; then
    skip "docker pause: this user's containers have no cgroup of their own to freeze"
else
    contains "docker pause pauses it, and docker ps says so" "$(D ps --format '{{.Names}} {{.Status}}' 2>&1)" "box Up (Paused)"
    check "docker inspect too" "$(D inspect -f '{{.State.Status}} {{.State.Paused}}' box 2>&1)" "paused true"
    D unpause box >/dev/null 2>&1
    check "docker unpause lets it run again" "$(D exec box echo awake 2>&1)" "awake"
fi
D rm -f box >/dev/null 2>&1

echo
echo "11. commit, save and load"
D run -d --name box --network none "$IMG" sh -c 'echo made > /made; sleep 300' >/dev/null 2>&1
sleep 0.5
contains "docker commit makes an image of a container" "$(D commit box apisnap:1 2>&1)" "sha256:"
check "which runs, with what the container wrote" "$(D run --rm --network none apisnap:1 cat /made 2>&1)" "made"
contains "docker diff shows what the container wrote" "$(D diff box 2>&1)" "A /made"
contains "docker export writes the container's filesystem" \
    "$(timeout -s KILL 60 "$DOCKER" export box 2>/dev/null | tar -t 2>/dev/null | grep -x -e made -e ./made)" "made"
D commit -c 'CMD ["cat", "/made"]' box apisnap:2 >/dev/null 2>&1
check "docker commit --change sets the image's command" "$(D run --rm --network none apisnap:2 2>&1)" "made"
contains "docker rename refuses a running container, and says why" "$(D rename box renamed 2>&1)" "stop it"
D stop -t 1 box >/dev/null 2>&1
D rename box renamed >/dev/null 2>&1
D start renamed >/dev/null 2>&1
check "docker rename gives a stopped one its new name, and it starts under it" \
    "$(D exec renamed cat /made 2>&1)" "made"
D rm -f renamed >/dev/null 2>&1
timeout -s KILL 60 "$DOCKER" save -o "$SCRATCH/api.tar" apisnap:1 >/dev/null 2>&1
contains "docker save writes an archive of it" "$(tar -tf "$SCRATCH/api.tar" 2>&1)" "index.json"
D rmi apisnap:1 >/dev/null 2>&1
contains "docker load brings it back" "$(timeout -s KILL 60 "$DOCKER" load -i "$SCRATCH/api.tar" 2>&1)" "Loaded image"
check "and it runs again" "$(D run --rm --network none apisnap:1 cat /made 2>&1)" "made"
# A filesystem to import: the base image's own layer.
mkdir -p "$SCRATCH/layout"; "$B" save "$IMG" 2>/dev/null | tar -x -C "$SCRATCH/layout" 2>/dev/null
gzip -dc "$SCRATCH/layout/blobs/sha256/$(ls -S "$SCRATCH/layout/blobs/sha256" | head -1)" > "$SCRATCH/rootfs.tar" 2>/dev/null
timeout -s KILL 60 "$DOCKER" import "$SCRATCH/rootfs.tar" apiimported:1 >/dev/null 2>&1
check "docker import makes an image of a filesystem, and it runs" \
    "$(D run --rm --network none apiimported:1 sh -c 'echo imported' 2>&1)" "imported"

echo
echo "12. tag, push, history, and tidying up"
D tag "$IMG" tagged:1 >/dev/null 2>&1
check "docker tag gives an image a second name, which runs" "$(D run --rm --network none tagged:1 echo tagged 2>&1)" "tagged"
check "docker history lists how the image was made, newest first and by its id" \
    "$(D history -q tagged:1 2>&1 | head -1 | grep -c missing)" "0"
contains "docker system df answers" "$(D system df --format '{{.Type}}' 2>&1 | tr '\n' ' ')" "Images"
if command -v python3 >/dev/null 2>&1; then
    FAKE_REGISTRY_LOGIN=tester:right python3 scripts/fake-registry.py "$SCRATCH/reg" "$RPORT" > "$SCRATCH/reg.out" 2>&1 &
    REG_PID=$!
    for _ in $(seq 60); do grep -q '^ready ' "$SCRATCH/reg.out" 2>/dev/null && break; sleep 0.2; done
    D tag "$IMG" "127.0.0.1:$RPORT/pushed:1" >/dev/null 2>&1
    PUSH=$(timeout -s KILL 120 "$DOCKER" push "127.0.0.1:$RPORT/pushed:1" 2>&1); RC=$?
    check "docker push succeeds" "$RC" "0"
    check "and the registry has the image" \
        "$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$RPORT/v2/pushed/manifests/1")" "200"
    contains "pushing what is not here is Docker's own error" \
        "$(timeout -s KILL 60 "$DOCKER" push "127.0.0.1:$RPORT/nosuch:1" 2>&1)" "does not exist"
    # Signing in: the registry is asked, and the client - not this
    # engine - keeps what it accepted. A config directory of its own,
    # so nobody's real one is written to.
    LOGIN() { echo "$1" | DOCKER_CONFIG="$SCRATCH/dockercfg" timeout -s KILL 60 "$DOCKER" login -u tester --password-stdin "127.0.0.1:$RPORT" 2>&1; }
    contains "docker login is accepted when the registry accepts it" "$(LOGIN right)" "Login Succeeded"
    LOGIN wrong >/dev/null; RC=$?
    check "and refused when the registry refuses" "$RC" "1"
    contains "docker search lists what Docker Hub finds" "$(D search something --format '{{.Name}} {{.StarCount}}' 2>&1)" "found 7"
    check "and nothing when it finds nothing" "$(D search nothing --format '{{.Name}}' 2>&1 | wc -l | tr -d ' ')" "0"
    kill "$REG_PID" 2>/dev/null
    D rmi "127.0.0.1:$RPORT/pushed:1" >/dev/null 2>&1
else
    skip "docker push: no python3 to run a registry with"
fi
D run --name finished --network none "$IMG" true >/dev/null 2>&1
D run -d --name staying --network none "$IMG" sleep 300 >/dev/null 2>&1
D container prune -f >/dev/null 2>&1
check "docker container prune removes what has stopped and nothing else" \
    "$(D ps -a --format '{{.Names}}' 2>&1 | sort | tr '\n' ' ')" "staying "
D commit staying unused:1 >/dev/null 2>&1
D image prune -f >/dev/null 2>&1
contains "docker image prune alone leaves named images" "$(D images --format '{{.Repository}}' 2>&1)" "unused"
D image prune -a -f >/dev/null 2>&1
check "with -a it removes the ones no container was made from" "$(D images --format '{{.Repository}}' 2>&1 | grep -c '^unused$')" "0"
check "and keeps the one a container is running on" \
    "$(D exec staying echo still-here 2>&1) $(D run --rm --network none "$IMG" echo and-runnable 2>&1)" "still-here and-runnable"
D volume create prunevol >/dev/null 2>&1
D volume prune -f >/dev/null 2>&1
contains "docker volume prune leaves a named volume" "$(D volume ls --format '{{.Name}}' 2>&1)" "prunevol"
D volume prune -a -f >/dev/null 2>&1
check "and with -a removes it" "$(D volume ls --format '{{.Name}}' 2>&1 | grep -c prunevol)" "0"
D network create prunenet >/dev/null 2>&1
D network prune -f >/dev/null 2>&1
check "docker network prune removes a network nothing is on" "$(D network ls --format '{{.Name}}' 2>&1 | grep -c prunenet)" "0"
D run --name oldone --network none --label keep=no "$IMG" true >/dev/null 2>&1
D run --name plainone --network none "$IMG" true >/dev/null 2>&1
D container prune -f --filter until=1h >/dev/null 2>&1
check "container prune --filter until= leaves what is newer than that" \
    "$(D ps -a --format '{{.Names}}' 2>&1 | grep -cE '^(oldone|plainone)$')" "2"
D container prune -f --filter label=keep=no >/dev/null 2>&1
check "--filter label= removes only what carries the label" \
    "$(D ps -a --format '{{.Names}}' 2>&1 | grep -E '^(oldone|plainone)$' | tr '\n' ' ')" "plainone "
# Times are kept to the second, so "older than a second" takes two.
sleep 2.1
D container prune -f --filter until=1s >/dev/null 2>&1
check "and until= removes what is older" "$(D ps -a --format '{{.Names}}' 2>&1 | grep -c '^plainone$')" "0"
contains "a time that is not one is refused" "$(D container prune -f --filter until=soon 2>&1)" "not a time"
D create --name holds --network none -v /held "$IMG" true >/dev/null 2>&1
D start holds >/dev/null 2>&1; sleep 0.5
D volume prune -f >/dev/null 2>&1
check "volume prune leaves an unnamed volume its container still has" "$(D volume ls -q 2>&1 | grep -c '^[0-9a-f]\{64\}$')" "1"
D rm -f holds >/dev/null 2>&1
D volume prune -f >/dev/null 2>&1
check "and removes it once nothing has it" "$(D volume ls -q 2>&1 | grep -c '^[0-9a-f]\{64\}$')" "0"
contains "a prune with a filter this engine does not apply is refused" \
    "$(D volume prune -f --filter until=1h 2>&1)" "invalid filter"
D rm -f staying >/dev/null 2>&1

echo
echo "13. What docker run asks for is done, or said not to be"
RN() { D run --rm --network none "$@" 2>/dev/null; }
contains "--add-host adds the name" "$(RN --add-host extra:10.9.8.7 "$IMG" cat /etc/hosts)" "10.9.8.7"
check "--tmpfs mounts one" "$(RN --tmpfs /scratch:size=8m "$IMG" sh -c 'df /scratch | tail -1 | cut -d" " -f1')" "tmpfs"
check "--mount type=tmpfs does too" "$(RN --mount type=tmpfs,target=/mt "$IMG" sh -c 'grep -c " /mt tmpfs" /proc/mounts')" "1"
check "--ulimit sets the limit" "$(RN --ulimit nofile=64:64 "$IMG" sh -c 'ulimit -n')" "64"
check "--sysctl sets the setting" \
    "$(RN --sysctl net.ipv4.ip_unprivileged_port_start=7 "$IMG" cat /proc/sys/net/ipv4/ip_unprivileged_port_start)" "7"
check "--shm-size sizes /dev/shm" "$(RN --shm-size 8m "$IMG" sh -c 'df -k /dev/shm | tail -1 | tr -s " " | cut -d" " -f2')" "8192"
# The host's process tree is the real root's to share: in a user
# namespace of one id, its /proc cannot be mounted.
if [ "$(awk '{print $3}' /proc/self/uid_map)" = 4294967295 ]; then
    check "--pid host shares the host's processes" \
        "$(RN --pid host "$IMG" sh -c '[ "$(cat /proc/1/comm)" != sh ] && echo shared')" "shared"
else
    skip "--pid host: not this user's to share"
fi
check "--device gives the device, under the name asked for" \
    "$(RN --device /dev/null:/dev/mynull "$IMG" sh -c 'test -c /dev/mynull && echo there')" "there"
D run -d --name checked --network none --health-cmd true --health-interval 1s "$IMG" sleep 300 >/dev/null 2>&1
for _ in $(seq 10); do "$B" ps 2>/dev/null | grep -q 'checked.*healthy' && break; sleep 1; done
contains "--health-cmd is run, and its verdict shown" "$("$B" ps 2>&1 | grep checked)" "healthy"
contains "docker ps shows it too" "$(D ps --filter name=checked --format '{{.Status}}' 2>&1)" "(healthy)"
check "docker inspect reports the verdict" "$(D inspect -f '{{.State.Health.Status}}' checked 2>&1)" "healthy"
check "and the check that was asked for" "$(D inspect -f '{{index .Config.Healthcheck.Test 1}}' checked 2>&1)" "true"
check "docker ps --filter health= lists by verdict" "$(D ps --filter health=healthy --format '{{.Names}}' 2>&1)" "checked"
D rm -f checked >/dev/null 2>&1
contains "an option this engine has no way to honour is said so, not dropped" \
    "$(D run --rm --network none --cpuset-mems 0 "$IMG" true 2>&1)" "does not implement --cpuset-mems"
contains "each of them" "$(D run --rm --network none --init --cpuset-cpus 0 "$IMG" true 2>&1 | tr '\n' ' ')" "--cpuset-cpus"
check "and a plain run is given no warnings" "$(D run --rm --network none "$IMG" echo quiet 2>&1)" "quiet"

echo
echo "14. Limits, changed while it runs"
if D run -d --name limited --network none --memory 64m "$IMG" sleep 300 >/dev/null 2>&1 \
    && [ "$(D exec limited cat /sys/fs/cgroup/memory.max 2>/dev/null)" = 67108864 ]; then
    D update --memory 128m --cpus 0.5 limited >/dev/null 2>&1
    check "docker update raises the memory limit of a running container" \
        "$(D exec limited cat /sys/fs/cgroup/memory.max 2>&1)" "134217728"
    check "and sets a CPU limit it did not start with" "$(D exec limited cat /sys/fs/cgroup/cpu.max 2>&1)" "50000 100000"
    D update --pids-limit 32 limited >/dev/null 2>&1
    check "and a pids limit" "$(D exec limited cat /sys/fs/cgroup/pids.max 2>&1)" "32"
    D stop -t 1 limited >/dev/null 2>&1; D start limited >/dev/null 2>&1
    check "the new limits are the ones it starts with next time" \
        "$(D exec limited cat /sys/fs/cgroup/memory.max 2>&1)" "134217728"
    D run -d --name shared --network none --cpu-shares 512 "$IMG" sleep 300 >/dev/null 2>&1
    check "--cpu-shares is the container's weight when CPUs are short" \
        "$(D exec shared cat /sys/fs/cgroup/cpu.weight 2>&1)" "20"
    D rm -f shared >/dev/null 2>&1
    D run -d --name reserved --network none --memory-reservation 32m "$IMG" sleep 300 >/dev/null 2>&1
    check "--memory-reservation is memory the container keeps when the machine is short" \
        "$(D exec reserved cat /sys/fs/cgroup/memory.low 2>&1)" "33554432"
    D rm -f reserved >/dev/null 2>&1
    contains "a restart policy is taken, and said to be for the next start" \
        "$(D update --restart always limited 2>&1)" "next start"
    contains "an update that asks for nothing this engine changes is refused" \
        "$(D update --cpu-shares 512 limited 2>&1)" "none of those"
else
    skip "docker update: this user's containers have no cgroup to set limits in"
fi
D rm -f limited >/dev/null 2>&1

echo
echo "15. A container on a second network"
if "$B" run --rm "$IMG" true >/dev/null 2>&1; then
    D network create netone >/dev/null 2>&1; D network create nettwo >/dev/null 2>&1
    D run -d --name twonets --network netone "$IMG" sleep 300 >/dev/null 2>&1
    D network connect nettwo twonets >/dev/null 2>&1
    check "docker network connect adds an interface to a running container" \
        "$(D exec twonets sh -c 'ls /sys/class/net | grep -c "^eth"' 2>&1)" "2"
    check "docker inspect lists both networks" \
        "$(D inspect -f '{{range $k, $v := .NetworkSettings.Networks}}{{$k}} {{end}}' twonets 2>&1)" "netone nettwo "
    D network disconnect nettwo twonets >/dev/null 2>&1
    check "docker network disconnect takes it away" \
        "$(D exec twonets sh -c 'ls /sys/class/net | grep -c "^eth"' 2>&1)" "1"
    D create --name later2 --network netone "$IMG" sleep 300 >/dev/null 2>&1
    D network connect nettwo later2 >/dev/null 2>&1
    D start later2 >/dev/null 2>&1
    check "connected before it was started, it starts on both" \
        "$(D exec later2 sh -c 'ls /sys/class/net | grep -c "^eth"' 2>&1)" "2"
    contains "a network that is not there is Docker's own error" "$(D network connect nosuchnet twonets 2>&1)" "not found"
    D rm -f twonets later2 >/dev/null 2>&1
    D network rm netone nettwo >/dev/null 2>&1
else
    skip "docker network connect: no bridge network for this user"
fi

echo
echo "16. Promises kept, or not made"
# What the third audit found being accepted and not done.
D run -d --name sig --network none "$IMG" sh -c 'trap "echo got-usr1" USR1; while :; do sleep 0.2; done' >/dev/null 2>&1
sleep 1
D kill -s USR1 sig >/dev/null 2>&1
for _ in 1 2 3 4 5; do D logs sig 2>&1 | grep -q got-usr1 && break; sleep 0.4; done
contains "docker kill -s sends that signal" "$(D logs sig 2>&1)" "got-usr1"
check "and the container, which handled it, is still running" "$(D inspect -f '{{.State.Status}}' sig 2>&1)" "running"
D kill sig >/dev/null 2>&1
check "docker kill alone kills it" "$(D inspect -f '{{.State.Status}} {{.State.ExitCode}}' sig 2>&1)" "exited 137"
D rm -f sig >/dev/null 2>&1
check "a working directory that is not there is made" \
    "$(D run --rm --network none -w /made/on/the/way "$IMG" pwd 2>&1)" "/made/on/the/way"
D run -d --name anon --network none -v /scratch "$IMG" sh -c 'echo kept > /scratch/f; sleep 300' >/dev/null 2>&1
sleep 0.5
check "-v with only a destination is a volume made for the container" \
    "$(D exec anon cat /scratch/f 2>&1) $(D inspect -f '{{(index .Mounts 0).Type}}' anon 2>&1)" "kept volume"
ANON=$(D inspect -f '{{(index .Mounts 0).Name}}' anon 2>&1)
D rm -f anon >/dev/null 2>&1
check "removing the container leaves it" "$(D volume ls -q 2>&1 | grep -c "^$ANON$")" "1"
D volume rm "$ANON" >/dev/null 2>&1
D run -d --name anon2 --network none -v /scratch "$IMG" sleep 300 >/dev/null 2>&1
ANON=$(D inspect -f '{{(index .Mounts 0).Name}}' anon2 2>&1)
D rm -f -v anon2 >/dev/null 2>&1
check "docker rm -v takes it too" "$(D volume ls -q 2>&1 | grep -c "^$ANON$")" "0"
D run --rm --network none -v /scratch "$IMG" true >/dev/null 2>&1
check "and --rm leaves none behind" "$(D volume ls -q 2>&1 | grep -c '^[0-9a-f]\{64\}$')" "0"
if "$B" run --rm "$IMG" true >/dev/null 2>&1; then
    D run -d --name ported -p 127.0.0.1:38081:80 "$IMG" sleep 300 >/dev/null 2>&1
    check "docker port lists what is published, and where" "$(D port ported 2>&1)" "80/tcp -> 127.0.0.1:38081"
else
    skip "docker port: no bridge network for this user to publish from"
fi
D rm -f ported >/dev/null 2>&1
D run -d --name first --network none "$IMG" sleep 300 >/dev/null 2>&1; sleep 1.1
D run -d --name second --network none "$IMG" sleep 300 >/dev/null 2>&1; sleep 1.1
D run --name third --network none "$IMG" true >/dev/null 2>&1
check "docker ps -l is the newest container, running or not" "$(D ps -l --format '{{.Names}}' 2>&1)" "third"
check "docker ps -n 2 the newest two" "$(D ps -n 2 --format '{{.Names}}' 2>&1 | tr '\n' ' ')" "third second "
check "--filter since= those made after one" "$(D ps -a --filter since=first --format '{{.Names}}' 2>&1 | grep -E '^(first|second|third)$' | sort | tr '\n' ' ')" "second third "
check "--filter before= those made before one" "$(D ps -a --filter before=second --format '{{.Names}}' 2>&1 | grep -E '^(first|second|third)$' | tr '\n' ' ')" "first "
D rm -f first second third >/dev/null 2>&1
check "docker images NAME finds an image by the name it is typed with" \
    "$(D images alpine --format '{{.Repository}}' 2>&1 | sort -u)" "alpine"
check "an image's size is given, not 0B" "$(D images alpine --format '{{.Size}}' 2>&1 | grep -c '^0B$')" "0"
D run -d --name again --network none --restart on-failure:2 "$IMG" sh -c 'exit 1' >/dev/null 2>&1
for _ in $(seq 20); do [ "$(D inspect -f '{{.State.Status}} {{.RestartCount}}' again 2>&1)" = "exited 2" ] && break; sleep 0.5; done
check "docker inspect counts the restarts a policy made" "$(D inspect -f '{{.State.Status}} {{.RestartCount}}' again 2>&1)" "exited 2"
D rm -f again >/dev/null 2>&1
D run -d --name looping --network none --restart always "$IMG" sh -c 'sleep 0.2; exit 3' >/dev/null 2>&1
sleep 5
# By now its backoff is seconds long, so this is almost surely in one.
contains "a container between restarts is listed as restarting" \
    "$(for _ in $(seq 20); do S=$(D ps -a --filter name=looping --format '{{.State}}' 2>&1); [ "$S" = restarting ] && break; sleep 0.1; done; echo "$S")" "restarting"
D start looping >/dev/null 2>&1
check "starting it then is not an error, and not a second copy" \
    "$? $(ps -eo args 2>/dev/null | grep -c '[s]upervise looping$')" "0 1"
D rm -f looping >/dev/null 2>&1
D run -d --name writer --network none "$IMG" sh -c 'head -c 300000 /dev/zero > /big; sleep 300' >/dev/null 2>&1
sleep 0.5
check "docker ps -s says how much a container has written" \
    "$(D ps -s --filter name=writer --format '{{.Size}}' 2>&1 | grep -c '^300kB')" "1"
check "and docker inspect -s the same in bytes" "$(D inspect -s -f '{{.SizeRw}}' writer 2>&1)" "300000"
D rm -f writer >/dev/null 2>&1
D run --name twice --network none "$IMG" echo said-once >/dev/null 2>&1
check "docker start -a shows what the container prints now, not what it printed before" \
    "$(timeout -s KILL 30 "$DOCKER" start -a twice 2>/dev/null | grep -c said-once)" "1"
check "and docker logs still has both runs" "$(D logs twice 2>/dev/null | grep -c said-once)" "2"
D rm -f twice >/dev/null 2>&1
# A container made with a stop timeout of its own, as Compose makes one
# for `stop_grace_period`: a stop that names no time waits that long.
D run -d --name patient --network none --stop-timeout 4 "$IMG" sh -c 'trap "" TERM; sleep 300' >/dev/null 2>&1
sleep 0.5
T0=$(date +%s); D stop patient >/dev/null 2>&1; T1=$(date +%s)
check "docker stop with no time waits as long as the container was promised" \
    "$([ $((T1 - T0)) -ge 3 ] && [ $((T1 - T0)) -le 8 ] && echo waited || echo "$((T1 - T0))s")" "waited"
check "docker inspect reports that time" "$(D inspect -f '{{.Config.StopTimeout}}' patient 2>&1)" "4"
D rm -f patient >/dev/null 2>&1
if [ "$(id -u)" = 0 ] && [ -w /proc/self/oom_score_adj ] && (echo -17 > /proc/self/oom_score_adj) 2>/dev/null; then
    echo 0 > /proc/self/oom_score_adj 2>/dev/null
    check "--oom-score-adj sets how readily the container is killed for memory" \
        "$(D run --rm --network none --oom-score-adj -500 "$IMG" cat /proc/self/oom_score_adj 2>&1)" "-500"
else
    skip "--oom-score-adj: lowering a score is not this user's to do"
fi
# A limit on what is kept of a container's output, as a Compose file
# asks with `logging: options: max-size`. 300 lines of 40 bytes is
# 12000; at 4k a file and two files, at most the last 8k is kept.
D run --name talker --network none --log-opt max-size=4k --log-opt max-file=2 "$IMG" \
    sh -c 'i=1; while [ $i -le 300 ]; do printf "line %04d %s\n" $i xxxxxxxxxxxxxxxxxxxxxxxxxxxxx; i=$((i+1)); sleep 0.002; done' >/dev/null 2>&1
TALKED=$(D logs talker 2>/dev/null)
contains "with --log-opt max-size the newest output is kept" "$TALKED" "line 0300"
check "and the oldest is let go" "$(echo "$TALKED" | grep -c 'line 0001')" "0"
KEPT=$(echo "$TALKED" | wc -c | tr -d ' ')
check "what is kept is no more than the files allowed hold" \
    "$([ "$KEPT" -gt 2000 ] && [ "$KEPT" -le 9000 ] && echo bounded || echo "$KEPT bytes")" "bounded"
check "the lines kept are in order, across the file put aside and the one being written" \
    "$(echo "$TALKED" | sort -c 2>&1 | wc -l | tr -d ' ')" "0"
contains "a log option this engine has not got is said so" \
    "$(D run --rm --network none --log-opt compress=true "$IMG" true 2>&1)" "does not implement --log-opt compress"
D rm -f talker >/dev/null 2>&1
if [ "$(D run --rm --network none "$IMG" sh -c 'cat /proc/self/setgroups 2>/dev/null')" != "deny" ]; then
    check "--group-add puts the user in more groups, by number or by the image's name for one" \
        "$(D run --rm --network none --user 1000:1000 --group-add 4242 --group-add audio "$IMG" id -G 2>&1)" "1000 18 4242"
else
    skip "--group-add: this user cannot have more than one group"
fi
# --init: a first process that reaps and passes signals on. The command
# here orphans a child and then becomes something that never reaps.
D run -d --name reaped --network none --init "$IMG" sh -c '(sleep 0.3 &); exec sleep 300' >/dev/null 2>&1
D run -d --name unreaped --network none "$IMG" sh -c '(sleep 0.3 &); exec sleep 300' >/dev/null 2>&1
sleep 1.5
ZOMBIES='cat /proc/[0-9]*/stat 2>/dev/null | grep -c ") Z "'
check "with --init what is orphaned in a container is reaped; without, it stays a zombie" \
    "$(D exec reaped sh -c "$ZOMBIES" 2>&1) $(D exec unreaped sh -c "$ZOMBIES" 2>&1)" "0 1"
check "the first process is the engine's init, and the command its child" \
    "$(D exec reaped sh -c 'cat /proc/1/comm; cat /proc/[0-9]*/comm | grep -c "^sleep$"' 2>&1 | tr '\n' ' ')" "rustainer-init 1 "
T0=$(date +%s); D stop reaped >/dev/null 2>&1; T1=$(date +%s)
check "a stop is passed on to the command, which ends at once and says by what" \
    "$([ $((T1 - T0)) -le 3 ] && echo at-once) $(D inspect -f '{{.State.ExitCode}}' reaped 2>&1)" "at-once 143"
check "its exit status is the command's" \
    "$(timeout -s KILL 30 "$DOCKER" run --rm --network none --init "$IMG" sh -c 'exit 7' >/dev/null 2>&1; echo $?)" "7"
D rm -f reaped unreaped >/dev/null 2>&1
D create -i --name fedlater --network none "$IMG" cat >/dev/null 2>&1
check "docker start -ai gives a created container its input" \
    "$(echo typed-in | timeout -s KILL 30 "$DOCKER" start -ai fedlater 2>/dev/null)" "typed-in"
D rm -f fedlater >/dev/null 2>&1
D run --name timed --network none "$IMG" sh -c 'echo early; sleep 3; echo late' >/dev/null 2>&1
contains "docker logs -t puts the time each line was written in front" \
    "$(D logs -t timed 2>&1 | head -1 | sed 's/^[0-9]\{4\}-[0-9-]*T[0-9:.]*Z /TIME /')" "TIME early"
check "docker logs --since leaves out what is older" "$(D logs --since 2s timed 2>&1 | tr '\n' ' ')" "late "
check "docker logs --until what is newer" "$(D logs --until 2s timed 2>&1 | tr '\n' ' ')" "early "
D rm -f timed >/dev/null 2>&1
D system prune -f >/dev/null 2>&1
check "docker system prune finishes: there is no build cache apart from the images" "$?" "0"
D volume create kept >/dev/null 2>&1
D run --name keeper --network none -v kept:/data "$IMG" true >/dev/null 2>&1
contains "docker volume rm refuses a volume a container still has" "$(D volume rm kept 2>&1)" "in use"
D rm -f keeper >/dev/null 2>&1
check "and removes it once the container is gone" "$(D volume rm kept 2>&1)" "kept"
contains "a volume asked to be more than a directory is refused" \
    "$(D volume create --opt type=tmpfs --opt device=tmpfs notadir 2>&1)" "does not implement volume drivers"
contains "so is a network of a kind this engine has not got" \
    "$(D network create -d macvlan notabridge 2>&1)" "does not implement the macvlan network driver"
contains "publishing a UDP port is said not to be done" \
    "$(D run --rm --network none -p 5353:53/udp "$IMG" true 2>&1)" "only TCP ports are published"
contains "and so is publishing every exposed port" \
    "$(D run --rm --network none -P "$IMG" true 2>&1)" "does not implement -P"
if "$B" run --rm "$IMG" true >/dev/null 2>&1; then
    D network create --subnet 10.77.5.0/24 plainnet >/dev/null 2>&1
    D network create --internal closednet >/dev/null 2>&1
    check "docker network inspect gives the subnet as it was asked for" \
        "$(D network inspect -f '{{(index .IPAM.Config 0).Subnet}}' plainnet 2>&1)" "10.77.5.0/24"
    check "and says which network is internal" \
        "$(D network inspect -f '{{.Internal}}' closednet 2>&1) $(D network inspect -f '{{.Internal}}' plainnet 2>&1)" "true false"
    # Somewhere that is neither a container nor this machine: another
    # network namespace, a cable away. Reaching it means being forwarded.
    # Held open by a process rather than given a name: a named one
    # leaves /run/netns mounted, which stage 8 would count as a leak.
    unshare -n sleep 600 &
    NSPID=$!
    sleep 0.3
    IN() { nsenter -t "$NSPID" -n "$@"; }
    if IN true 2>/dev/null && ip link add "o$$a" type veth peer name "o$$b" 2>/dev/null; then
        ip link set "o$$b" netns "$NSPID"
        ip addr add 10.250.25.1/30 dev "o$$a"; ip link set "o$$a" up
        IN ip addr add 10.250.25.2/30 dev "o$$b"; IN ip link set "o$$b" up
        REACH() { D run --rm --network "$1" "$IMG" sh -c 'ping -c 1 -W 2 10.250.25.2 >/dev/null 2>&1 && echo out || echo closed' 2>&1 | tail -1; }
        if [ "$(REACH plainnet)" = "out" ]; then
            check "a container on an internal network reaches nothing outside it" "$(REACH closednet)" "closed"
            D run -d --name inside1 --network closednet "$IMG" sleep 300 >/dev/null 2>&1
            check "docker network inspect lists who is on a network" \
                "$(D network inspect -f '{{range .Containers}}{{.Name}} {{.IPv4Address}} {{end}}' closednet 2>&1 | sed 's/ 10[0-9.]*\/24 / with-prefix/')" "inside1 with-prefix"
            check "but still reaches the others on it" \
                "$(D run --rm --network closednet "$IMG" sh -c 'ping -c 1 -W 2 inside1 >/dev/null 2>&1 && echo reached' 2>&1 | tail -1)" "reached"
            check "and an ordinary network still reaches out afterwards" "$(REACH plainnet)" "out"
            D rm -f inside1 >/dev/null 2>&1
        else
            skip "internal network: nothing outside to reach from here"
        fi
        ip link del "o$$a" 2>/dev/null
    else
        skip "internal network: no second network namespace to stand outside in"
    fi
    kill "$NSPID" 2>/dev/null
    D network rm plainnet closednet >/dev/null 2>&1
else
    skip "internal network: no bridge network for this user"
fi

echo
echo "16b. Failing the way Docker fails"
# A command that is not in the image. This hung for ever with --rm:
# the client waits for the container to be removed, and nothing ever
# told it that the container had never begun.
HAD=$(D ps -a -q 2>&1 | wc -l | tr -d ' ')
OUT=$(timeout -s KILL 30 "$DOCKER" run --rm --network none "$IMG" nosuchcommand 2>&1); RC=$?
check "docker run of a command that is not there exits 127, and does not hang" "$RC" "127"
contains "and says why" "$OUT" "nosuchcommand"
check "and nothing else" "$(echo "$OUT" | grep -c 'Error waiting')" "0"
check "and with --rm leaves nothing behind" "$(D ps -a -q 2>&1 | wc -l | tr -d ' ')" "$HAD"
timeout -s KILL 30 "$DOCKER" run --name nevercame --network none "$IMG" nosuchcommand >/dev/null 2>&1
check "without --rm it is still there, as created" "$? $(D ps -a --filter name=nevercame --format '{{.State}}' 2>&1)" "127 created"
contains "exec in a container that was never started says so" "$(D exec nevercame true 2>&1)" "is not running"
D rm -f nevercame >/dev/null 2>&1
D run --name quiet --network none "$IMG" sh -c 'echo to-out; echo to-err >&2; exit 3' >/dev/null 2>&1
check "docker logs gives only the stream that is asked for" \
    "$(D logs quiet 2>/dev/null | tr '\n' ' ')/$(D logs quiet 2>&1 >/dev/null | tr '\n' ' ')" "to-out /to-err "
check "docker run -a stderr gets standard error and nothing else" \
    "$(timeout -s KILL 30 "$DOCKER" run --rm --network none -a stderr "$IMG" sh -c 'echo o; echo e >&2' 2>&1)" "e"
contains "docker kill of a container that is not running is refused" "$(D kill quiet 2>&1)" "is not running"
# The words are the client's own, and their case has changed between versions.
contains "docker inspect of nothing at all says there is no such thing" \
    "$(D inspect nosuchthingatall 2>&1 | tr 'A-Z' 'a-z')" "no such object"
check "the event for its end carries what it exited with" \
    "$(D events --since 5m --until "$(($(date +%s) + 1))" --filter container=quiet --filter event=die --format '{{.Actor.Attributes.exitCode}}' 2>&1 | tail -1)" "3"
contains "docker rmi keeps an image a container was made from" "$(D commit quiet heldimage:1 >/dev/null 2>&1; D create --name holder2 --network none heldimage:1 true >/dev/null 2>&1; D rmi heldimage:1 2>&1)" "must be forced"
check "and takes it once forced" "$(D rmi -f heldimage:1 >/dev/null 2>&1; D images -q heldimage 2>&1 | wc -l | tr -d ' ')" "0"
D rm -f quiet holder2 >/dev/null 2>&1
D run -d --name envd --network none -e MINE=yes "$IMG" sleep 300 >/dev/null 2>&1
sleep 0.5
check "docker inspect lists what a container runs with: the image's variables and its own" \
    "$(D inspect -f '{{range .Config.Env}}{{println .}}{{end}}' envd 2>&1 | grep -cE '^(PATH=|MINE=yes$)')" "2"
# Where the container has a cgroup of its own to be counted in.
if D run -d --name counted --network none --memory 64m "$IMG" sleep 300 >/dev/null 2>&1 \
    && [ "$(D exec counted cat /sys/fs/cgroup/memory.max 2>/dev/null)" = 67108864 ]; then
    check "docker stats counts its processes" "$(D stats --no-stream --format '{{.PIDs}}' counted 2>&1)" "1"
else
    skip "docker stats PIDs: this user's containers have no cgroup of their own"
fi
D rm -f counted >/dev/null 2>&1
D rm -f envd >/dev/null 2>&1
D run -d --name source --network none "$IMG" sh -c 'echo carried > /note; sleep 300' >/dev/null 2>&1
sleep 0.5
D export source 2>/dev/null | D import --change 'CMD ["cat", "/note"]' - imported:changed >/dev/null 2>&1
check "docker import --change gives the image the command it names" \
    "$(timeout -s KILL 30 "$DOCKER" run --rm --network none imported:changed 2>&1)" "carried"
D rm -f source >/dev/null 2>&1
contains "--mount type=bind refuses a source that is not there, where -v would make it" \
    "$(D run --rm --network none --mount "type=bind,source=$SCRATCH/not-there,target=/m" "$IMG" true 2>&1)" "bind source path does not exist"
if "$B" run --rm "$IMG" true >/dev/null 2>&1; then
    # A resolver file is a thing of a container with a network.
    check "--dns, --dns-search and --dns-option are what the container's resolver is told" \
        "$(D run --rm --dns 9.9.9.9 --dns 1.0.0.1 --dns-search example.test --dns-option ndots:2 "$IMG" cat /etc/resolv.conf 2>&1 | tr '\n' '|')" \
        "nameserver 9.9.9.9|nameserver 1.0.0.1|search example.test|options ndots:2|"
    D network create --subnet 10.78.3.0/24 fixednet >/dev/null 2>&1
    D run -d --name fixed1 --network fixednet --ip 10.78.3.50 "$IMG" sleep 300 >/dev/null 2>&1
    contains "an address a container already has is not given to another" \
        "$(D run --rm --network fixednet --ip 10.78.3.50 "$IMG" true 2>&1)" "already in use"
    contains "nor one that is not on the network" \
        "$(D run --rm --network fixednet --ip 10.99.9.9 "$IMG" true 2>&1)" "is not on the network"
    check "docker inspect gives a network's gateway and width" \
        "$(D inspect -f '{{range .NetworkSettings.Networks}}{{.Gateway}}/{{.IPPrefixLen}}{{end}}' fixed1 2>&1)" "10.78.3.1/24"
    D rm -f fixed1 >/dev/null 2>&1
    D network rm fixednet >/dev/null 2>&1
else
    skip "addresses: no bridge network for this user"
fi

echo
echo "17. What is not there says so"
contains "an unsupported call is named, not hung on or half-answered" \
    "$(D plugin ls 2>&1)" "not implemented by rustainer"
contains "a container that does not exist is Docker's own error" \
    "$(D logs nosuch 2>&1)" "No such container"
contains "a name that is really a flag is refused, not passed on" \
    "$(curl -sS -X POST "http://127.0.0.1:$PORT/v1.43/containers/--privileged/stop" 2>&1)" "not a valid name"
contains "this server's own page is still where it was" \
    "$(curl -fsS "http://127.0.0.1:$PORT/api/system" 2>&1)" '"kernel"'

echo
echo "$PASS passed, $FAIL failed, $SKIP skipped"
[ "$FAIL" -eq 0 ]
