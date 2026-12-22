# Running the tests

The tests start thousands of `git` processes and build hundreds of
temporary repositories, which can saturate a laptop (more so under an
endpoint scanner that inspects every process start and file).

- On a laptop, run one file at a time: `cargo test --test store`, `cargo test --lib`.
- `.cargo/config.toml` caps test threads at 2; set `RUST_TEST_THREADS` to override.
- Tests that fan out on their own are `#[ignore = "heavy"]`. Run everything,
  as CI does, with `cargo test -- --include-ignored`.
- `BITGIT_TEST_EXPECT_COW=1` (set by CI on APFS) fails copy-on-write tests whose probe says no, instead of skipping them.
- CI's Linux job also reruns the copy-on-write tests with `TMPDIR` on a loop-mounted btrfs
  (see `ci.yml`). `scripts/linux-check.sh` covers only the no-reflink fallback; to repeat the
  btrfs run on a Linux machine, mount btrfs and run `BITGIT_TEST_EXPECT_COW=1 TMPDIR=<mount> cargo test --test taskclone`.
