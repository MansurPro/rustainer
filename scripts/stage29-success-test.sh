#!/bin/bash
# Stage 29 success test - swarm mode, for a swarm of one.
#
#   sudo bash scripts/stage29-success-test.sh
#
# `docker swarm`, `docker service` and `docker stack`, from the real
# docker CLI, with this machine as the whole cluster: one node, a
# manager, and services whose replicas are this engine's containers.
#
# What is checked is what those commands promise: that a service has
# the replicas it was asked for, that scaling adds and removes them,
# that an update replaces every task with one of the new
# specification, that a service's name reaches its tasks, and that
# removing a service or leaving the swarm leaves nothing running.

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

SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/rustainer-stage29.XXXXXX")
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
        echo "  SKIP  no bridge network for this user; a service's tasks need one"
        echo
        echo "0 passed, 0 failed, 1 skipped"
        exit 0
    fi
fi

PORT=$((42000 + ($$ % 9000)))
"$B" serve --addr "127.0.0.1:$PORT" > "$SCRATCH/serve.log" 2>&1 &
SERVE_PID=$!
for _ in $(seq 60); do curl -fsS "http://127.0.0.1:$PORT/_ping" >/dev/null 2>&1 && break; sleep 0.2; done
curl -fsS "http://127.0.0.1:$PORT/_ping" >/dev/null 2>&1 || { echo "the server did not start"; cat "$SCRATCH/serve.log"; exit 2; }
export DOCKER_HOST="tcp://127.0.0.1:$PORT"
# A hard limit on every call: a client waiting on a server that never
# answers is the failure this protocol is most prone to, and it must
# show up as a failed assertion and not as a job that never ends.
D() { timeout -s KILL 60 "$DOCKER" "$@"; }


S() { timeout -s KILL 120 "$DOCKER" "$@"; }
# How many different tasks answer the published port, over some tries.
answering() {
    for _ in $(seq "${1:-12}"); do curl -sS -m 5 "http://127.0.0.1:$HOSTPORT/" 2>/dev/null; done \
        | awk '/^from-web/ { print $2 }' | sort -u | wc -l | tr -d ' '
}
HOSTPORT=$((21000 + ($$ % 9000)))

echo
echo "1. A swarm of one"
contains "before there is a swarm, service commands say there is none" "$(S service ls 2>&1)" "not a swarm manager"
contains "docker swarm init makes this node a manager" "$(S swarm init 2>&1)" "is now a manager"
contains "docker node ls lists it, as the leader" "$(S node ls --format '{{.Status}} {{.ManagerStatus}}' 2>&1)" "Ready Leader"
contains "docker info says the swarm is active" "$(S info --format '{{.Swarm.LocalNodeState}}' 2>&1)" "active"
contains "a second init is refused" "$(S swarm init 2>&1)" "already part of a swarm"
contains "joining another swarm is refused, and says why" "$(S swarm join --token x 127.0.0.1:2377 2>&1)" "one machine"

echo
echo "2. A service"
S service create --detach --name web --replicas 2 --env GREETING=one --label tier=front \
    --publish "$HOSTPORT:80" "$IMG" \
    sh -c 'ME=$(cat /proc/sys/kernel/random/uuid); echo "task up: $GREETING"; while true; do printf "HTTP/1.0 200 OK\r\n\r\nfrom-web $ME\n" | nc -l -p 80; done' >/dev/null 2>&1
check "docker service create starts as many tasks as were asked for" \
    "$(S service ls --format '{{.Name}} {{.Replicas}}' 2>&1)" "web 2/2"
check "docker service ps names them by slot" \
    "$(S service ps web --format '{{.Name}} {{.CurrentState}}' 2>&1 | awk '{print $1, $2}' | tr '\n' ' ')" "web.1 Running web.2 Running "
check "each task is one of this engine's containers" "$("$B" ps 2>&1 | grep -c '^web\.[12]\.')" "2"
check "docker service inspect shows what was asked for" \
    "$(S service inspect web --format '{{.Spec.Mode.Replicated.Replicas}} {{index .Spec.Labels "tier"}}' 2>&1)" "2 front"
contains "the published port answers" "$(curl -sS -m 5 "http://127.0.0.1:$HOSTPORT/" 2>&1)" "from-web"
check "and is spread over both tasks, not held by one" "$(answering)" "2"
contains "a port one service has published is refused to another" \
    "$(S service create --detach --name other --publish "$HOSTPORT:80" "$IMG" sleep 300 2>&1)" "already published by another service"
S service rm other >/dev/null 2>&1
sleep 0.5
contains "docker service logs shows each task's output, under its name" "$(S service logs web 2>&1)" "web.2."
contains "a second service of the same name is refused" \
    "$(S service create --detach --name web "$IMG" true 2>&1)" "already exists"

echo
echo "3. Scale, and update"
BEFORE=$(S service ps web --format '{{.ID}}' 2>&1 | sort | tr '\n' ' ')
S service scale --detach web=3 >/dev/null 2>&1
check "docker service scale adds a task" "$(S service ls --format '{{.Replicas}}' 2>&1)" "3/3"
check "which the published port reaches too" "$(answering 18)" "3"
check "and leaves the ones that were running alone" \
    "$(S service ps web --format '{{.ID}}' 2>&1 | sort | tr '\n' ' ' | grep -c "$(echo "$BEFORE" | awk '{print $1}')")" "1"
# Nobody asks for what follows: the server notices on its own.
GONE=$("$B" ps 2>&1 | awk '/^web\.2\./ { print $1 }')
"$B" rm --force "$GONE" >/dev/null 2>&1
for _ in $(seq 20); do
    NOW=$("$B" ps 2>&1 | awk '/^web\.2\./ { print $1 }')
    [ -n "$NOW" ] && [ "$NOW" != "$GONE" ] && break
    sleep 1
done
check "a task removed by hand is replaced without being asked" "$(S service ls --format '{{.Replicas}}' 2>&1)" "3/3"
check "by a new task in the same slot" "$([ -n "$NOW" ] && [ "$NOW" != "$GONE" ] && echo new)" "new"
pkill -f "mesh-proxy $HOSTPORT " 2>/dev/null
for _ in $(seq 20); do pgrep -f "mesh-proxy $HOSTPORT " >/dev/null 2>&1 && break; sleep 1; done
sleep 0.5
check "a published port whose proxy died is published again" "$(answering 18)" "3"
S service scale --detach web=1 >/dev/null 2>&1
check "scaling down removes them" "$("$B" ps 2>&1 | grep -c '^web\.')" "1"
check "and the port goes on answering, from the one that is left" "$(answering 6)" "1"
OLD=$(S service ps web --format '{{.ID}}' 2>&1)
contains "docker service update, waited for, says the service converged" \
    "$(S service update --env-add GREETING=two web 2>&1)" "converged"
check "the task was replaced by one of the new specification" \
    "$([ "$(S service ps web --format '{{.ID}}' 2>&1)" != "$OLD" ] && echo replaced)" "replaced"
sleep 0.5
contains "which has the new environment" "$(S service logs web 2>&1)" "task up: two"
check "and there is still exactly one" "$("$B" ps 2>&1 | grep -c '^web\.')" "1"
check "the port follows the service to its new task" "$(answering 4)" "1"
S service rm web >/dev/null 2>&1
check "docker service rm stops its tasks" "$("$B" ps -a 2>&1 | grep -c '^web\.')" "0"
check "and the service is gone" "$(S service ls -q 2>&1 | wc -l | tr -d ' ')" "0"
check "and so is its port" "$(curl -sS -m 3 "http://127.0.0.1:$HOSTPORT/" >/dev/null 2>&1; echo $?)" "7"
check "with nothing left listening for it" "$(pgrep -f "mesh-proxy $HOSTPORT " | wc -l | tr -d ' ')" "0"

echo
echo "4. A stack"
mkdir -p "$SCRATCH/stack"
cat > "$SCRATCH/stack/compose.yaml" <<EOF
services:
  app:
    image: $IMG
    command: sh -c "while true; do printf 'HTTP/1.0 200 OK\\\\r\\\\n\\\\r\\\\nfrom-app\\\\n' | nc -l -p 80; done"
    deploy:
      replicas: 2
  db:
    image: $IMG
    command: sleep 300
    volumes:
      - data:/data
volumes:
  data:
EOF
DEPLOY=$(S stack deploy --detach=true -c "$SCRATCH/stack/compose.yaml" demo 2>&1)
contains "docker stack deploy creates the stack's services" "$DEPLOY" "Creating service demo_app"
contains "docker stack ls lists the stack" "$(S stack ls --format '{{.Name}} {{.Services}}' 2>&1)" "demo 2"
check "docker stack services shows each at its scale" \
    "$(S stack services demo --format '{{.Name}} {{.Replicas}}' 2>&1 | sort | tr '\n' ' ')" "demo_app 2/2 demo_db 1/1 "
check "docker stack ps lists every task" "$(S stack ps demo -q 2>&1 | wc -l | tr -d ' ')" "3"
DBTASK=$("$B" ps 2>&1 | awk '/^demo_db\.1\./ { print $1 }')
check "a service is reached by its short name from another in the stack" \
    "$(timeout 30 "$B" exec "$DBTASK" wget -qO- -T 5 http://app/ 2>&1)" "from-app"
S stack rm demo >/dev/null 2>&1
check "docker stack rm removes its tasks" "$("$B" ps -a 2>&1 | grep -c '^demo_')" "0"
check "and its network" "$(S network ls --format '{{.Name}}' 2>&1 | grep -c demo_default)" "0"

echo
echo "5. Secrets and configs"
echo "s3cret" > "$SCRATCH/sec"; echo "configured" > "$SCRATCH/cfg"
SECRET_ID=$(S secret create --label kind=test dbpass "$SCRATCH/sec" 2>&1)
check "docker secret create answers with an id" "${#SECRET_ID}" "25"
S config create appcfg "$SCRATCH/cfg" >/dev/null 2>&1
contains "docker secret ls lists it" "$(S secret ls --format '{{.Name}}' 2>&1)" "dbpass"
check "docker secret inspect never shows what it holds" \
    "$(S secret inspect dbpass 2>&1 | grep -c -e s3cret -e "$(base64 < "$SCRATCH/sec" | cut -c1-8)")" "0"
contains "docker config inspect does: a config is not a secret" \
    "$(S config inspect appcfg --format '{{json .Spec.Data}}' 2>&1)" "$(base64 < "$SCRATCH/cfg" | cut -c1-12)"
check "it is kept in a file only its owner can read" \
    "$(stat -c %a "$RUSTAINER_ROOT/docker-api/swarm/secrets/$SECRET_ID.json" 2>&1)" "600"
contains "a second secret of the same name is refused" "$(S secret create dbpass "$SCRATCH/sec" 2>&1)" "already exists"
S service create --detach --name app --secret dbpass --secret source=dbpass,target=renamed,mode=0400 \
    --config source=appcfg,target=/etc/app.conf "$IMG" sleep 300 >/dev/null 2>&1
TASK=$("$B" ps 2>&1 | awk '/^app\.1\./ { print $1 }')
E() { timeout 30 "$B" exec "$TASK" "$@" 2>&1; }
check "a task reads its secret where secrets are read from" "$(E cat /run/secrets/dbpass)" "s3cret"
check "under another name, with the mode asked for" "$(E sh -c 'cat /run/secrets/renamed; stat -c %a /run/secrets/renamed' | tr '\n' ' ')" "s3cret 400 "
check "and its config at the path asked for" "$(E cat /etc/app.conf)" "configured"
check "neither can be written from inside" \
    "$(E sh -c '(echo x > /run/secrets/dbpass) 2>/dev/null && echo written || echo refused' | tail -1)" "refused"
check "and the secret is what it was" "$(E cat /run/secrets/dbpass)" "s3cret"
contains "a secret a service uses cannot be removed" "$(S secret rm dbpass 2>&1)" "in use by the following service: app"
S service rm app >/dev/null 2>&1
check "the task's copies go with the task" "$(ls "$RUSTAINER_ROOT/docker-api/swarm/tasks" 2>/dev/null | wc -l | tr -d ' ')" "0"
cat > "$SCRATCH/stack/compose.yaml" <<EOF
services:
  app:
    image: $IMG
    command: sleep 300
    secrets:
      - token
    configs:
      - source: settings
        target: /settings.txt
secrets:
  token:
    file: $SCRATCH/sec
configs:
  settings:
    file: $SCRATCH/cfg
EOF
contains "a stack creates the secrets its file names" \
    "$(S stack deploy --detach=true -c "$SCRATCH/stack/compose.yaml" demo 2>&1)" "Creating secret demo_token"
TASK=$("$B" ps 2>&1 | awk '/^demo_app\.1\./ { print $1 }')
check "and its service's task has them" "$(E sh -c 'cat /run/secrets/token /settings.txt' | tr '\n' ' ')" "s3cret configured "
S stack rm demo >/dev/null 2>&1
check "docker stack rm removes them with the stack" "$(S secret ls --format '{{.Name}}' 2>&1 | grep -c demo_token)" "0"
S secret rm dbpass >/dev/null 2>&1; S config rm appcfg >/dev/null 2>&1
check "docker secret rm and config rm remove the rest" \
    "$( (S secret ls -q; S config ls -q) 2>&1 | wc -l | tr -d ' ')" "0"

echo
echo "6. Leaving"
S service create --detach --name last --replicas 1 "$IMG" sleep 300 >/dev/null 2>&1
contains "leaving a swarm that has services wants to be told twice" "$(S swarm leave 2>&1)" "--force"
S swarm leave --force >/dev/null 2>&1
check "docker swarm leave --force takes the services with it" "$("$B" ps -a 2>&1 | grep -c '^last\.')" "0"
contains "and the node is no longer in a swarm" "$(S info --format '{{.Swarm.LocalNodeState}}' 2>&1)" "inactive"

echo
echo "$PASS passed, $FAIL failed, $SKIP skipped"
[ "$FAIL" -eq 0 ]
