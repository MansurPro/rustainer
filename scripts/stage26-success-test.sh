#!/bin/bash
# Stage 26 success test - Docker Compose itself, driving this engine.
#
#   sudo bash scripts/stage26-success-test.sh
#
# Not this engine's own reading of a Compose file (that is stage 13),
# but Docker's: the `docker compose` plugin, unmodified, with DOCKER_HOST
# pointed at `rustainer serve`. Compose is a demanding client. It finds
# its containers by label, tells services apart by filters, reaches a
# service by a network alias, recreates a container by creating a
# second and renaming it, and decides whether to recreate from the
# networks and mounts a container is listed with. Each of those is an
# assertion below, made the way a person would see it fail: by what
# `docker compose` printed.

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

SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/rustainer-stage26.XXXXXX")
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

# A Compose project is services on a network of their own. Without
# root there is no bridge to put them on, by this engine's own stated
# limit, and that is said here once rather than failed twenty times.
if ! "$B" run --rm "$IMG" true >/dev/null 2>"$SCRATCH/bridge.err"; then
    if grep -q "bridged networking needs" "$SCRATCH/bridge.err"; then
        echo "  SKIP  no bridge network for this user; Compose's default network needs one"
        echo
        echo "0 passed, 0 failed, 1 skipped"
        exit 0
    fi
fi

PORT=$((51000 + ($$ % 9000)))
"$B" serve --addr "127.0.0.1:$PORT" > "$SCRATCH/serve.log" 2>&1 &
SERVE_PID=$!
for _ in $(seq 60); do curl -fsS "http://127.0.0.1:$PORT/_ping" >/dev/null 2>&1 && break; sleep 0.2; done
curl -fsS "http://127.0.0.1:$PORT/_ping" >/dev/null 2>&1 || { echo "the server did not start"; cat "$SCRATCH/serve.log"; exit 2; }
export DOCKER_HOST="tcp://127.0.0.1:$PORT"
# A hard limit on every call: a client waiting on a server that never
# answers is the failure this protocol is most prone to, and it must
# show up as a failed assertion and not as a job that never ends.
D() { timeout -s KILL 60 "$DOCKER" "$@"; }

COMPOSE() { (cd "$SCRATCH/proj" && timeout -s KILL 120 "$DOCKER" compose "$@"); }
# What Compose reports, with runs of spaces made one: versions differ in
# how they line their progress up, and not in what they say.
SAID() { COMPOSE "$@" 2>&1 | tr -s ' '; }
if ! "$DOCKER" compose version >/dev/null 2>&1; then
    echo "  SKIP  this docker CLI has no compose plugin"
    echo
    echo "0 passed, 0 failed, 1 skipped"
    exit 0
fi
echo "$("$DOCKER" compose version 2>/dev/null | cut -c1-60)"

HOSTPORT=$((20000 + ($$ % 9000)))
mkdir -p "$SCRATCH/proj"
write_project() {
    cat > "$SCRATCH/proj/compose.yaml" <<EOF
services:
  web:
    image: $IMG
    command: sh -c "echo web-up; while true; do printf 'HTTP/1.0 200 OK\\\\r\\\\n\\\\r\\\\npage\\\\n' | nc -l -p 80; done"
    environment:
      GREETING: $1
    ports:
      - "$HOSTPORT:80"
    depends_on:
      - db
    labels:
      mine: "yes"
  db:
    image: $IMG
    command: sleep 300
    volumes:
      - data:/data
  built:
    build: .
    command: cat /built
    profiles: ["tools"]
volumes:
  data:
EOF
}
write_project hello
printf 'FROM %s\nRUN echo "built by compose" > /built\n' "$IMG" > "$SCRATCH/proj/Dockerfile"

echo
echo "1. Up"
UP=$(SAID up -d)
check "docker compose up -d brings up a container for each service" "$(COMPOSE ps -q 2>/dev/null | wc -l | tr -d ' ')" "2"
contains "and says it started the service" "$UP" "Container proj-web-1 Started"
check "docker compose ps lists both services, running" \
    "$(COMPOSE ps --format '{{.Service}} {{.State}}' 2>&1 | sort | tr '\n' ' ')" "db running web running "
contains "the engine itself sees them" "$("$B" ps 2>&1)" "proj-web-1"
check "the project's network exists, labelled as Compose's" \
    "$(D network ls --filter label=com.docker.compose.project=proj --format '{{.Name}}' 2>&1)" "proj_default"
check "and so does its volume" \
    "$(D volume ls --filter label=com.docker.compose.project=proj --format '{{.Name}}' 2>&1)" "proj_data"

echo
echo "2. Services, told apart and reaching each other"
contains "docker compose logs shows a service's output" "$(COMPOSE logs web 2>&1)" "web-up"
check "docker compose exec runs in the service asked for, not its neighbour" \
    "$(COMPOSE exec -T web sh -c 'echo "$GREETING"' 2>&1)" "hello"
check "a service is reached by its name from another" \
    "$(COMPOSE exec -T db wget -qO- -T 5 http://web/ 2>&1)" "page"
check "a published port answers on the host" "$(curl -sS -m 5 "http://127.0.0.1:$HOSTPORT/" 2>&1)" "page"
contains "docker compose port names it" "$(COMPOSE port web 80 2>&1)" ":$HOSTPORT"
contains "docker compose top lists each service's processes" "$(COMPOSE top 2>&1)" "sleep 300"
COMPOSE cp compose.yaml web:/tmp/copied.yaml >/dev/null 2>&1
contains "docker compose cp copies into the service asked for" \
    "$(COMPOSE exec -T web cat /tmp/copied.yaml 2>&1)" "GREETING"
COMPOSE pause db >/dev/null 2>&1
contains "docker compose pause pauses a service" "$(COMPOSE ps --format '{{.Service}} {{.State}}' 2>&1)" "db paused"
COMPOSE unpause db >/dev/null 2>&1
contains "and unpause lets it run" "$(COMPOSE ps --format '{{.Service}} {{.State}}' 2>&1)" "db running"
check "a label from the file is on the container" \
    "$(D inspect -f '{{index .Config.Labels "mine"}}' proj-web-1 2>&1)" "yes"

echo
echo "3. Converging on what the file says"
AGAIN=$(SAID up -d)
contains "up again with nothing changed leaves the containers alone" "$AGAIN" "proj-db-1 Running"
check "and recreates none" "$(echo "$AGAIN" | grep -c Recreate)" "0"
COMPOSE up -d --scale db=2 >/dev/null 2>&1
check "--scale adds a second container of the service" \
    "$(COMPOSE ps --format '{{.Name}}' 2>&1 | sort | tr '\n' ' ')" "proj-db-1 proj-db-2 proj-web-1 "
check "both replicas answer to the service's name" \
    "$(COMPOSE exec -T web sh -c 'grep -c "[[:space:]]db$" /etc/hosts' 2>&1)" "2"
check "and a replica asking for its own service finds one" \
    "$(COMPOSE exec -T --index 1 db sh -c 'grep -c "[[:space:]]db$" /etc/hosts' 2>&1)" "2"
COMPOSE up -d >/dev/null 2>&1
check "and up without it takes the extra one away" \
    "$(COMPOSE ps --format '{{.Name}}' 2>&1 | sort | tr '\n' ' ')" "proj-db-1 proj-web-1 "
write_project changed
CHANGED=$(SAID up -d)
contains "a changed service is recreated" "$CHANGED" "proj-web-1 Recreated"
check "under its own name, with the new configuration" \
    "$(COMPOSE exec -T web sh -c 'echo "$GREETING"' 2>&1)" "changed"
contains "and the unchanged one is not" "$CHANGED" "proj-db-1 Running"

echo
echo "4. Building"
# Compose reaches for BuildKit unless told otherwise; this engine's
# builder is the classic one.
BUILT=$(DOCKER_BUILDKIT=0 COMPOSE build built 2>&1)
contains "docker compose build builds the service's image here" "$BUILT" "Successfully tagged"
check "and docker compose run runs it" "$(DOCKER_BUILDKIT=0 COMPOSE run --rm built 2>/dev/null)" "built by compose"
# And the way Compose builds when nothing tells it otherwise: through
# buildx, in BuildKit's protocol.
if "$DOCKER" buildx version >/dev/null 2>&1; then
    printf 'FROM %s\nRUN echo "built through buildkit" > /built\n' "$IMG" > "$SCRATCH/proj/Dockerfile"
    COMPOSE build built >/dev/null 2>&1
    check "docker compose build with nothing set builds here too" "$?" "0"
    check "and what it built is what runs" "$(COMPOSE run --rm built 2>/dev/null)" "built through buildkit"
else
    skip "compose build through BuildKit: this docker CLI has no buildx plugin"
fi

echo
echo "4b. A service on two networks"
# The pattern Compose files are written in: a front network, a back
# one, and a service in the middle that is on both.
mkdir -p "$SCRATCH/tiers"
cat > "$SCRATCH/tiers/compose.yaml" <<EOF
services:
  proxy:
    image: $IMG
    command: sleep 300
    networks: [front]
  app:
    image: $IMG
    command: sh -c "while true; do echo from-app | nc -l -p 80; done"
    networks: [front, back]
  store:
    image: $IMG
    command: sh -c "while true; do echo from-store | nc -l -p 80; done"
    networks: [back]
networks:
  front:
  back:
EOF
TIERS() { (cd "$SCRATCH/tiers" && timeout -s KILL 120 "$DOCKER" compose "$@"); }
TIERS up -d >/dev/null 2>&1
check "docker compose up brings up a service on two networks" \
    "$(TIERS ps --format '{{.Service}} {{.State}}' 2>&1 | sort | tr '\n' ' ')" "app running proxy running store running "
reach() { for _ in 1 2 3 4 5; do R=$(TIERS exec -T "$1" sh -c "nc -w 3 $2 80 </dev/null" 2>/dev/null | head -1); [ -n "$R" ] && break; sleep 0.5; done; echo "$R"; }
check "it is reached from the front" "$(reach proxy app)" "from-app"
check "and reaches the back" "$(reach app store)" "from-store"
check "the front cannot name the back" \
    "$(TIERS exec -T proxy sh -c 'grep -c "[[:space:]]store$" /etc/hosts' 2>&1)" "0"
AGAIN=$(cd "$SCRATCH/tiers" && timeout -s KILL 120 "$DOCKER" compose up -d 2>&1 | tr -s ' ')
check "up again recreates nothing: each network it is on is seen" "$(echo "$AGAIN" | grep -c Recreate)" "0"
TIERS down -t 1 >/dev/null 2>&1
check "docker compose down removes both networks" "$(D network ls --format '{{.Name}}' 2>&1 | grep -c tiers_)" "0"

echo
echo "4c. Waiting for a service to be well"
# depends_on with a condition: Compose starts the second service only
# once the first one's health check has passed, which it learns by
# inspecting it.
mkdir -p "$SCRATCH/well"
cat > "$SCRATCH/well/compose.yaml" <<EOF
services:
  db:
    image: $IMG
    command: sh -c 'sleep 3; touch /ready; sleep 300'
    healthcheck:
      test: ["CMD", "test", "-f", "/ready"]
      interval: 1s
      retries: 30
  web:
    image: $IMG
    command: sleep 300
    depends_on:
      db:
        condition: service_healthy
EOF
WELL() { (cd "$SCRATCH/well" && timeout -s KILL 120 "$DOCKER" compose "$@"); }
WELL_OUT=$(WELL up -d 2>&1); RC=$?
check "docker compose up waits for a service_healthy dependency" "$RC" "0"
contains "and says the dependency is healthy" "$WELL_OUT" "Healthy"
contains "docker compose ps shows the verdict" "$(WELL ps --format '{{.Service}} {{.Status}}' 2>&1 | grep '^db')" "(healthy)"
WELL down -t 1 >/dev/null 2>&1
WELL up -d --wait >/dev/null 2>&1
check "docker compose up --wait returns once everything is running and well" "$?" "0"
WELL down -t 1 >/dev/null 2>&1
WELL create >/dev/null 2>&1
WELL down -t 1 >/dev/null 2>&1
check "docker compose down removes what was created and never started" \
    "$(D ps -a -q --filter label=com.docker.compose.project=well 2>&1 | wc -l | tr -d ' ')" "0"

echo
echo "4d. One service inside another's network, and a volume nobody named"
mkdir -p "$SCRATCH/share"
cat > "$SCRATCH/share/compose.yaml" <<EOF
services:
  main:
    image: $IMG
    command: sh -c 'while :; do echo from-main | nc -l -p 80; done'
    volumes:
      - /cache
  side:
    image: $IMG
    command: sleep 300
    network_mode: "service:main"
EOF
SHARE() { (cd "$SCRATCH/share" && timeout -s KILL 120 "$DOCKER" compose "$@"); }
SHARE up -d >/dev/null 2>&1
check "docker compose up starts a service with network_mode: service:" "$?" "0"
check "which reaches the other on localhost" \
    "$(for _ in 1 2 3 4 5; do R=$(SHARE exec -T side sh -c 'nc -w 3 127.0.0.1 80 </dev/null' 2>/dev/null | head -1); [ -n "$R" ] && break; sleep 0.5; done; echo "$R")" "from-main"
check "a volume given only a destination is there to write to" \
    "$(SHARE exec -T main sh -c 'touch /cache/x && echo written' 2>&1)" "written"
SHARE down -v -t 1 >/dev/null 2>&1
check "and docker compose down -v takes it away" "$(D volume ls -q 2>&1 | grep -c '^[0-9a-f]\{64\}$')" "0"

echo
echo "5. Down"
COMPOSE stop -t 1 >/dev/null 2>&1
check "docker compose stop stops everything" "$(COMPOSE ps -q 2>&1 | wc -l | tr -d ' ')" "0"
DOWN=$(COMPOSE down -v -t 1 2>&1); RC=$?
check "docker compose down -v succeeds" "$RC" "0"
check "no container is left" "$(D ps -a -q 2>&1 | wc -l | tr -d ' ')" "0"
check "nor the network" "$(D network ls --format '{{.Name}}' 2>&1 | grep -c proj_default)" "0"
check "nor the volume" "$(D volume ls --format '{{.Name}}' 2>&1 | grep -c proj_data)" "0"

echo
echo "$PASS passed, $FAIL failed, $SKIP skipped"
[ "$FAIL" -eq 0 ]
