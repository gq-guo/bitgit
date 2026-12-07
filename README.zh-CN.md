# bitgit

[English](README.md) | 简体中文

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

`bitgit --version` 看装的是哪个版本、由哪个提交构建，如 `bitgit 0.0.1 (abc1234 2026-01-01)`；检出有未提交改动时带 `-dirty`。

给 Claude Code 用：把 `skills/bitgit` 链接到 `~/.claude/skills/bitgit`，agent 在有 `.bitgit.toml` 的项目里就会用 bitgit 建任务。Homebrew 装的在 `$(brew --prefix)/share/bitgit/skills/bitgit`：

```bash
mkdir -p ~/.claude/skills
ln -sfn "$(brew --prefix)/share/bitgit/skills/bitgit" ~/.claude/skills/bitgit   # Homebrew
ln -sfn "$PWD/skills/bitgit" ~/.claude/skills/bitgit                          # 源码目录里执行
```

要求（`bitgit doctor` 会逐项检查）：

- git 2.36 或更新。
- `BITGIT_HOME`（默认 `~/.bitgit`）和项目目录在同一个卷上。
- 文件系统支持写时复制：macOS APFS，或 Linux 上支持 reflink 的文件系统（btrfs 实测可用）。不支持时（如 ext4）也能用，但每个任务会多一份工作区文件，`doctor` 报 `warn`。
- `done --pr` 需要已登录的 `gh`。

装好后跑一次：

```console
$ bitgit doctor
ok    git: git version 2.56.0
ok    filesystem: copy-on-write supported [~/.bitgit/templates]
ok    filesystem: hard links work [~/.bitgit]
ok    volume: 1 registered project(s) on the volume of BITGIT_HOME
ok    uploadpack: 4 template(s) and task clone(s) point to an existing bitgit
ok    template-config: 2 template(s) configured
ok    residue: no leftovers
ok    gh: gh found [/opt/homebrew/bin/gh]
ok    update: 0.0.1 is the latest release (checked 2h ago)
```

## 快速开始

假设项目目录 `~/work/acme` 下已经有 `api`、`web` 两个 clone。

1. 生成清单（只扫描第一层的 clone，不联网）：

   ```console
   $ cd ~/work/acme
   $ bitgit init
   wrote ~/work/acme/.bitgit.toml
     api  https://github.com/acme/api.git
     web  https://github.com/acme/web.git
   ```

2. 建任务。第一行是任务目录，之后每个 repo 一行：名字、分支、起点 sha、路径。

   ```console
   $ bitgit run PROJ-70
   ~/work/acme/.agents/PROJ-70
     api  agent/PROJ-70  1111111aaaaa  ~/work/acme/.agents/PROJ-70/api
     web  agent/PROJ-70  2222222bbbbb  ~/work/acme/.agents/PROJ-70/web
   ```

   重复执行是安全的：任务已存在时输出 `bitgit: resuming task PROJ-70` 和同样的目录。

3. 进去改代码、提交，和平常一样：

   ```console
   $ cd .agents/PROJ-70/api
   $ git commit -am "fix: retry limit"
   ```

4. 推送、开 PR、删除任务目录：

   ```console
   $ bitgit done PROJ-70 --pr
   pull requests:
     api  created  https://github.com/acme/api/pull/1
     web  skipped  (no commits ahead of base)
   deleted ~/work/acme/.agents/PROJ-70
   manifest archived to ~/.bitgit/archive/acme-0123abcd-PROJ-70-20260101T120000.json
   ```

   只想推送不开 PR 用 `--push`；已经自己推送过就直接 `bitgit done PROJ-70`。

   `done` 联网（问远端、推送、查或开 PR）时在 stderr 打等待行，stdout 不变。终端里是一行原地刷新的转动标记和已等秒数；不是终端（agent、管道、CI）时每步一行开始、一行结束，纯文本，例如：

   ```text
   bitgit: checking api: git@github.com:acme/api.git
   bitgit: checking api: git@github.com:acme/api.git: done in 2.0s
   bitgit: pushing api: feat/PROJ-72-retry
   bitgit: pushing api: feat/PROJ-72-retry: done in 3.0s
   bitgit: looking up open pull requests for api: feat/PROJ-72-retry
   bitgit: looking up open pull requests for api: feat/PROJ-72-retry: done in 1.0s
   ```

## 常见场景

只取部分 repo，之后再加：

```bash
bitgit run PROJ-71 --repo api
bitgit run PROJ-71 --repo web      # 往已有任务里加 web，沿用原来的分支名
```

自定分支名（默认是 `agent/<task>`）：

```bash
bitgit run PROJ-72 -b feat/PROJ-72-retry --repo api
```

从别的 base 起（默认是 `.bitgit.toml` 的 `ref`，没写时是远端默认分支）：

```bash
bitgit run PROJ-74 --ref testing
```

各 repo 的基线分支名不同时，在 `.bitgit.toml` 里给 repo 加别名，`--ref testing` 在这个 repo 就用 `staging`；`done --pr` 的 PR base 也跟着用它：

```toml
[[repo]]
name = "web"
url = "https://github.com/acme/web.git"
refs = { testing = "staging" }
```

给已开的 PR 追加提交：用新任务名，`-b` 给 PR 的分支，不要加 `--ref`。看到 `continuing origin/...` 才算接上了：

```console
$ bitgit run PROJ-72-r2 -b feat/PROJ-72-retry --repo api
bitgit: api: continuing origin/feat/PROJ-72-retry (3333333ccccc)
~/work/acme/.agents/PROJ-72-r2
  api  feat/PROJ-72-retry  3333333ccccc  ~/work/acme/.agents/PROJ-72-r2/api
$ # ... 改、提交 ...
$ bitgit done PROJ-72-r2 --pr
pull requests:
  api  existing  https://github.com/acme/api/pull/7
deleted ~/work/acme/.agents/PROJ-72-r2
manifest archived to ~/.bitgit/archive/acme-0123abcd-PROJ-72-r2-20260101T123000.json
```

PR 的 base 不是默认分支（比如当初用 `--ref testing` 开的）也这样做：`done --pr` 按分支查 open 的 PR，不看 base，查到就报 `existing`，不会另开一个。分支有多个 open PR 时每个一行，都追加上了：

```text
pull requests:
  api  existing  https://github.com/acme/api/pull/3
  api  existing  https://github.com/acme/api/pull/4
```

分支是别处刚手工 `git push` 的，30 秒内要接着改就加 `--fresh`。

放弃任务（先列出会丢的提交和文件，再删除）：

```bash
bitgit done PROJ-77 --discard
```

## `done` 的安全规则

`done` 只看内容，不看分支名。以下任一情况都会拦住，什么都不删，退出码 1：

- 有未提交或未跟踪的文件。
- 有不在远端的提交（任何分支、tag、游离 HEAD）。
- stash 非空。
- 有进行中的 rebase、merge、cherry-pick 等。
- 有额外的 linked worktree。

多 repo 任务全有或全无：一个 repo 不通过，所有 repo 都保留。被拦时第二行（`hint:`）是下一步该跑的命令，例如：

```console
$ bitgit done PROJ-70
bitgit: task PROJ-70: api would lose work; nothing deleted
hint: bitgit done PROJ-70 --push (or --pr to open a pull request)
~/work/acme/.agents/PROJ-70/api:
  unpushed commits (1):
    agent/PROJ-70:
      4444444ddddd fix: retry limit
```

`--push` 把有未推送提交的分支推到 `origin` 上的同名分支，以下分支绝不推：

- 远端默认分支。
- 任务的 base（`--ref` 或 `.bitgit.toml` 的 `ref`）。
- `refs` 别名指向的分支。
- 远端已有、但不是这个 clone 推过的分支（别人的分支）。例外是 `run -b` 接上的分支，只要是快进就推。
- 非快进的推送。

只要有一个分支不能推，或者有推送解决不了的内容（未提交文件、stash），就一个都不推。bitgit 从不 force push。

## `.bitgit.toml`

```toml
[project]
name = "acme"                              # 项目名

[[repo]]
name = "api"                               # 任务目录里的目录名
url = "git@github.com:acme/api.git"        # 远端地址，push 和开 PR 用它
ref = "main"                               # 可选：默认 base；也可以是 "sha:<sha>" 或 "tag:v2.3"；省略 = 远端默认分支
refs = { testing = "staging" }         # 可选：run --ref testing 在这个 repo 用 staging
sparse = ["src/server"]                  # 可选：sparse-checkout（cone 模式，只能写目录）
setup = "pnpm install --frozen-lockfile"   # 可选：在模板里执行一次，任务 clone 直接带上产物

[[repo]]
name = "web"
url = "git@github.com:acme/web.git"

[task]
branch_prefix = "agent"                    # 可选：默认分支名 <branch_prefix>/<task>，默认 agent

[pr]
title_prefix = { testing = "[WIP] " }       # 可选：done --pr 新建 PR 的标题前缀
```

`[pr] title_prefix` 给合到某个 base 的新 PR 标题加固定前缀，不配时标题不变。键匹配任务的 `--ref` 名字，或这次 PR 的 base 分支名（没给 `--ref` 时是默认分支）；值加在 `gh pr create --fill` 算出的标题前面，已经带了就不重复加。正文仍由 `--fill` 生成，已存在的 PR 不改标题。

`setup` 只适合与路径无关的产物（如 `node_modules`）；`.venv` 这类含绝对路径的目录不要放进去，在任务 clone 里自己装。

## 维护命令

- `bitgit status [<task>]`：列出任务、Store 和模板。
- `bitgit status --metrics`：加上磁盘、任务启动耗时、fetch 次数等统计。
- `bitgit sync`：刷新项目内所有 Store 和模板，适合放进 cron / launchd 预热。
- `bitgit gc`：增量重打包、重建模板、清理中断留下的残留目录。
- `bitgit doctor [--fix]`：检查环境；`--fix` 修正 bitgit 二进制移动后失效的路径和模板配置。
- `bitgit upgrade [--check]`：查最新版本并升级（见"更新"）。

`run`、`status`、`gc`、`doctor` 支持 `--json`；`done` 只在带 `--pr` 时支持。

## 已知限制

- fork 来的 PR 用 `gh pr checkout <n>` 取不到（本地缓存不拉 `refs/pull/*`），同仓库分支的 PR 正常。fork PR 这样取（设了上游，`git pull` 和 `done` 都能用）：

  ```bash
  url=$(git remote get-url --push origin)
  git fetch "$url" refs/pull/<n>/head:pr-<n>
  git config branch.pr-<n>.remote "$url"
  git config branch.pr-<n>.merge refs/pull/<n>/head
  git switch pr-<n>
  ```

- 任务 clone 不带依赖环境（`.venv`、`node_modules` 等），除非在 `setup` 里配了；需要时按 repo 自己的方式安装。
- `BITGIT_HOME` 和项目不在同一个卷时 `run` 直接报错，按提示 `export BITGIT_HOME=<项目所在卷>/.bitgit`。外接盘、容器挂载目录、NFS、tmpfs 上的项目都会撞上。
- `git remote get-url origin` 返回本地缓存路径，GitHub 地址在 `git remote get-url --push origin`。不要再加名为 `upstream` / `github` 的 remote，会让 `gh pr create --fill` 和 `done --pr` 失败。
- `git fetch` 最多有 30 秒延迟（缓存的保鲜时间）；要立刻拿到别人刚推的提交，先跑 `bitgit sync` 再 `git fetch`。`run --fresh` 只对新建的任务或新加的 repo 有效，对已建好的任务不刷新。
- `--pr` 只支持 github.com，不支持 GitHub Enterprise，不设 draft、reviewer、label，标题正文由 `gh pr create --fill` 从提交信息生成（`[pr] title_prefix` 只加标题前缀）。PR 正文要有特定内容（署名行、模板）时，在 `done --pr` 之后用 `gh pr edit <url> --body ...` 补，URL 在 `done --pr` 的输出里。只支持 macOS 和 Linux。

## 更新

bitgit 每天最多一次在后台（脱离的子进程，不拖慢命令）用 `git ls-remote --tags` 查公开仓库的 `v*` tag，除此之外不发送任何东西，查不到就安静地等下一天。知道有新版本时，`run` 和 `done` 结束时在 stderr 多打一行（同一版本每天最多一次，stdout 和 `--json` 不变）：

```text
bitgit: 0.0.2 is available (you have 0.0.1); run: bitgit upgrade
```

`bitgit doctor` 里的 `update` 一行总能看到当前状态。

```console
$ bitgit upgrade --check          # 现在就查一次，只报告
current  0.0.1 (abc1234 2026-01-01)
latest   0.0.2
install  Homebrew (/opt/homebrew/Cellar/bitgit/0.0.1/bin/bitgit)
upgrade  brew upgrade bitgit
$ bitgit upgrade                  # 按安装方式升级：brew upgrade，或 cargo install
```

`upgrade` 先打印要运行的命令再运行；从源码目录装的，源码目录没有新提交时它只提示先 `git pull`。手动装的预编译包它不升级，只报告新版本，照原样下载新包即可。升级后它自动跑一次 `bitgit doctor --fix`，让已有任务 clone 里记的 bitgit 路径继续有效。

关掉检测和提示（`bitgit upgrade` 仍可手动用）：

```bash
export BITGIT_NO_UPDATE_CHECK=1
```

或在 `~/.bitgit/config.toml` 里：

```toml
[update]
check = false
```

## 架构

![bitgit 架构图](docs/architecture.svg)

- 每个 repo 全局只有一个 bare Store（在 `~/.bitgit/stores/`）：它是唯一从 GitHub 取数据的地方，只拉分支和 tag；取数据时加锁，同一时刻只有一个进程在写。
- 每个 repo 有一个热模板：从 Store 用硬链接 clone 出来并 checkout 好，可以先跑一次 `setup` 装好依赖。
- `bitgit run` 用写时复制（APFS clonefile / Linux reflink）把模板复制成任务 clone，之后被改动的文件才占新空间；不支持写时复制时退回 `clone --local`，对象仍是硬链接。
- 任务 clone 的 `origin` fetch 地址是本地 Store，并配了 `remote.origin.uploadpack = bitgit upload-pack`：clone 里的 `git fetch` / `git pull` 让 Store 在 30 秒保鲜期过后先从 GitHub 取一次增量，再从 Store 读；多个任务同时 fetch 只发一次网络请求。
- `git push` 走 push 地址，直连 GitHub，不经过 Store；`gh` 也靠 push 地址认出仓库。
- `bitgit done` 先逐 repo 检查会不会丢东西，再按需推送、开 PR，并把推上去的分支记进 Store；最后把任务目录改名，交给后台进程删除，命令立即返回。
- `bitgit gc` 做增量重打包、重建模板、清理残留；`bitgit doctor` 检查环境并修正失效的路径；后台每天最多查一次新版本。

## 许可证

[MIT](LICENSE)
