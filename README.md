# rustainer

**A Docker alternative written from scratch in Rust.** One static binary of 6 to 7 MiB,
no daemon, no runc, no containerd - its own namespaces, cgroups, overlayfs,
networking, image builder and registry client. It pulls and runs the images
you already have, builds your Dockerfiles, runs your Compose files, and the
real `docker` CLI can drive it.

[![CI](https://github.com/MansurPro/rustainer/actions/workflows/ci.yml/badge.svg)](https://github.com/MansurPro/rustainer/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

```sh
rustainer run --rm alpine echo hello            # 13 ms, start to exit
rustainer build -t myapp:1 .                    # multi-stage, cached, parallel
rustainer stack up                              # your compose.yaml
DOCKER_HOST=tcp://127.0.0.1:8750 docker ps      # or keep typing `docker`
```

## Measured against Docker

Same machine, same kernel, Docker 28.5.2, 40 samples a row. Method and every
caveat: [`research/COMPARISON.md`](research/COMPARISON.md); reproduce with
`bash scripts/bench.sh 40`.

| | rustainer | Docker | |
|---|---:|---:|---:|
| run a container to exit | **13 ms** | 78 ms | 6× faster |
| exec in a running container | **9 ms** | 27 ms | 3× faster |
| start, stop, remove | **40 ms** | 101 ms | 2.5× faster |
| pull a cold image | **0.45 s** | 1.1 s | 2.4× faster |
| memory per running container | **2 MiB** | 18 MiB | 9× less |
| memory with nothing running | **0 MiB** | 120 MiB | no daemon |
| installed size | **5.1 MiB** | 200 MiB | 39× smaller |

Most of that is architecture: `docker run` is CLI → dockerd → containerd →
shim → runc. `rustainer run` is CLI → supervisor → `clone3`.

## Install

Static binaries for Linux x86_64 and arm64 are on the
[releases page](https://github.com/MansurPro/rustainer/releases/latest):

```sh
curl -L -o rustainer \
  "https://github.com/MansurPro/rustainer/releases/latest/download/rustainer-$(uname -m)-linux"
chmod +x rustainer

sudo ./rustainer run --rm alpine echo hello
./rustainer run --rm --network host alpine echo hello    # no root at all
```

Or from source: `cargo build --release` (Rust 1.89+, Linux, cgroup v2).

## What it does

- **Runs real images.** Pulls from Docker Hub, GHCR, ECR, private registries
  with credentials; multi-arch manifests, whiteouts honoured.
- **Isolation it owns.** Namespaces, `pivot_root`, cgroup v2 limits, dropped
  capabilities, a seccomp profile, read-only root, user namespaces.
- **Rootless.** With sub-id ranges like Docker's rootless mode - or with a
  single user id and nothing installed, which Docker cannot do.
- **Builds Dockerfiles.** Multi-stage, layer cache, stages built in parallel,
  `RUN --mount=type=cache|secret|ssh|bind`, here-documents, `.dockerignore`, a build cache
  that travels through a registry.
- **Networking.** Bridge with NAT, published ports, user-defined networks
  where containers reach each other by name, a container on several
  networks at once, host and none modes. 65 Gbit/s, same as Docker.
- **Compose.** `rustainer stack up` reads `compose.yaml`: services, networks,
  volumes, healthchecks, `depends_on`, multiple files merged.
- **The Docker API.** `rustainer serve` answers the Docker Engine API, so
  `docker run`, `build`, `exec -it`, `logs`, `network`, `volume` and `events`
  work unchanged against it - and so does Docker's own `docker compose`:
  `up`, `ps`, `logs`, `exec`, `cp`, `pause`, `--scale`, recreate-on-change,
  `build`, `down`.
- **GPUs and models.** `--gpus all` through CDI or the NVIDIA tools; local
  LLM serving with `rustainer model run`, on the Mac's GPU too.
- **Everything else you expect.** Volumes, `exec`, `cp`, `pause`, `stats`, `top`, `diff`, `commit`, `save`/`load`, `export`/`import`,
  `-it` terminals, restart
  policies, healthchecks, logs, an event log, `push`, a local web UI.

## What it does not do

A swarm of more than one machine, plugins, Windows containers, cgroup v1,
checkpoint/restore, and
BuildKit's extras (cache import and export, multi-platform builds, build
graphs sent as LLB). It is a young project: Docker has a decade of
production hardening that this does not. [`research/COMPARISON.md`](research/COMPARISON.md)
keeps the full list of gaps, including the ones measuring found.

## Tested the hard way

29 stage tests, about 1100 assertions, each reading kernel state back from
**inside** the container rather than trusting what a command printed. Every
pull request runs all of them on CI, as root and as an unprivileged user.

## Contributing

Issues and pull requests are welcome - see [`CONTRIBUTING.md`](CONTRIBUTING.md).
Good places to start: anything in "What it does not do", Docker API endpoints
that still answer 501, and Dockerfiles or Compose files that fail here and
work in Docker (those are bugs; please report them).

If this is useful or interesting to you, a star helps other people find it.

## How it was built

Linux only (x86_64 and arm64), cgroup v2, root and rootless. The ladder is deliberately slow at the start: the process model is
built and tested before images, storage or networking exist, because every one of those
is easier to reason about once the process model is not also in question.

`run alpine echo hello` is not the first milestone. It is the sixth.

| Stage | Goal | Status |
|---|---|---|
| 1 | A process in namespaces of its own | **Done** |
| 2 | A real root filesystem (`pivot_root`) | **Done** |
| 3 | Lifecycle, supervision and state | **Done** |
| 4 | Resource limits (cgroup v2) | **Done** |
| 5 | Security controls (capabilities, seccomp) | **Done** |
| 6 | Pull and unpack a real image — `run alpine echo hello` | **Done** |
| 7 | Layered filesystem (OverlayFS) | **Done** |
| 8 | A network namespace of its own | **Done** |
| 9 | Bridge, NAT and the outside world | **Done** |
| 10 | Published ports | **Done** |
| 11 | Single-ID rootless | **Done** |
| 12 | `exec` — a second process in a live container | **Done** |
| 13 | Docker image compatibility, measured against real registries | **Done** |
| 14 | Measured against Docker, and what measuring found | **Done** |
| 15 | A layer's deletions are honoured | **Done** |
| 16 | Volumes and bind mounts | **Done** |
| 17 | A local API, and a page that uses it | **Done** |
| 18 | Stacks — several containers from one file | **Done** |
| 19 | Pseudo-terminals — `run -it`, `exec -it` | **Done** |
| 20 | Restart policies and an event log | **Done** |
| 21 | `build` — images from a Dockerfile | **Done** |
| 22 | `push` — upload an image to a registry | **Done** |
| 23 | User-defined networks, and names across them | **Done** |
| 24 | A terminal in the page, and the rest of the app | **Done** |
| 25 | The Docker Engine API - the real `docker` CLI drives this engine | **Done** |
| 26 | Docker Compose itself, unmodified, drives this engine | **Done** |
| 27 | `pause`, and `cp` done from inside the container | **Done** |
| 28 | `commit`, `save`, `load` and `import`, exchanged with Docker | **Done** |
| 29 | Swarm mode, for a swarm of one: `swarm`, `service`, `stack` | **Done** |

The eleven-stage ladder of `research/pass-2/RND.md` §17 is complete.
Stages 12 onwards are the additive work §19 held back until the mechanisms
were understood, taken in the order that each one's absence started to
cost something real.

## The research behind it

[`RND.md`](RND.md) is the entry point: a priority index (P0/P1/P2 by architectural
importance) over 22 sections, routing into [`research/`](research/README.md).

The brief was run **twice, independently**, and both runs are kept:

| | Where | Shape |
|---|---|---|
| **Pass 1** | [`RND.md`](RND.md) + [`research/`](research/README.md) | A 54 KB index routing into satellite files — a 42-step creation trace, a 16-rung ladder, a 28-item risk register |
| **Pass 2** | [`research/pass-2/`](research/pass-2/README.md) | A single self-contained 828 KB `RND.md` — 22 sections with a 51-step trace and an 11-stage ladder inside it |

Neither supersedes the other. They agree on the overwhelming majority; where they
disagree, [`research/pass-2/README.md`](research/pass-2/README.md) lists the four
substantive points rather than reconciling them silently.

| Domain | Topic | State |
|---|---|---|
| D1 | Kernel isolation — namespaces, mount propagation, `pivot_root`, PID 1 | Complete |
| D2 | Runtime architecture — OCI spec, create/start split, state persistence | Complete |
| D3 | OCI images, registries, layered filesystems | Complete |
| D4 | Networking — netns, veth, bridges, port publishing | Complete |
| D5 | cgroups v2, capabilities, seccomp, rootless privilege model | Complete |
| V1–V7 | Adversarial verification — fresh agents tasked with falsifying, never the authors | Complete |

### Building and testing

```sh
cargo build --release
```

Each stage's success test asserts its guarantee by reading kernel state back
from **inside** the container, never by observing that a command printed the
right thing. They need Linux and `CAP_SYS_ADMIN` — which does **not** mean
root:

```sh
sudo bash scripts/stage1-success-test.sh
sudo bash scripts/stage2-success-test.sh
sudo bash scripts/stage3-success-test.sh
sudo bash scripts/stage4-success-test.sh
sudo bash scripts/stage5-success-test.sh
sudo bash scripts/stage6-success-test.sh
sudo bash scripts/stage7-success-test.sh
sudo bash scripts/stage8-success-test.sh
sudo bash scripts/stage9-success-test.sh
sudo bash scripts/stage10-success-test.sh

# Stage 11 is the exception: NOT sudo, and not inside unshare either.
# The engine makes its own user namespace; a wrapper would hide the stage.
bash scripts/stage11-success-test.sh

# or with no root at all, if /proc/sys/user/max_user_namespaces > 0
unshare --user --map-root-user bash scripts/stage2-success-test.sh
```

On a macOS or Windows workstation, use a throwaway Linux VM:

```sh
docker run --rm --privileged -v "$PWD":/w -w /w rust:1.96-slim \
    bash scripts/stage2-success-test.sh
```

Docker there is a VM substitute, not part of the implementation — everything
under test is our own `clone3` and `pivot_root`.

To run against a remote Linux box without installing a toolchain on it,
`scripts/remote-test.sh <ssh-host>` cross-compiles to static musl, copies two
files to `/tmp`, and runs the tests in an unprivileged user namespace.

### What works now, and what refuses

```sh
rustainer run -d --rootfs ./alpine-rootfs --hostname boxy \
    -p 8080:80 -p 127.0.0.1:5432:5432 \
    -m 512m --cpus 1.5 --pids-limit 128 \
    --user 1000:1000 --cap-drop ALL /bin/sh -c 'sleep 60'
rustainer ps
rustainer logs <id>
rustainer exec -e TZ=UTC <id> /bin/sh -c 'ps -o pid,comm'
rustainer serve                       # a local page at 127.0.0.1:8750
rustainer stack up -f examples/rustainer.toml
rustainer build -t myapp:1 .
rustainer stop -t 5 <id>
rustainer rm <id>
```

The container gets its own PID, UTS, IPC and mount namespaces, a root
filesystem pivoted onto a directory you extracted yourself, a private `/proc`,
a fresh `tmpfs` on `/dev` with the core device nodes, `/dev/pts`, `/dev/shm`,
and a read-only `/sys`. A supervisor process owns it and outlives the CLI, so
`run -d`, `ps` after the CLI exits, exit-code collection and `logs` all work
without a daemon.

`--dns`, `--dns-search` and `--dns-option` say what the container's
resolver file holds, in place of this machine's resolvers.
`--memory-reservation` is cgroup v2's `memory.low`: memory the container
keeps when the machine runs short. A protection, where `--memory` is a
limit. `--cpu-shares` is `cpu.weight`, likewise: a share when CPUs are
short, where `--cpus` is the limit.

`--init` (a Compose file's `init: true`) makes the container's first
process a small one of the engine's own: it runs the command as its
child, passes every signal on to it, and reaps whatever is orphaned to
it. Without it the command is the first process, where a signal it has
no handler for is thrown away - which is why stopping such a container
takes the whole grace period - and nobody reaps. It needs no binary in
the image: it is the engine's own process that stays, where it would
otherwise have become the command.

What a container prints is kept in two files, and beside each a record
of when its bytes arrived, which is where `logs -t`, `--since` and
`--until` come from. By default all of it is kept. `--log-opt
max-size=10m` puts a file aside when it reaches that size and begins
another, and `--log-opt max-file=3` keeps that many, the one being
written included - which is what a Compose file's `logging: options:`
asks for, and what stops a container that never stops talking from
filling the disk. `logs` shows the files kept, oldest first.

Resource limits are cgroup v2 only; v1 is detected and **refused**, never
silently degraded to no limits. A requested limit that cannot be applied is a
hard error, because `--memory=512m` accepted and never enforced is how a host
OOMs three weeks later.

Security controls are on by default: Docker's fourteen capabilities and no
more, `no_new_privs`, a seccomp filter whose first instruction is a
fail-closed architecture check, and Docker's masked and read-only path lists.
`--cap-add`, `--cap-drop`, `--user` and `--security-opt seccomp=<file>` adjust
them; an OCI seccomp profile written for runc or Docker loads unchanged.

Those three are **one property**, not three hardening items: masked paths are
per-superblock, so a container that can still call `mount(2)` simply mounts a
second procfs and gets an unmasked one. They count only together with
`CAP_SYS_ADMIN` absent from the bounding set and the mount family denied by
seccomp — the property being enforced is *the container cannot obtain a
writable `/proc/sys`*.

Images are pulled by our own registry client. Every digest is **recomputed**
rather than taken from a response header, the manifest is classified by what
arrived rather than by what was asked for, and schema 1 is detected and
refused — its signature covers a rearranged document, so the bytes on the
wire never hash to the digest the registry reports.

Extraction is the most dangerous code here: attacker-controlled input, parsed
by a root process, becoming a container's root filesystem. Every filesystem
operation goes through a pinned directory handle with
`openat2(RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS | RESOLVE_NO_XDEV)`, because
lexical path checks cannot close the symlink-swap hole — between "I verified
this path is inside the root" and "I opened it", another entry of the same
tarball can change the answer. Device nodes from layer content are refused
outright; absolute hardlink targets are refused; `security.*` xattrs are
dropped.

Layers are extracted once, keyed by their uncompressed digest, and shared
between containers; each container gets a private writable upper. The overlay
is assembled with **genuine `fsconfig(2)` calls**, never a `lowerdir=a:b:c`
string: the legacy options page is one 4095-byte buffer the kernel fills and
does not NUL-terminate, so a long layer list is silently truncated and the
mount *succeeds* with layers missing. `mount -o lowerdir+=` does not escape
it either — util-linux still issues a single `mount(2)`. A 300-layer stack
mounting and reading back in full is the test that proves it.

**Containers reach the internet and each other.** The default is a bridge:
the container gets its own network namespace, a veth pair whose peer is
placed directly into that namespace by the message that creates it, an
address, a default route, and source NAT. `--network none` gives a stack with
nothing but loopback; `--network host` shares the host's and says plainly
what that means.

`/etc/resolv.conf` and `/etc/hosts` are generated per container and bound in.
That is part of this stage rather than a later one, and deliberately: a
container with an address, a route and working NAT has **no nameserver at
all**, so the stage looks broken in a way every user misdiagnoses. The host's
resolvers are filtered — `127.0.0.53` is meaningless inside a container,
because each namespace has its own loopback.

`ip_forward` is read, never written: the kernel resets every other forwarding
parameter to its default when that file is written, so the engine refuses and
gives you the command instead.

**A published port is two rules, written together or not at all.** `-p
8080:80` is a destination NAT rule that *translates* the address and a filter
accept that *authorizes* the forward. They are different decisions and a
half-applied pair is not a broken feature but a security hole: an accept left
behind without its DNAT opens the container to anyone who can route to its
address. Every publish is rolled back whole if any part of it fails, and
teardown asserts nothing is left.

`curl localhost:8080` cannot be served by firewall rules at all. **Loopback is
deliberately excluded from destination NAT** — translating a `127.0.0.1`
destination into a routable address turns a packet that could never leave the
machine into one that can, and the kernel is right to refuse. So the host side
of every published port is a real `bind(2)` in the supervisor, forwarding to
the container. Binding is also what makes the port *reserved*: a second
container publishing the same host port fails immediately with `EADDRINUSE`
instead of quietly adding a second DNAT rule that never matches.

The backend is whichever of `nft` and `iptables` the host already uses, not
whichever we prefer. An accept in our table cannot rescue a packet another
table has dropped, so picking the tool the host is already using is the only
choice that composes; where a foreign ruleset's `DROP` policy may still win,
we say so instead of appearing to work.

The flags refuse rather than pretend: `-p` with `--network host` or
`--network none` says a bridge is required, `udp` refuses rather than silently
publishing tcp, and a `--rootfs` that is not a directory says so.

**It runs without root, and that is a one-flag change.** An unprivileged
user runs `rustainer run` with no `sudo`, no `unshare`, no setuid helper and
no `--rootless` flag. The engine notices it has no `CAP_SYS_ADMIN`, adds
`CLONE_NEWUSER` to the clone it was going to make anyway, and writes one
line to the child's `uid_map`:

```
0 1000 1
```

One extent, the caller's own id, which is the whole of what an unprivileged
process may map for itself. `setgroups` is denied before
`gid_map` is written, in that order, because the reverse fails and leaves
the container holding the caller's supplementary groups.

**Where the system offers more than one id, it is used.** One id means
every file in an image is owned by that id, `chown` to anyone else is
impossible and a process cannot become a service account. `/etc/subuid`
grants a user a range of ids nobody else has, and the setuid helpers
`newuidmap` and `newgidmap` will write a map that includes it - what
rootless Docker and Podman both require. If the helpers are installed
and the user has a range, the map is

```
0 1000 1
1 100000 65536
```

and then an image's files keep their owners, `USER app` and `--user
1234` work, and `chown` is the real call. No flag: it is found, or it is
not and the single id above is what you get. The namespace is one per
user, held open by a single small process (`rustainer-ns`) that every
later command joins, because a container's namespaces can only be
entered from the user namespace that owns them: one per command would
leave `exec` and `stop` unable to reach anything. `RUSTAINER_SUBIDS=0`
turns it off. Files a container leaves owned by a sub-id are not the
user's to delete from outside; `rustainer unshare rm -rf <path>` runs a
command from inside.

That this is a one-flag change is the actual result, not a convenience.
Rootless was last on the ladder precisely so it could find out whether
privilege had been expressed as *"we are root, so this will work"* or as
*"this operation, in this namespace, needs this capability"*. Had it been
the former, the assumption would now be in hundreds of places that never
mention a uid, and this would have been a rewrite. The stage 11 success
test asserts the absence as much as the presence: no rootless-specific
flag, no setuid bit, the same command line as root.

Two things genuinely cannot work, and are named rather than skipped:

```
rustainer: the limits you asked for cannot be enforced: this process has no
  writable cgroup to delegate from. A user namespace grants no authority over
  the cgroup hierarchy - that is a separate delegation the host has to make.
  ...
      systemd-run --user --scope -p Delegate=yes rustainer run ...

rustainer: bridged networking needs CAP_NET_ADMIN in the user namespace that
  owns the HOST's network namespace, and this process is in a nested one,
  which can never have it. Degraded: no bridge, no address, no NAT.
  Run `--network none` for a stack with only loopback, or run as root.
```

Which of those two refusals a user sees depends on ordering, and the
ordering is deliberate: the capability check runs before the `ip_forward`
check, because forwarding is something an operator can fix in one command
and the missing capability is not. Reporting the fixable one first sends a
rootless user off to run a `sysctl` that changes nothing about their
problem.

**`exec` is the only operation that joins namespaces instead of creating
them**, and the asymmetry between those two verbs is the whole of it.
`clone3` takes a flag word; `setns(2)` takes one descriptor at a time, so
there is no atomic "join these six" and a half-joined process is a process
that looks fine while running slightly outside the container. Who joins what
is forced rather than chosen:

- `setns(CLONE_NEWPID)` **does not move the caller**. It decides where the
  caller's next child is created. Joining a pid namespace is therefore
  `setns` *and then fork*, and the fork is not an implementation detail — it
  is the join.
- The **mount namespace is joined by the child, not the parent**, because
  `setns(CLONE_NEWNS)` calls `set_fs_root` and `set_fs_pwd` on the caller.
  Join it in the parent and `/proc` becomes the container's — mounted
  against a pid namespace the parent is not in — so `/proc/self` resolves to
  nothing and the single-thread check that `clone3` depends on fails
  `ENOENT` while reporting a thread-count problem.
- `setns` of a user or mount namespace **refuses a multi-threaded caller**.
  The no-async rule adopted in stage 1 for `clone3`'s sake is what makes
  `exec` possible at all; an engine with a thread pool would have had to
  re-exec a helper here.

The second process is placed in the container's cgroup at clone time by
`CLONE_INTO_CGROUP`, so it is never outside the container's limits, not even
briefly. The cgroup is found by reading `/proc/<init>/cgroup` rather than by
rebuilding the path from the container id — `exec` may run from a different
login session, and therefore a different slice, than the `run` that created
it.

The command is resolved through `/proc/<init>/root`, which is the only view
that is correct: a container's root is an overlay mounted inside its own
mount namespace, so searching the image's layers on disk would miss
everything the container has written since it started.

The stage 12 test asserts namespace *identity*, by inode, not behaviour — a
freshly created namespace of the same kind passes every behavioural check
and fails that one.

### Images built for Docker run here unchanged

This is a claim, not a mechanism, so it is tested the only way a claim can
be: against real images from real registries — Docker Hub, GitHub, Quay and
Google — pulled and run, with the assertion being that each image's own
entrypoint produces its own output.

Running that test for the first time found four defects, and every one of
them looked like something else:

- **`./` as a tar entry was rejected as "an empty path".** It is what
  `tar -C dir .` writes, so it is the first member of a great many layers:
  `debian`, `python`, `busybox` and Google's distroless images all have one.
  A third of the base images in common use could not be pulled at all.
- **An image whose layers contain no `/proc` could not start**, reporting
  `mounting /proc failed with ENOENT`. The mount point was created
  parent-side, in the directory the overlay is then mounted *on top of*,
  which hides it. For any image with a package manager the layers contain
  `/proc` already and the bug is invisible; `busybox` and `hello-world` ship
  without one. The mount points are now created by the child, above the
  overlay — the same trap `/dev/pts` and `/dev/shm` had already been fixed
  for, one level up.
- **A command was searched for in the topmost layer only, and in a hardcoded
  PATH.** `golang:1.24-alpine` is four layers with `/bin/pwd` in the Alpine
  base at the bottom, and puts its own toolchain in `/usr/local/go/bin` —
  which it declares in its config and which appears on no default list. The
  Go image could run neither `pwd` nor `go`. The search is now every layer,
  topmost first, across the image's own `PATH`.
- **`USER nginx` was refused**, because names were not resolved. That rules
  out every image that sets `USER` by name — `prometheus`, `grafana`,
  `nginx-unprivileged`, `elasticsearch`. Names now resolve against the
  **container's own** `/etc/passwd`, never the host's: `nobody` is 65534 on
  Debian and 99 on Fedora, and resolving against the host would silently run
  the container as a different person than the image asked for. A numeric id
  is still taken as given and never looked up, so `--user 1000:1000` keeps
  working in an image with no `/etc/passwd` at all.

The test itself has one honest accommodation. Docker Hub allows 100
anonymous pulls per six hours per address, and a shared CI address has
usually spent that quota on someone else's behalf. A rate limit is not an
incompatibility, so the test falls back to `mirror.gcr.io` — a pull-through
cache of Hub serving the same manifests, blobs and digests — and **says in
its output how many images came from the mirror**. That also tests the
pull-through mirror most corporate networks put in front of Hub.

### Measured against Docker

Both engines in one privileged `docker:28-dind` container, so same kernel,
same CPU, same disk; 40 samples a row, three runs; `bash scripts/bench.sh 40`.
Full methodology and the reasons behind each row are in
[`research/COMPARISON.md`](research/COMPARISON.md).

| measurement | rustainer | Docker 28.5.2 | ratio |
|---|---:|---:|---:|
| run a container to exit (median) | 11–12 ms | 82–83 ms | **6.9–7.5×** |
| start detached, stop, remove | 45 ms | 107–108 ms | 2.4× |
| exec a command in a live container | 7–8 ms | 28–29 ms | 3.5–4.1× |
| resident per running container | 1 MiB | 18 MiB | **18×** |
| resident with nothing running | **0 MiB** | 123–125 MiB | — |
| binaries installed | 5.1 MiB | 200 MiB | **39.8×** |
| pull a cold image (network) | 0.9–1.0 s | 2.6–2.7 s | 2.7–3.0× |

Most of that is architecture, not craftsmanship. `docker run` is CLI → HTTP
over a socket → dockerd → gRPC → containerd → a shim → runc → `clone`:
five processes and two RPC hops before a namespace exists. `rustainer run`
is CLI → supervisor → `clone3`. Docker's layers buy a restartable daemon, an
API, and a runtime boundary other tools plug into; this engine buys none of
them, and 70 ms is what that costs per container. The one row that is
implementation rather than design is the per-container memory: a Go process
doing the shim's job will not reach 1 MiB.

**The first run of this benchmark said rustainer was 5.7× *slower*.** 890 ms
against 155 ms — and the cause was not in the runtime. `run <image>` went
through `pull`, and `pull` begins by fetching the manifest, so starting a
container from an image already on disk cost four TLS round-trips before
anything was cloned. Slow was the smaller half: a fully cached image was
**unrunnable with no network**, failing at a DNS lookup for an image whose
every byte was local. The store is now consulted first — Docker's
`--pull=missing`, which is Docker's default — and `--pull` still means go and
check. 890 ms → 11 ms, and it works offline.

No correctness test would have found that. Every image assertion passed
before and after; the container ran, the layers were right, the config was
obeyed. It took measuring against another implementation to notice a correct
answer being produced the expensive way, and the offline failure — a real
functional bug — was only found by asking why the number was bad. The stage
14 test pins both: a cached image must start inside `unshare --net`, and
nothing of ours may be resident once no container is running.

What Docker does that this engine does not is the other half of that table,
and it is the longer list: image build, push, volumes, user-defined networks
and embedded DNS, an HTTP API, `events`, restart policies, healthchecks, log
drivers, Compose, swarm, plugins, checkpoint/restore, Windows, cgroup v1.
The timings measure starting and supervising a container. They are not a
claim that one tool replaces the other.

### A layer's deletions are honoured

The most serious defect found in this project, and it was invisible to
every test that came before it.

Each layer is extracted into a directory of its own so that layers can be
shared between images, and those directories are composed at run time by
OverlayFS. A **whiteout** — the OCI way of saying "this layer deletes that
file" — was handled by *deleting the name from the layer being extracted*.
That looks right and does nothing: the victim lives in a different layer's
directory, so the unlink is a no-op and the file stays visible through the
lower layer at run time.

`RUN ... && rm -rf /secret` is one of the most common lines in any
Dockerfile. It is how build secrets, private keys, credentials and package
caches are removed. **Every one of them was readable inside the container.**

A whiteout has to be left behind in a form OverlayFS understands: a
character device with major 0 and minor 0, which the kernel recognises by
that exact number and which never appears in the merged view. An opaque
directory is an xattr — `trusted.overlay.opaque`, or `user.overlay.opaque`
when the overlay will be mounted `userxattr`, which it is whenever we are
outside the initial user namespace. Setting the wrong one of those is
silent in exactly the same way: the mount succeeds, the xattr is ignored,
and deleted files reappear.

This is the one place the extractor creates a device node, and the contrast
with the rest of it is the point: a device *from layer content* is refused
outright, because a layer shipping `dev/mem` as char 1:1 would be a direct
path to host memory. `0:0` is not a device at all — there is no driver
behind it — and it is synthesised from a `.wh.` marker, never copied from
the archive.

Where the environment forbids creating one — an unprivileged container's
device filter denies it even with `CAP_MKNOD` in the effective set — the
engine says so, in those terms:

```
rustainer: WARNING: 2 deletion(s) recorded by this image could not be
  applied, so files its later layers deleted REMAIN VISIBLE in containers
  made from it. ...
```

The stage 15 test builds its image byte by byte and serves it over
loopback rather than pulling one, because the properties worth testing
hardest are about what a layer *removes*, and you cannot see what a public
image's layers contain without reimplementing the thing under test. It
then reads the store back: the marker must be a character device, the
number must be exactly 0:0, the lower layer must be untouched, and no
`.wh.` entry may be visible inside the container.

### Volumes and bind mounts

```sh
rustainer run -v /host/path:/in/container        alpine ...
rustainer run -v /host/path:/in/container:ro     alpine ...
rustainer run -v name:/in/container              alpine ...
rustainer volume ls
rustainer volume rm name
```

Docker's syntax, including Docker's rule for telling a host path from a
volume name: a first field beginning with `/` or `.` is a path, anything
else is a name. It looks arbitrary and it is the only rule that can work,
because `data` is a perfectly good directory name and a perfectly good
volume name and the engine has to choose without asking.

A volume is a deliberate hole in the container's filesystem isolation —
that is what it is for — so the two things that make it safe are explicit:

- **The source is resolved by the parent, before the pivot.** The container
  never influences it, so no symlink inside the image can redirect the
  mount. Resolving a mount source through the container's own tree is the
  vector CVE-2025-31133 used.
- **The target, and every directory above it, is created by the child,
  above the overlay.** Created parent-side they land *underneath* the
  overlay, which then hides them, and the mount fails with `ENOENT`
  pointing at a path that plainly exists. `-v v:/var/lib/app/data` works on
  an image with no `/var/lib/app` because the child walks the components
  one at a time, each tolerating `EEXIST`.

The bind is **recursive**, as `docker run -v` is: a filesystem mounted
under the source is visible inside the container rather than appearing as
an empty directory. That is also why `:ro` is `mount_setattr(AT_RECURSIVE)`
— a plain read-only remount would leave every one of those submounts
writable, which is the trap `/sys` hit back at stage 2.

Named volumes live beside the image store, because both must outlive a
reboot and the runtime state directory is usually a tmpfs. Removing a
container never removes them.

### A local API, and a page that uses it

```sh
rustainer serve            # http://127.0.0.1:8750/
```

One binary, one page, no build step, no CDN. The page is compiled into the
binary and references nothing it cannot reach — which the stage 17 test
asserts, because a dashboard that fetches a framework before it can tell
you what is running is useless exactly when you need it, and this engine
is specifically built to work offline.

**The same server answers the `docker` command line.** A request in
Docker's vocabulary becomes the `rustainer` command a person would
type, and the answer goes back in Docker's shapes:

```sh
export DOCKER_HOST=tcp://127.0.0.1:8750
docker run -d --name web -p 8080:80 nginx
docker ps; docker logs web; docker exec web nginx -v; docker stop web; docker rm web
```

`version`, `info`, `ps`, `create`, `start`, `run` (detached and in the
foreground, with `-e`, `-v`, `-p`, `-w`, `--rm`, limits and restart
policies), `logs`, `wait`, `stop`, `kill`, `restart`, `rm`, `inspect`,
`exec`, `images`, `pull`, `rmi`, `image inspect`, and `network` and
`volume` `ls`, `create`, `inspect` and `rm` - what stage 25
checks, by running the real `docker` CLI with no Docker daemon in
sight. A created-but-not-started container is a note on disk until it
is started, because this engine has one step where Docker has two.
Containers carry labels and Docker's 64-digit ids (answering to the
id, a prefix of it, or the name), and `ps`, `images`, `network ls`,
`volume ls` and `events` take `--filter`; one this engine does not know
is refused rather than ignored, because the next call may be a removal.
A health check and its verdict are reported the way Docker reports
them, which is what Compose's `depends_on: condition: service_healthy`
and `up --wait` read. `top`,
`logs --tail` and `rename` (before a container is started) are there.
That is what Docker's `docker compose` plugin needs, and stage 26 runs
it unmodified: `up -d`, `ps`, `logs`, `exec`, `top`, `port`, `--scale`,
recreating a service whose configuration changed, `build` and `run`,
`stop` and `down -v`. A service is reached by its name through
`--network-alias`, which is a line in its peers' `/etc/hosts`.
Everything else is answered with a 501 that names the request, so a
tool finds out at the call that is missing. `docker swarm`, `docker
service` and `docker stack` work for a swarm of one: this machine is
the node and the manager, a service is a stored specification, and its
tasks are this engine's containers, started, scaled and replaced when
a command asks. Secrets and configs are kept and given to the tasks
that name them, read-only. A published port is spread over a
service's tasks, connection by connection. Joining a second machine
and overlay networks between machines are refused or absent.
`docker build` as the CLI does it today - `docker buildx build`, in
BuildKit's protocol - works: gRPC over HTTP/2 on two connections, one
of them reversed so that this server asks the client for the
Dockerfile and the context a file at a time, with this engine's own
builder doing the build and its output sent as the progress. The
HTTP/2 is written out here (`crates/api/src/h2.rs`), since the usual
crate for it brings an async runtime. What that covers is a
Dockerfile, a context that is a directory, a tar archive or a Git
repository, `--build-context`, `--secret`, `--ssh`, `--platform` (one
at a time), and
`--cache-from` a registry; other URL contexts, several platforms in one
build and build graphs sent as LLB are refused. `docker commit`, `save` and `load` are this engine's own: an
archive is an OCI image layout, which Docker 25 and later read and
write too. `docker stats` reads the container's cgroup counters, a sample
a second. `docker pause` freezes the container's cgroup, and `docker cp`
is this engine's `cp`, which reads and writes from inside the
container's mount namespace, so a symlink the container made cannot
point the copy at a host file. `docker events` follows this engine's own event log. `docker build` works through the classic
builder's protocol, which this server asks the client for: the context
arrives as a tar and this engine's own `build` does the work. `docker run -it`, `docker exec -it` and
`-i` work: the client's connection becomes the container's terminal, or
its pipes, and a resize of the window reaches it.

Measured against Docker Desktop on one macOS machine
(`research/COMPARISON.md` §8): **3.9 MiB resident** against 718–1041 MiB
of macOS helper processes *plus* a VM with 3.82 GiB allocated; a 53 KB
page against a 2.1 GB app bundle; and nothing resident at all once you
close it. With the caveat that belongs next to the number rather than
under it: most of what Docker Desktop's footprint buys is a Linux VM on a
machine with no Linux kernel, and this has no macOS or Windows story at
all — it requires a Linux host.

Where the page is genuinely ahead is what it puts in front of you:
**Networks and Events are views here and are not in Docker Desktop's
navigation at all.** Where it is behind is everything §8 lists —
Kubernetes, extensions, Hub integration, and per-container detail pages
this comparison did not open.

Two properties matter more than the endpoint list, and both are asserted
rather than described:

**The server does not own the containers.** Each one is owned by its own
supervisor, so this is a *view*. Kill the server and everything keeps
running; start another and it sees the same containers. There is no state
in it to corrupt and no reason not to run two.

**The server cannot start a container itself.** It is multi-threaded — one
thread per connection — and a container is created by a process that has
never had a second thread, because after a raw `clone` the child inherits
every lock in the address space in whatever state it was in. So every
mutation executes the CLI and lets a fresh single-threaded process do it,
exactly as the CLI does for the supervisor. The rule that made `clone3`
safe at stage 1 decides the architecture of the API at stage 17 — which is
the kind of thing a "just add an HTTP server" plan does not survive
contact with.

There is **no authentication**. Anything that can reach the port can start
a container, and a container is a path to root on the host, so it binds
loopback and says so loudly if you give it anything else.

The one thing the page does that other container GUIs do not: **every
action shows the command that performed it.**

```
$ rustainer run -d --network bridge alpine:3.21 /bin/sleep 300
$ rustainer exec web ps -o pid,comm
```

A tool that hides the command teaches you nothing and leaves you helpless
when it is not installed.

Building it found three things the engine was getting wrong, none of which
a test would have caught, because each one was invisible until something
tried to display it:

- **A detached container that failed to start discarded the reason.** The
  supervisor's stderr went to `/dev/null` with everything else, so a
  perfectly good explanation — "cannot enable the memory controller in …,
  it still holds …" — was thrown away, and the container showed as
  `unknown` with no error anywhere. The supervisor's own stderr now goes to
  a file in the state directory, the CLI prints it, and the state records
  it, so `ps`, the API and the page all show the real reason.
- **`rustainer images` printed a key that `rustainer rmi` would not
  accept.** A store key has `/` and `:` replaced by `_`, so
  `mirror.gcr.io/library/alpine:3.21` was listed as
  `mirror.gcr.io_library_alpine_3.21` — and feeding that back produced "no
  such file" naming a path nobody typed. A tool has to accept what it
  prints; the page's remove button was simply the first caller with nothing
  else to pass.
- **`rmi` on a missing image reported a path instead of a name.** It now
  says what the person did.

### Stacks

```sh
rustainer stack up    -f examples/rustainer.toml
rustainer stack ps    -f examples/rustainer.toml
rustainer stack down  -f examples/rustainer.toml
rustainer stack down  -t 1 -f examples/rustainer.toml   # a shorter grace
rustainer stack up    --profile debug -f examples/rustainer.toml
rustainer stack up    -f base.toml -f prod.toml   # later wins, key by key
rustainer stack run   -f examples/rustainer.toml db /bin/sh   # one-off
rustainer stack watch -f examples/rustainer.toml   # rebuild on change
rustainer stack up    -f docker-compose.yml       # a Compose file, translated
rustainer stack up                              # rustainer.toml, else compose.yaml
```

```toml
name = "example"

[services.db]
image = "postgres:17-alpine"
env = ["POSTGRES_PASSWORD=dev"]
volumes = ["exampledb:/var/lib/postgresql/data"]

[services.web]
image = "nginx:1.27-alpine"
ports = ["8080:80"]
depends_on = ["db"]
```

Compose-shaped, deliberately not Compose, in three ways that each exist to
stop a specific way of losing an afternoon:

- **TOML, not YAML.** A configuration language should not be able to
  surprise you. `ports: - 8080:80` is a sexagesimal number in YAML 1.1,
  `no` is a boolean, and whether two spaces or four are correct depends on
  what the line above did.
- **An unknown key is an error.** `imgae = "alpine"` is a refusal that
  names the key, rather than a service that starts without the setting you
  thought you gave it. This was written up as a difference from Compose,
  and measuring it (`scripts/stack-bench.sh`) showed it is not one:
  `docker compose` v2 refuses an unknown service key too. Parity, and
  worth stating that way.
- **`command` is a list, never a string.** Compose accepts both, and the
  string form is split on spaces — so the quotes in
  `sh -c "echo hi; sleep 1"` become part of the arguments and the shell is
  handed `"echo` as its whole script. There is no shell here to re-quote
  it, and inventing a quoting dialect for a config file is worse than
  requiring a list.

**`profiles`, `${VAR}` with `.env`, `build:` and per-service `restart`**
exist because measuring against Compose made the gap concrete rather
than theoretical (`research/COMPARISON.md` §7). Three of them differ from
Compose on purpose:

- **An undefined variable is an error, not an empty string.** Compose
  substitutes empty and warns, which turns `${PORT}:80` into `:80` and
  fails somewhere else entirely. `${VAR:-}` asks for empty on purpose.
- **`.env` is read from beside the stack file**, not the working
  directory, so `-f ../other/rustainer.toml` means the same thing from
  anywhere.
- **Everything that has to be built is built before anything starts.** A
  stack that starts three services and then fails to build the fourth
  has left you worse off than one that refused at the start.

A service kept by a profile that depends on one a profile excluded is
**refused** — starting it anyway would ignore the profile, and leaving it
out would break the dependant.

**`extends`, several `-f` files, and `depends_on = { db = "healthy" }`**
came next. One merge rule serves the first two, because both are "take
that table and override parts of it" — and **a list replaces rather than
appends**, since an override that sets `command` must not append to the
base command and run something nobody wrote.

A `healthcheck` is a command run with `exec`, so one that passes here
passes when you run it by hand. `up` waits for it before starting the
dependant, and a service that *exits* while being waited on fails the
`up` at once instead of burning thirty retries. Waiting on a service
with no healthcheck is refused while the file is parsed — in Compose
that waits forever. It is not a probe loop for the life of the
container: nothing reacts to a container going unhealthy later.

Finding that out cost a real bug, and not in the stacks code. Running
the probe in-process left `stack up` attached to the probed container's
namespaces, because **`setns` does not move the caller — it moves the
caller's next child**. The service started next was created inside the
previous one's namespaces and failed with `ENOENT` for paths that
plainly existed. The probe is a child process now, which is the rule the
API server already follows for the same reason.

**Services find each other through `/etc/hosts`, not DNS.** Every address
is allocated *before anything starts*, so every container's hosts file can
name every other one — including the services that do not exist yet. The
test asserts the case a naive implementation misses: the service that
starts **first** must be able to reach the one that starts **last**. A
resolver in each namespace would be a second service to run, to supervise
and to get wrong; this way `cat /etc/hosts` is the whole debugging story.

**`down` stops a dependency level all at once.** Services in one level
are independent by definition, and nearly all of what `down` costs is the
grace period — PID 1 in a new PID namespace ignores a SIGTERM it has no
handler for, so a service that installs none waits the whole thing out.
Stopping three such services one at a time means waiting three times, and
measuring against `docker compose down` is how that was found: 3.1s
against 1.3s, for no reason but queueing. Now 1.0s, and `-t` sets the
grace.

**`replicas` runs a service as N containers**, `<stack>-<service>-1` and
so on; a service with one replica keeps its unsuffixed name, because
renaming every existing stack's containers for a feature they do not use
is not a trade worth making. Replicas are where `/etc/hosts` runs out,
and the limit is stated rather than left to be discovered under load: a
name can appear more than once in that file, but **every resolver takes
the first match**, so the service name reaches replica 1 and nothing
round-robins. Each replica answers to its own name. Load balancing needs
a resolver, and there is no daemon here to be one.

**`stack run`** is `compose run`: a one-off container with the service's
image, environment, volumes and network, a command of your choosing, and
nothing left behind. It does *not* start the service's dependencies —
starting half a stack as a side effect of a one-off command is how you
end up with two copies of a database.

**`configs` and `secrets`** are read-only bind mounts — which is what
they are in Compose outside swarm as well. A config lands at `/<name>`,
a secret at `/run/secrets/<name>`. The whole difference between the two
keywords here is one check, and it is the one worth having: **a secret
whose file anyone but its owner can read is refused**, before anything
starts, with the `chmod` to run. A secret in a world-readable file in a
repository is the most common way one leaks.

**A healthcheck keeps running after `up`.** A watcher process beside
each container — not inside the supervisor, which must stay able to call
`clone3` — writes `starting`, `healthy` or `unhealthy` where `ps`, the
API and the page can read it, and exits when its container does.
`starting` means "has not passed yet and has not run out of attempts",
not "unknown": reporting a container unhealthy in its first second is
how healthchecks come to be ignored. The page shows it as a second pill
beside the status, because a container that is running *and* unhealthy
is both of those things.

**`stack update <service>`** replaces a service with what the file now
says and rolls back if it is not healthy: the old container is set
aside, the new one takes its name and address, and the service's
healthcheck decides which of the two survives. It needs a healthcheck,
and there is a gap in service while it happens.

**`stack watch`** rebuilds or restarts a service when its files change,
which is Compose's `develop.watch`, in all three actions: `rebuild`
builds the image again and replaces the container, `restart` replaces
it without building, and `sync` copies changed files into the running
container at a `target` and replaces nothing. `sync` writes through
`/proc/<pid>/root` with every directory resolved by
`openat2(RESOLVE_IN_ROOT)`, so a symlink the container planted in the
destination cannot steer the copy onto the host. It does not propagate
deletions and does not copy symlinks. It polls mtimes rather than using inotify: a watch that
misses an event is worse than one that notices a second late, and
inotify's queue overflows silently under a build that touches a thousand
files.

A stack is **not an orchestrator**. No reconciliation loop, no
rescheduling, no health-gated rollout. `up` starts what is not running in
dependency order and leaves the rest alone; `down` stops in reverse, and
keeps the volumes. The containers are ordinary containers — `ps`, `logs`,
`exec` and the page all work on them without knowing a stack exists, which
is what makes the whole thing debuggable with the tools you already have.

Stage 18 also added `run -e/--env`, which the engine simply did not have:
the image's environment could be read but never overridden. It uses the
same merge rule `exec` does, so `--env PATH=…` replaces the image's entry
rather than shadowing it — prepending also "works", but only by accident
of glibc's `getenv`, and `env` inside the container would print the
variable twice.

### Pseudo-terminals

```sh
rustainer run  -it alpine:3.21 /bin/sh
rustainer exec -it <id> /bin/sh
```

`-t` is not cosmetic. `isatty(1)` decides whether a shell prints a prompt
at all, whether `ls` colours its output, whether `apt` draws a progress
bar — and, through the controlling terminal, whether `^C` arrives as
`SIGINT` or as the byte `0x03`.

Two syscalls in the child do the work, both required and neither obvious:
`setsid()` leaves the caller's session, without which a Ctrl-C typed at
the outer shell reaches both; `TIOCSCTTY` attaches the pty, without which
it has no foreground process group and the kernel never generates the
signal at all.

**Where the pty is allocated is a trade, and it is written down rather
than discovered.** `runc` opens `/dev/ptmx` inside the container and
passes the master back over a unix socket, which is more correct and needs
the child to build an `SCM_RIGHTS` message in the window where it may not
allocate. This allocates on the host instead: the descriptors work exactly
as they should — a descriptor has no namespace — but the slave's
*pathname* belongs to the host's `devpts`, so `ttyname(0)` inside names a
different terminal and `ps` shows `?`. Programs that ask *am I a terminal*
are unaffected; programs that ask *which terminal am I* are.

The **supervisor** allocates it, not the CLI, because `run -dt` has to
work and a master held by a process that has exited is a container whose
output goes nowhere. The CLI's job is raw mode on its own terminal, in a
`Drop` guard — every path out has to restore it, and a shell left in raw
mode is one the user has to `reset` blind.

Asserting any of this needs a terminal to observe from, since a pipeline
is exactly what `-t` is distinguishable from. `scripts/pty-drive.py`
provides one, and the test checks what a pipeline cannot show: `stty size`
inside reports the window outside, and `^C` fires the container's own
`INT` trap.

### Restart policies, and a record of what happened

```sh
rustainer run -d --restart on-failure:3 alpine:3.21 ./flaky
rustainer events --follow
```

`no`, `always`, `unless-stopped`, `on-failure[:attempts]` — Docker's set
with Docker's meanings, including the one that surprises people:
**`always` does not restart a container the operator stopped.** A policy
that undid `stop` would make `stop` meaningless.

That flag is written by `stop` **before** it signals, and it lives in a
file of its own rather than in `state.json`. The two writers are different
processes, and the supervisor rewrites the whole state file several times
per restart from its own in-memory copy — so a flag set there is
overwritten within milliseconds. Two writers, two files, no lock needed:
existence is the whole value. (This was a real bug, caught by the test
that asserts a stopped container stays stopped.)

The backoff is exponential from 100 ms, capped at 10 s. Without one, a
container whose command does not exist is an unbounded fork loop that
takes the machine with it — and "the image is wrong" is by far the most
common reason a container exits immediately.

A restart keeps the container's **identity**: same id, same cgroup, same
address, same published ports, same accumulating log. Tearing all of that
down and back up between attempts would make a crash-looping container
flap the host's firewall several times a second.

**`events` is a file, not a socket**, because there is no daemon. It has
to work when the only thing running is a supervisor started an hour ago by
a CLI that has long exited. Every writer opens `O_APPEND` and writes one
line in one `write`, which Linux does not interleave below `PIPE_BUF` — so
no lock is needed, and that is why the line length is capped rather than
the file being locked. The test runs four crash-looping containers at once
and asserts that not one row was spliced.

### Building from a Dockerfile

```sh
rustainer build -t myapp:1 .
rustainer build -t myapp:1 --build-arg VERSION=3.21 -f ./Dockerfile .
rustainer build -t myapp:1 --network none .      # hermetic, and rootless
rustainer build -t myapp:test --target test .    # stop at a stage
rustainer build -t myapp:1 --secret id=npm,src=$HOME/.npmrc .   # for RUN --mount=type=secret
rustainer build --check .                        # read the Dockerfile, build nothing
rustainer build -t myapp:1 --cache-to registry.example.com/team/myapp:cache .     # push what the steps made
rustainer build -t myapp:1 --cache-from registry.example.com/team/myapp:cache .   # start from it elsewhere
```

**A build step that changes the filesystem is a container run on the
layers so far, and the container's own overlay upper directory is the new
layer.** Nothing has to diff anything: OverlayFS already wrote down
exactly what changed, including the deletions, which it records as the
same `0:0` character devices the layer store has used since stage 15.

So the build inherits the engine's isolation, cgroups, networking and
security posture for free, because it is not a second implementation of
any of them. A `RUN` step is a real container; if it cannot start, the
build fails with the same message `run` would give. `--network` takes
the same values `run --network` does, and is resolved the same way — a
network that does not exist is refused before any step runs.

`--network none` is the one worth knowing about. A step that cannot
reach a registry cannot quietly depend on one, so the build says the
same thing on every machine. It is also what makes a build possible
**rootless**: a bridge needs `CAP_NET_ADMIN` in the user namespace that
owns the host's network namespace, and a nested one can never have it,
so without the flag a build is impossible unprivileged even when no step
wants the network at all.

The layer is identified by the hash of its uncompressed tar, written in
OCI's whiteout spelling rather than OverlayFS's — a `0:0` device becomes
`.wh.<name>`, an opaque directory becomes `.wh..wh..opq`. The two mean the
same thing and no registry has heard of the second one. The archive is
built in deterministic mode with entries sorted, because an unstable
`readdir` order would give the same filesystem two identities and defeat
layer sharing entirely.

**TOML-grade strictness about the file**, for the same reason as stacks:

- An **unknown instruction is refused**, not skipped. An image built from
  a file with a line this engine does not act on would not do what the
  file says, and ignoring the line quietly is how that reaches production.
- **A bracketed line that is not valid JSON is an error.** Docker falls
  back to the shell form there, which turns a misplaced quote into an
  instruction that runs something else entirely and still succeeds.
- **`COPY` cannot leave the build context**, checked on the *canonical*
  path, because `a/../../etc` is only visibly an escape after resolution.
- Variable expansion uses `ARG` and `ENV` and **never the caller's
  environment** — a build that picked up `$HOME` from whoever ran it would
  produce a different image on every machine, which is the one thing a
  Dockerfile exists to prevent.

**Stages.** A second `FROM` starts a new stage, and the last one is the
image: `FROM golang AS build` ... `FROM scratch` / `COPY --from=build
/out/app /app`. `--from` takes a stage's name, its number, or any image;
`FROM <stage>` carries on from where that stage stopped; `FROM scratch`
starts from nothing; `--target <stage>` stops there and tags it. A stage's
files are read in user space, layer by layer with the deletions applied,
not by mounting them, so this works for an unprivileged user too.

`COPY` follows Docker's rules: a destination that is not absolute is
inside `WORKDIR`, a directory source gives its contents, `package*.json`
matches every file it names, and what `.dockerignore` lists (with `!`
exceptions) stays out. `WORKDIR` is relative to the one before and makes
the directory if the image has none.

Here-documents: `RUN <<EOT` runs what follows as a script, `RUN cat
<<EOT > file` hands it to the command the way a shell does, and `COPY
<<name /dest/` writes it as a file of that name. A script that names its
own interpreter with `#!` is written out, run as itself and removed
before the layer is taken. `$NAME` inside a `COPY` here-document is
replaced, unless its word is quoted (`<<"EOT"`). A file that declares `ARG TARGETARCH`,
`TARGETPLATFORM`, `BUILDPLATFORM` and the rest is given them without
anyone passing them, and `FROM --platform=$BUILDPLATFORM` is taken where
it names the platform the build is for - a stage for some other machine
is refused rather than quietly built for this one.

`COPY --exclude=<pattern>` leaves out what the pattern names beneath the
source (`**` for any depth), and `COPY --parents` keeps the directories
each source was named with.

The rest of the language: `COPY --chown=app:app --chmod=755` (names are
looked up in the image being built), `ADD` of a local `.tar`/`.tar.gz`
unpacks it, `SHELL`, `MAINTAINER`, and `RUN --mount=type=cache,target=…`,
which gives the step a directory that outlives the build and never
becomes part of a layer. `RUN --mount=type=secret,id=…` binds a file
given with `--secret` (from a path, or from an environment variable) for
that one step, read-only; no layer holds it, and one the build was not
given is simply absent. `RUN --mount=type=bind,source=…,target=…` lends
the step a file from the context, or with `from=` from another stage or
image, without copying it into the layer. `RUN --mount=type=ssh` gives
the step the caller's SSH agent, and only when the build was started
with `--ssh default`. `RUN --mount=type=tmpfs,target=…` is memory for
the step and nothing of it reaches the layer. `ADD <url>` fetches the
file, and with `--checksum=sha256:…` stops the build if it is not that file. `ONBUILD` is
recorded and runs first in a build `FROM` the image, against that
build's context, once. `STOPSIGNAL` is what `stop` sends before it kills
(`run --stop-signal` overrides it).

`VOLUME /data` gives each container a directory of its own at that
path, outside its layer, started with what the image has there and
removed with the container. A **named volume that is still empty**
starts with the image's files too (`-v site:/usr/share/nginx/html`
serves nginx's page, not nothing); a host directory never does.

**A `$` in a command is the shell's.** `RUN`, `CMD`, `ENTRYPOINT` and a
`HEALTHCHECK` command are kept exactly as written; `ARG` and `ENV` reach
a `RUN` as its environment, as in Docker. Everywhere else - `FROM`,
`COPY`, `ENV`, `WORKDIR`, `LABEL`, `USER`, `EXPOSE` - the build
substitutes `$VAR`, `${VAR}`, `${VAR:-default}` and `${VAR:+alt}` itself,
from `ARG` and `ENV` only.

`HEALTHCHECK` is recorded and **acted on**: `run -d` on an image that has
one starts checking it, and `ps` shows `running (healthy)`. `--health-cmd`,
`--health-interval` and `--health-retries` set or retune it for any
container; `--no-healthcheck` turns the image's off.

**A cache that travels.** `--cache-to <ref>` pushes, after a build, the
layers its steps produced and the record of which step produced which;
`--cache-from <ref>` fetches that before a build, and every step that
still applies is reused - on a CI runner that has never built the
project, or a colleague's machine. It is carried as an ordinary image,
so any registry holds it and a pull verifies every layer against its
identity; one label holds the map. A cache that is not there is a line
on stderr and a build without it. Docker's `type=registry,ref=...`
spelling is accepted.

Only the stages the image is actually built from are built: a `test`
stage nothing copies from is skipped unless it is the `--target`. A
stage that starts from an image - the usual `runtime` stage installing
its packages - is built at the same time as the stages before it, as far
as its first `COPY --from`. So is a stage that continues another one,
from the moment that one is finished: two stages on the same `base` do
not take turns.

### Pushing

```sh
rustainer push myapp:1 --to registry.example.com/team/myapp:1
RUSTAINER_REGISTRY_AUTH=user:token rustainer push myapp:1
```

`research/pass-2/RND.md` §19 predicted this would be *"strictly additive;
shares the auth and transport code that pull already needs"*, and it was:
three requests and a credential header on the token exchange.

**Blobs first, manifest last.** A manifest naming blobs the registry does
not have is a tag that resolves to a broken image, and not every registry
checks. `scripts/fake-registry.py` does check, so getting it backwards
fails in the test rather than six months later against somebody's Harbor.

Every blob is `HEAD`ed before it is sent, because for anything built
`FROM` something, every layer but one is already there — a push that
re-uploads them takes minutes instead of seconds. The progress line says
which happened, since *"pushing"* printed for a blob that was then
skipped is a report that lies about where the time went.

Credentials come from `RUSTAINER_REGISTRY_AUTH` in preference to
`--creds`, because a password on a command line is in `ps` for everyone on
the machine and in the shell history forever.

The same variable signs reads in to **Docker Hub**: `rustainer repos`
lists your own repositories, private ones included, and `pull`, `run`
and `tags` can reach private images. It is sent to Docker Hub only on
reads - one credential cannot be right for two registries - and a pull
whose credentials are refused carries on anonymously, so a token for
somewhere else does not break `pull alpine`.

    set -a; . ./.env; set +a      # RUSTAINER_REGISTRY_AUTH=user:dckr_pat_...
    rustainer repos               # yours, private marked

Another architecture's build, where the kernel has an emulator
registered (Docker Desktop's VM does):

    rustainer run --platform linux/amd64 alpine uname -m     # x86_64
    rustainer build --platform linux/amd64 -t app:1 .        # built for it
    rustainer build --platform linux/amd64,linux/arm64 -t r/app:1 .
    rustainer push r/app:1                                   # both, as one image
    rustainer images --platform linux/amd64                  # and kept apart

A name is one image a platform, so the amd64 `alpine` sits beside this
machine's and does not replace it.
rustainer run --device /dev/fuse alpine ls -l /dev/fuse
rustainer run --pid host alpine ps            # the host's processes
rustainer run --tmpfs /scratch:size=64m alpine df -h /scratch
rustainer run --shm-size 1g --ulimit nofile=65536 postgres:16-alpine
rustainer run --gpus all alpine ls /dev/dri            # the machine's GPU device nodes
rustainer run --device nvidia.com/gpu=all ubuntu nvidia-smi   # a device as its vendor's CDI spec describes it
rustainer run --gpus all ubuntu:22.04 nvidia-smi          # an NVIDIA host: driver libraries and nvidia-smi come from the host
rustainer model run ai/smollm2:360M-Q4_K_M --gpus all --image ghcr.io/ggml-org/llama.cpp:server-cuda
rustainer model run ai/smollm2:360M-Q4_K_M               # on a Mac: llama-server on the host, on the Mac's GPU
rustainer run --network container:web alpine wget -qO- localhost   # a sidecar: web's network, web's localhost
rustainer run --sysctl net.core.somaxconn=4096 nginx    # the host's settings are refused

**The test is a round trip**: build, push, pull into a *clean* store, run.
Anything less proves the request succeeded, not that the right bytes
arrived — and the first version of this code pushed an image whose
manifest omitted the base layers. Every status code was 201. It failed
only on the way back, as a `diff_id` mismatch on layer 0.

Pull now keeps the manifest it fetched, which is what lets a pulled image
be pushed on at all, and `build` writes one for the image it made.

### Models

    rustainer model pull ai/smollm2:360M-Q4_K_M   # a GGUF from Docker Hub's ai/ catalogue
    rustainer model run  ai/smollm2:360M-Q4_K_M   # OpenAI-compatible API on 127.0.0.1:12434
    rustainer model ask  ai/smollm2:360M-Q4_K_M "What is a cgroup?"
    rustainer model ls | stop | rm

A model is a file under the image store and a llama.cpp server
container that mounts it read-only. CPU by default; `--image` takes a
GPU build of the server. Needs root, for the bridge the server is
reached on.

### User-defined networks

```sh
rustainer network create app
rustainer network create data --subnet 10.90.7.0/24
rustainer run -d --name web --network app  nginx:1.27-alpine
rustainer run -d --name db  --network data postgres:17-alpine
```

A network is three things: a bridge, a subnet, and **a boundary**. The
first two are easy, and the third is what a naive implementation quietly
leaves out — `ip_forward` is on and both bridges are on the same host, so
the kernel routes between them happily. Names not resolving across
networks makes it *look* isolated, right up until somebody types an
address. The stage 23 test types the address.

Isolation is Docker's shape, because it is the shape that works: one
chain matches "left one of our bridges and is not going back to the same
one", a second drops it if its destination is another of ours. Pairwise
rules would be N² and would need reordering every time a network is
added. The jump is **deleted and re-inserted at position 1 every time**,
because `ensure_forward` inserts its blanket accepts at the top — so
without that, every container started after the first pushed its accepts
above the jump and isolation stopped working from the second container
onwards. That is a real bug this found, and the test now starts a later
container specifically to catch it coming back.

`network create --internal` makes a network with no way out and no way
in: two more rules in the same chain drop anything forwarded onto or off
its bridge, so its containers reach each other and nothing else. It was
added after an audit found the Docker API accepting `--internal` and
making an ordinary network — a promise of isolation that was not kept.
The test stands a second network namespace outside and checks that an
ordinary network reaches it and an internal one does not.

**Names resolve through `/etc/hosts`, not DNS.** Docker runs a resolver
at 127.0.0.11 inside each container's network namespace; that needs a
process living in that namespace, and this engine has no daemon to be
one — a per-container resolver would be a second thing to supervise, and
a crashed one is a container whose networking is silently half-broken.
The file is already bind-mounted from the state directory, `std::fs::write`
truncates the same inode, and both glibc and musl re-read `/etc/hosts`
per lookup. So writing it again *is* the mechanism, and it is rewritten
for every member whenever one joins or leaves.

The honest limit, stated rather than discovered: this resolves names, not
records. No SRV, no round-robin over several addresses for one name, and
a process that cached a lookup before a peer appeared keeps its answer.
In exchange, `cat /etc/hosts` is the whole debugging story.

The bridge interface is **not** named after the network. `IFNAMSIZ` is 16
including the NUL, and a kernel that truncates silently would give two
long network names the same bridge, so the interface is `rtb` plus twelve
hex of the name's hash and the human name lives only in the engine's own
files.

### A terminal in the page

`rustainer serve` now gives you a **real interactive shell in the
browser** — the prompt, `^C`, the exit status, all of it — reached with
`⌘K` → *Shell into &lt;container&gt;*.

The shape is the same rule as every other mutation: the server allocates
the pty and spawns the **CLI** with the slave as its stdio. It does not
create the container process itself, because it is multi-threaded and
`clone3` refuses a process that has ever had a second thread. A terminal
in a browser, sitting on top of the oldest invariant in the engine.

Output is **polled by offset**, not streamed, because a websocket is a
second protocol, a second framing and a second set of failure modes for a
page that already polls everything else twice a second. The thing that
makes that safe is that two reads from one offset return the same bytes —
and the page had exactly that bug: two polls in flight both asked from the
same offset, so every keystroke's echo was drawn twice and the line turned
to mush. Fixed by serialising the polls, and the test now asserts the
server's half of it.

The emulator is **deliberately partial, not half-finished**: printable
characters, carriage return, newline, backspace, and the two erase
sequences a prompt actually uses. Full ANSI is cursor addressing, scroll
regions, alternate screens and 256-colour attributes — a project in its
own right, and `rustainer exec -it` in a real terminal already does all of
it. The page says so rather than pretending `vi` will be fine.

Also in the page now: **Events**, colour-coded, where you can watch a
crash-looping container restart in real time; **Networks**, with container
counts; **Build**, from a context path; a **command palette** on `⌘K` that
reaches every view, every container and every action in two keystrokes.

And still, every action shows the command that performed it.

### The engine does not lie about what it does not know

Two behaviours are worth stating because they are easy to get wrong in the
comfortable direction:

**An exit nobody observed is reported as unknown, never as 0.** Kill a
container's supervisor and its init, and `ps` says so:

```
ID             STATUS    PID      EXIT     COMMAND
9f2c1a4e7b03   unknown   -        ?        /bin/sleep 30
```

**Where a facility is genuinely unavailable, the engine names what is
degraded and why** rather than quietly producing less than it looks. Rootless,
for example:

```
rustainer: degraded: device nodes - mknod of a device requires CAP_MKNOD in the
  INITIAL user namespace, and we are in a nested one; the host's nodes are
  bind-mounted instead
```

And `stop` takes its full grace period against a container that installed no
`SIGTERM` handler, because PID 1 in a new PID namespace has no default
disposition and genuinely does ignore it.
