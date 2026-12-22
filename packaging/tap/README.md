# gq-guo/homebrew-tap

Homebrew formulae for [bitgit](https://github.com/gq-guo/bitgit).

```bash
brew install gq-guo/tap/bitgit
```

If Homebrew says `Refusing to load formula ... from untrusted tap`, run `brew trust gq-guo/tap` and install again.

The formula installs the prebuilt binary for your platform (macOS or Linux, arm64 or x86_64); it does not need Rust.

`Formula/bitgit.rb` is not edited by hand. Each bitgit release publishes it as the Release asset `bitgit.rb`, and the workflow `.github/workflows/update.yml` copies it here within about an hour, after checking it is valid Ruby, defines `class Bitgit`, downloads only from that Release and has the release's version. Run the workflow by hand to pick up a release at once.

GitHub disables scheduled workflows in a public repository after 60 days without activity, and this repository only gets commits when bitgit releases. After publishing a release, the bitgit maintainer runs:

```bash
gh workflow enable update.yml -R gq-guo/homebrew-tap
gh workflow run update.yml -R gq-guo/homebrew-tap
```

(`enable` may report an error when the workflow is already enabled; that is fine.)
