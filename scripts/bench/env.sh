# Source me: isolated environment for bitgit benchmarks and stress tests.
# Usage: W=/some/dir BG=/path/to/bitgit . scripts/bench/env.sh
# Nothing here touches ~/.bitgit, ~/.gitconfig or the network.
: "${W:?set W to a scratch directory on the same volume as BITGIT_HOME}"
: "${BG:?set BG to the bitgit binary under test}"
mkdir -p "$W"
export BITGIT_HOME="$W/home"
export BITGIT_NO_UPDATE_CHECK=1
export GIT_CONFIG_GLOBAL="$W/gitconfig"
export GIT_TERMINAL_PROMPT=0
if [ ! -f "$GIT_CONFIG_GLOBAL" ]; then
  git config --global user.name bench
  git config --global user.email bench@example.invalid
  git config --global init.defaultBranch main
  git config --global commit.gpgsign false
  git config --global tag.gpgsign false
fi
# the bitgit under test must be named bitgit (rm-trash refuses other names);
# always call it as "$BG": bitgit records the path it was started by.
case "$BG" in /*) ;; *) echo "BG must be an absolute path" >&2; return 1 ;; esac
[ -x "$BG" ] || { echo "no executable $BG" >&2; return 1; }
case "$(basename "$BG")" in bitgit) ;; *) echo "BG must be named bitgit" >&2; return 1 ;; esac
export PATH="$(dirname "$BG"):$W/fakebin:$PATH"
mkdir -p "$W/fakebin"
# fake gh for done --pr: never talks to GitHub
cat > "$W/fakebin/gh" <<'GH'
#!/bin/sh
# FAKE_GH_DELAY: seconds each pr call takes (a real one is ~2.5-3 s)
case "$1" in pr) sleep "${FAKE_GH_DELAY:-0}" ;; esac
case "$1 $2" in
  "--version "*) echo "gh version 0.0.0-fake" ;;
  "pr create") echo "https://github.com/bench/fake/pull/1" ;;
  "pr list") echo "[]" ;;
  *) echo "fake gh: $*" >&2; exit 1 ;;
esac
GH
chmod +x "$W/fakebin/gh"
