# Contributing to rustainer

Thanks for your interest. rustainer is a Docker-compatible container engine
written from scratch in Rust; the [README](README.md) says what it does and
what it does not.

## Good first contributions

- **Something that works in Docker and fails here.** A Dockerfile, an image,
  a Compose file, a `docker` CLI command against `rustainer serve`. That is a
  bug: open an issue with the exact command and output, or fix it.
- **A Docker API endpoint that answers 501.** They are listed at the top of
  [`crates/api/src/docker.rs`](crates/api/src/docker.rs).
- **Anything under "What it does not do"** in the README.
- **Running the stage tests on your distribution** and reporting what fails.

## Building and testing

```sh
cargo build --release
cargo fmt --all --check && cargo clippy --all-targets -- -D warnings && cargo test
sudo RUSTAINER_BIN=$PWD/target/release/rustainer bash scripts/stage2-success-test.sh
```

Linux with cgroup v2 is required for anything that starts a container. On
macOS or Windows, run the tests in a privileged Linux container or a VM (the
README shows how).

Every feature lands with assertions in a `scripts/stage*-success-test.sh`
that read state back from inside the container. CI runs all stages, as root
and unprivileged; a pull request merges when all of it is green.

## Ground rules

- `cargo fmt` and `cargo clippy -D warnings` clean.
- No async runtime and no extra threads in the code path that starts a
  container: `clone3` needs a single-threaded caller. CI enforces it.
- Say what a change does not do. An honest limit in the docs beats a
  silent one.
- Open an issue first for anything large, so we agree on direction.

## Security

For anything about isolation boundaries or privilege escalation, see
[`SECURITY.md`](SECURITY.md) rather than opening a public issue.
