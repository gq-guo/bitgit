# <img src="docs/icon.svg" width="40" height="40" alt="" align="absmiddle"> bitgit

[English](README.md) | 简体中文 | **[使用文档](https://gq-guo.github.io/bitgit/zh/)**

bitgit 给每个开发任务建一套独立的 git clone，用来代替"每个任务一个 `git worktree`"或"每个任务完整 clone 一次"。

- 和 worktree 比：每个任务是真正独立的 clone，stash、分支、config、hooks 互不影响，第二个任务也能 `git checkout main`。
- 和完整 clone 比：每个 repo 全局只有一份对象库，任务 clone 用 APFS clonefile / Linux reflink 写时复制，建一个约 2 秒、约 2MB；`git fetch` 自动走本地缓存，网络只拉增量。

任务目录里每个 repo 都是普通 clone，`git` 和 `gh` 照常用。

## 安装

四种方式任选一种，只支持 macOS 和 Linux。预编译包（Homebrew 也用它）覆盖这些平台：

| 平台 | 目标 |
| --- | --- |
| macOS 11 或更新，Apple 芯片 | `aarch64-apple-darwin` |
| macOS 10.12 或更新，Intel | `x86_64-apple-darwin` |
| Linux arm64，glibc 2.35 或更新（如 Ubuntu 22.04、Debian 12） | `aarch64-unknown-linux-gnu` |
| Linux x86_64，glibc 2.35 或更新 | `x86_64-unknown-linux-gnu` |

Homebrew（tap 是 [`gq-guo/homebrew-tap`](https://github.com/gq-guo/homebrew-tap)）装的是预编译二进制，不需要 Rust：

```bash
brew install gq-guo/tap/bitgit
```

Homebrew 提示 `Refusing to load formula ... from untrusted tap` 时，先运行 `brew trust gq-guo/tap`，再装一次。

从 [Releases](https://github.com/gq-guo/bitgit/releases) 下载预编译包，用 `SHA256SUMS` 校验：

```bash
tag=$(curl -fsSLI -o /dev/null -w '%{url_effective}' https://github.com/gq-guo/bitgit/releases/latest); tag=${tag##*/}
target=aarch64-apple-darwin                          # 换成上表里你的平台
curl -fsSLO "https://github.com/gq-guo/bitgit/releases/download/$tag/bitgit-$tag-$target.tar.gz"
curl -fsSLO "https://github.com/gq-guo/bitgit/releases/download/$tag/SHA256SUMS"
shasum -a 256 -c --ignore-missing SHA256SUMS         # 或：sha256sum -c --ignore-missing SHA256SUMS
tar -xzf "bitgit-$tag-$target.tar.gz"
mkdir -p ~/.local/bin && install -m 755 "bitgit-$tag-$target/bitgit" ~/.local/bin/   # PATH 里任一目录
```

包里还有 `LICENSE`、两份 README 和 `skills/`。macOS 上用浏览器下载的包会被隔离，第一次运行前执行 `xattr -d com.apple.quarantine bitgit`。

cargo（需要 Rust 1.89 或更新），`tag` 取自上面第一行：

```bash
cargo install --locked --git https://github.com/gq-guo/bitgit --tag "$tag"
```

从源码：

```bash
git clone https://github.com/gq-guo/bitgit && cd bitgit
cargo install --locked --path .
```

`bitgit --version` 看装的是哪个版本、由哪个提交构建，如 `bitgit 0.0.8 (abc1234 2026-01-01)`；检出有未提交改动时带 `-dirty`。

给 AI agent 用：bitgit 自带一个 skill，`skills/bitgit`（Agent Skills 格式的 `SKILL.md`），二进制里也带着一份。`bitgit skill install` 把它写进你的 agent 会读的 skills 目录，agent 在有 `.bitgit.toml` 的项目里就会用 bitgit 建任务：

| skills 目录 | 哪些 agent 会读 |
|---|---|
| `~/.claude/skills/` | Claude Code |
| `~/.agents/skills/` | Codex、GitHub Copilot CLI、Cursor / Grok Build、OpenCode |
| `~/.gemini/config/skills/` | Google Antigravity |

```bash
bitgit skill install                           # 装进上表中已存在的每个目录
bitgit skill install --dir ~/.copilot/skills   # 或装进指定的目录（不存在就建）
```

`bitgit doctor` 会报出与当前 bitgit 不一致的副本，`bitgit upgrade` 会刷新这三个目录里的副本（其他目录升级后重跑 `skill install --dir`）。也可以改用链接，它跟着源文件走，`skill install` 不动链接：`ln -sfn "$(brew --prefix)/share/bitgit/skills/bitgit" ~/.claude/skills/bitgit`（在解压的包或源码目录里用 `"$PWD/skills/bitgit"`）。

[给 AI agent 用](https://gq-guo.github.io/bitgit/zh/#agents)列出了每个 agent 自己的目录，以及不支持 skill 的 agent 怎么办。

要求：

- git 2.36 或更新。
- `BITGIT_HOME`（默认 `~/.bitgit`）和项目目录在同一个卷上。
- 文件系统支持写时复制：macOS APFS，或 Linux 上支持 reflink 的文件系统（btrfs 实测可用）。不支持时（如 ext4）也能用，但每个任务会多一份工作区文件，`setup` 命令不会执行，`doctor` 报 `warn`。
- `done --pr` 需要已登录的 `gh`。
- 远端是 ssh 时，bitgit 自己的 fetch 和 push 用 `BatchMode=yes` 运行 ssh，并在 60 秒内共用一条连接：带密码的密钥要放进 ssh-agent。`BITGIT_SSH_MUX=0` 两者都关；你自己设的 `core.sshCommand`、`GIT_SSH` 或 `GIT_SSH_COMMAND` 不受影响。

`bitgit doctor` 检查 git、`BITGIT_HOME` 所在的文件系统和卷，以及 `gh` 是否在 PATH 上、是否已登录（`gh auth status`）。在 `bitgit init` 或第一次 `bitgit run` 建出 `BITGIT_HOME` 之前，它在将来放 `BITGIT_HOME` 的目录里探测写时复制和硬链接；同卷检查要等登记了项目才做。密钥在不在 ssh-agent 里（`ssh-add -l`），它不查。装好后跑一次，`bitgit init` 之后再跑一次：

```console
$ bitgit doctor
ok    bitgit: bitgit 0.0.8 (abc1234 2026-01-01) [/Users/x/src/bitgit]
ok    git: git version 2.56.0
ok    filesystem: copy-on-write supported [/Users/x/.bitgit/templates]
ok    filesystem: hard links work [/Users/x/.bitgit]
ok    volume: 1 registered project(s) on the volume of BITGIT_HOME
ok    uploadpack: 5 template(s) and task clone(s) point to an existing bitgit
ok    template-config: 3 template(s) configured
ok    residue: no leftovers
ok    gh: gh found, logged in [/usr/local/bin/gh]
ok    update: 0.0.8 is the latest release (checked less than an hour ago)
```

## 快速开始

假设项目目录 `~/work/shop` 下已经有 `api`、`web` 两个 clone。

1. 生成清单（只扫描第一层的 clone，不联网）：

   ```console
   $ cd ~/work/shop
   $ bitgit init
   wrote /Users/x/work/shop/.bitgit.toml
     api  https://github.com/acme/api.git
     web  https://github.com/acme/web.git
   ```

2. 建任务。第一行是任务目录，之后每个 repo 一行：名字、分支、起点提交、路径。

   ```console
   $ bitgit run PROJ-70
   /Users/x/work/shop/.agents/PROJ-70
     api  agent/PROJ-70  7a93866e09cb  /Users/x/work/shop/.agents/PROJ-70/api
     web  agent/PROJ-70  011bf34ad23b  /Users/x/work/shop/.agents/PROJ-70/web
   ```

   重复执行是安全的：任务已存在时输出 `bitgit: resuming task PROJ-70` 和同样的目录。

3. 进去改代码、提交，和平常一样：

   ```console
   $ cd .agents/PROJ-70/api
   $ git commit -qam "fix: retry limit"
   ```

4. 推送、开 PR、删除任务目录：

   ```console
   $ cd ~/work/shop
   $ bitgit done PROJ-70 --pr
   pull requests:
     api  created  https://github.com/acme/api/pull/1
     web  skipped  (no commits ahead of base)
   deleted /Users/x/work/shop/.agents/PROJ-70
   manifest archived to /Users/x/.bitgit/archive/shop-c54024b3-PROJ-70-20260101T102238.json
   ```

   只想推送不开 PR 用 `--push`；已经自己推送过就直接 `bitgit done PROJ-70`。

   有东西会丢时 `done` 什么都不删，`hint:` 行是下一步该执行的命令（被 git 忽略的文件不在检查之列，会随任务一起删掉）：

   ```console
   $ bitgit done PROJ-70
   bitgit: task PROJ-70: api would lose work; nothing deleted
   hint: bitgit done PROJ-70 --push (or --pr to open a pull request)
   /Users/x/work/shop/.agents/PROJ-70/api:
     unpushed commits (1):
       agent/PROJ-70:
         5fe7e0cb49d5 fix: retry limit
   ```

## 了解更多

其余内容都在[使用文档](https://gq-guo.github.io/bitgit/zh/)里：

- [常见场景](https://gq-guo.github.io/bitgit/zh/#tasks)：只取部分 repo、自定分支名、从别的 base 起（`--ref` 和 `refs` 别名）、给已开的 PR 追加提交、放弃任务、多个任务并行。
- [`done` 的安全检查](https://gq-guo.github.io/bitgit/zh/#done)：什么会被拦、每种提示怎么处理、`--push` 绝不推什么。
- [配置](https://gq-guo.github.io/bitgit/zh/#config)：`.bitgit.toml` 的每个字段、`[pr] title_prefix`、`setup`、`sparse`、全局设置。
- [维护](https://gq-guo.github.io/bitgit/zh/#maintenance)：`status`、`sync`、`gc`、`doctor`、`upgrade`、关闭更新检测、常见报错。
- [给 AI agent 用](https://gq-guo.github.io/bitgit/zh/#agents)：自带的 skill、怎么安装、agent 会怎么用。
- [工作原理](https://gq-guo.github.io/bitgit/zh/#how)（[架构图](docs/architecture.svg)）和[已知限制](https://gq-guo.github.io/bitgit/zh/#limits)。

## 许可证

[MIT](LICENSE)
