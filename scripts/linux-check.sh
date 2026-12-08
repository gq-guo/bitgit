#!/usr/bin/env bash
# Runs bitgit's checks on Linux in Docker.
#
#   scripts/linux-check.sh [image]        # default image: rust:1.99
#   scripts/linux-check.sh runner         # like GitHub's ubuntu-22.04 runner
#
# The repo is mounted read-only; build output and the cargo registry live in
# the Docker volume `bitgit-linux-cache` (never in the macOS `target/`).
# Tests run as an unprivileged user (root would bypass the permission checks
# some tests rely on), twice on the volume and once more, all of them, on a
# tmpfs, which cannot reflink: no templates, the `clone --local` fallback.
set -euo pipefail
repo=$(cd "$(dirname "$0")/.." && pwd)
image=${1:-rust:1.99}

# runner: ubuntu:22.04 with git from the git-core PPA and gh at /usr/bin/gh
# (as on GitHub's runner image), the release workflow's Rust version, a
# non-root user, and the sources copied into the container's own overlay
# filesystem (no reflink). All tests run, failures do not stop the run.
if [[ $image == runner ]]; then
  toolchain=$(sed -n 's/^  RUST_TOOLCHAIN: "\(.*\)"$/\1/p' "$repo/.github/workflows/release.yml")
  [[ -n $toolchain ]] || { echo "error: no RUST_TOOLCHAIN in release.yml" >&2; exit 1; }
  tag=bitgit-runner-2204:$toolchain
  docker build -q -t "$tag" --build-arg "RUST_TOOLCHAIN=$toolchain" - > /dev/null <<'DOCKERFILE'
FROM ubuntu:22.04
ARG RUST_TOOLCHAIN
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl gcc libc6-dev gpg-agent software-properties-common gh \
 && add-apt-repository -y ppa:git-core/ppa \
 && apt-get install -y --no-install-recommends git \
 && rm -rf /var/lib/apt/lists/*
RUN useradd -m -u 1001 runner
USER runner
ENV PATH=/home/runner/.cargo/bin:$PATH
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
  | sh -s -- -y --no-modify-path --profile minimal --default-toolchain "$RUST_TOOLCHAIN"
DOCKERFILE
  exec docker run --rm -v "$repo":/src:ro "$tag" bash -euo pipefail -c '
mkdir ~/bitgit
tar -C /src --exclude=./target --exclude=./.git -cf - . | tar -C ~/bitgit -xf -
cd ~/bitgit
echo "== $(id -un) (uid $(id -u)), $(rustc --version), $(git --version), gh at $(command -v gh)"
echo "== filesystems: $(stat -f -c %T .) for the build, $(stat -f -c %T "${TMPDIR:-/tmp}") for temp files"
cargo test --locked --no-fail-fast
'
fi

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
echo "== cargo test on tmpfs (no reflink: no templates, clone --local fallback)"
as_tester env TMPDIR=/tm cargo test --locked --no-fail-fast -- --nocapture 2>&1 \
  | grep -E "^test result|skipping|FAILED|panicked" || true
as_tester env TMPDIR=/tm cargo test --locked -q
'
