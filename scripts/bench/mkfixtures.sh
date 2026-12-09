#!/usr/bin/env bash
# Build the benchmark fixtures under $W (see env.sh):
#   $W/remotes/{small,medium,large}.git      bare "GitHub" remotes
#   $W/remotes/m{01..20}.git                 copies of medium (distinct repo ids)
#   $W/proj-{small,medium,large}/             one-repo projects
#   $W/proj-5/, $W/proj-20/                   5- and 20-repo projects (medium copies)
# Sizes: small 50 files/20 commits, medium 5000/3000, large 100000/300.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
. "$here/env.sh"
mk() { # name files commits
  local d="$W/remotes/$1.git"
  [ -d "$d" ] && return
  git init -q --bare "$d"
  python3 "$here/mkrepo.py" "$2" "$3" | git -C "$d" fast-import --quiet
  git -C "$d" repack -adq
  echo "$1: $(git -C "$d" count-objects -vH | grep size-pack)" >&2
}
mkdir -p "$W/remotes"
mk small 50 20
mk medium 5000 3000
mk large 100000 300
for i in $(seq -w 1 20); do
  [ -d "$W/remotes/m$i.git" ] || cp -cR "$W/remotes/medium.git" "$W/remotes/m$i.git"
done
proj() { # dir repo-names...
  local p=$W/$1; shift
  [ -f "$p/.bitgit.toml" ] && return
  mkdir -p "$p"
  { echo '[project]'; echo "name = \"$(basename "$p")\""
    for r in "$@"; do printf '\n[[repo]]\nname = "%s"\nurl = "%s"\n' "$r" "$W/remotes/$r.git"; done
  } > "$p/.bitgit.toml"
}
proj proj-small small
proj proj-medium medium
proj proj-large large
proj proj-5 $(for i in 1 2 3 4 5; do printf "m%02d\n" $i; done)
proj proj-20 $(for i in $(seq -w 1 20); do echo m$i; done)
# proj-pr: a github.com URL rewritten to the local medium remote, so that
# done --pr (with the fake gh from env.sh) runs fully offline.
git config --global "url.$W/remotes/pr.git.insteadOf" https://github.com/bench/pr
[ -d "$W/remotes/pr.git" ] || cp -cR "$W/remotes/medium.git" "$W/remotes/pr.git"
if [ ! -f "$W/proj-pr/.bitgit.toml" ]; then
  mkdir -p "$W/proj-pr"
  printf '[project]\nname = "proj-pr"\n\n[[repo]]\nname = "pr"\nurl = "https://github.com/bench/pr"\n' > "$W/proj-pr/.bitgit.toml"
fi
# proj-pr5: five such repos, for done --pr across repos
for i in 1 2 3 4 5; do
  git config --global "url.$W/remotes/pr$i.git.insteadOf" "https://github.com/bench/pr$i"
  [ -d "$W/remotes/pr$i.git" ] || cp -cR "$W/remotes/medium.git" "$W/remotes/pr$i.git"
done
if [ ! -f "$W/proj-pr5/.bitgit.toml" ]; then
  mkdir -p "$W/proj-pr5"
  { printf '[project]\nname = "proj-pr5"\n'
    for i in 1 2 3 4 5; do printf '\n[[repo]]\nname = "pr%s"\nurl = "https://github.com/bench/pr%s"\n' $i $i; done
  } > "$W/proj-pr5/.bitgit.toml"
fi
