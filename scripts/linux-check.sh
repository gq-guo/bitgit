#!/usr/bin/env bash
# Runs bitgit's checks on Linux inside the official `rust` Docker image.
#
#   scripts/linux-check.sh [image]        # default image: rust:1.99
#
# The repo is mounted read-only; build output and the cargo registry live in
# the Docker volume `bitgit-linux-cache` (never in the macOS `target/`).
# Tests run as an unprivileged user (root would bypass the permission checks
# some tests rely on), twice on the volume and once more for the clone tests
# on a tmpfs, which cannot reflink, so the hard-link fallback is exercised.
set -euo pipefail
repo=$(cd "$(dirname "$0")/.." && pwd)
image=${1:-rust:1.99}

docker volume create bitgit-linux-cache >/dev/null
exec docker run --rm \
  -v "$repo":/src:ro \
  -v bitgit-linux-cache:/cache \
  --tmpfs /tm:exec,size=2g,mode=1777 \
  -w /src "$image" bash -euo pipefail -c '
rustup component add clippy rustfmt >/dev/null 2>&1
id tester >/dev/null 2>&1 || useradd -m -u 1000 tester
mkdir -p /cache/cargo /cache/target /cache/tmp
chown tester /cache /cache/cargo /cache/target /cache/tmp
as_tester() {
  setpriv --reuid=tester --regid=tester --init-groups \
    env HOME=/home/tester CARGO_HOME=/cache/cargo CARGO_TARGET_DIR=/cache/target \
    PATH="$PATH" RUSTUP_HOME="$RUSTUP_HOME" "$@"
}
echo "== $(rustc --version), $(git --version), kernel $(uname -r)"
echo "== filesystems: /cache $(stat -f -c %T /cache), /tm $(stat -f -c %T /tm)"
as_tester cargo fmt --check
as_tester cargo clippy --locked --all-targets -- -D warnings
for round in 1 2; do
  echo "== cargo test, round $round (TMPDIR on $(stat -f -c %T /cache/tmp))"
  as_tester env TMPDIR=/cache/tmp cargo test --locked
done
echo "== clone tests on tmpfs (no reflink: hard-link fallback)"
as_tester env TMPDIR=/tm cargo test --locked --no-fail-fast --lib --test taskclone --test e2e \
  -- --nocapture 2>&1 | grep -E "^test result|skipping|FAILED|panicked" || true
as_tester env TMPDIR=/tm cargo test --locked --lib --test taskclone --test e2e -q
'
