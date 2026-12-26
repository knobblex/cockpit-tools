# Release Process

第 1–8 节描述上游 release workflow；本 Fork 的同步和发布见[第 9 节](#upstream-sync)。行为以对应 workflow 和 `scripts/release/` 下的脚本为准；如果两者与本文不一致，应先修正文档或 workflow，再发版。

## 共享开发工作区

- **固定入口。** 本机开发、修复和发版统一使用 `/private/var/www/antigravity-cockpit-tools` 的本地 `main`。每个会话首次写入或发版前，用 `git rev-parse --show-toplevel` 和 `git branch --show-current` 核对。工作区或分支变化后，在下一次写入前重新核对。切到其他开发分支、新建或使用其他工作树，仅在用户明确要求时执行。
- **旧分支与现有改动。** 需要回到默认入口时，先用 `git status --short --branch` 核对现有改动。能保留这些改动并安全切回时，回到 `main` 后继续写入。切换有冲突时保留现场，说明冲突文件和阻塞原因，解决后再在 `main` 写入。stash 或重置须有用户明确授权，其他会话的改动必须保留。迁移时对照当前 `main`，按功能去重收拢原目录、其他工作树和归档中尚未合入的改动。
- **并行写入。** 不同会话可以并行改互不重叠的范围。同一文件、共享逻辑或中英文更新日志有并行改动时，先核对已有内容，再错开写入，保留他人改动。暂存和提交只选本次授权的范围。
- **开发交接。** 已完成的用户可感知改动写进共用的中英文待发日志，不另建发布清单。交接时记录改动所在的工作区和分支，以及改动在工作区未提交、已提交或仅保存在 stash 或 Codex 工作树快照中的状态。已提交的改动记录提交哈希，stash 或快照记录对象哈希、基线提交和功能范围。未完成和实验改动注明文件和进度。日常开发留在本地，不自动提交或推送。

## 1. 发布前检查

标准发版在仓库根目录执行：

```bash
npm run release:preflight
```

当前 preflight 依次执行：

1. `node scripts/check_locales.cjs`
2. `node scripts/check_modal_sizing.cjs --strict`
3. `npm run typecheck`
4. `npm run build`
5. `cargo check`（`src-tauri`）

业务回归按本次改动范围通过测试命令单独运行。

排障时可以跳过单项：

```bash
node scripts/release/preflight.cjs \
  --skip-locales \
  --skip-typecheck \
  --skip-build \
  --skip-cargo
```

标准发布不得使用 `--skip-*`。明确指定「快速发布」时不运行预检脚本，也不在正式构建前另跑翻译、弹框布局、类型检查、`cargo check` 或测试。普通分支 CI 仍独立运行，结果不阻塞正式 tag 构建。

## 2. 版本与标签

`package.json.version` 是发布 workflow 读取的版本。创建发布标签前先执行：

```bash
npm run sync-version
```

然后确认版本同步后的文件与 changelog 已提交。发布标签必须严格匹配：

```text
v<package.json.version>
```

例如 `package.json.version` 为 `1.3.40` 时，标签必须是 `v1.3.40`。workflow 会在版本或标签不一致时直接失败。

## 3. GitHub Actions 发布目标

当前 release workflow 构建并上传：

- Windows x64（MSI、NSIS 和便携包）
- Windows ARM64（NSIS）
- macOS Apple Silicon (`aarch64`)
- macOS Intel (`x86_64`)
- macOS Universal
- Linux `x86_64`
- Linux `aarch64`

Linux release 同时包含 AppImage、deb 和 rpm，以及可在无桌面环境运行的 x86_64 和 aarch64 独立 CLI 压缩包。独立 CLI 计入发布校验和。macOS Universal DMG 还会用于后续 Homebrew Cask 更新。

### macOS 本地并行编译

在本机发版默认选用本地编译。Windows、Linux 和前端由 GitHub 并行构建。Apple Developer ID、Apple 公证凭据、Tauri 更新签名私钥与密码仍由 GitHub 管理。无需在 Mac 上安装常驻 runner 或启用 Docker。

本机需要 Node、npm、Xcode、Rust 1.100.0 及 `aarch64-apple-darwin` 和 `x86_64-apple-darwin` 两个目标。上传使用 GitHub CLI，登录账号须与推送标签的账号一致，防止其他协作者替换待签名文件。

仅做本地试编时运行 `npm run release:mac -- preview`。命令从当前 HEAD 导出快照并生成生产前端，输出两个架构的宿主、CLI 和校验清单到打印的临时目录。不会提交、创建标签、上传或发版。

**正式发版**在第 7 节第 4 步完成且已明确授权后，以以下命令执行第 5 步。普通和快速发布共用此步骤，原有预检规则不变。

```bash
tag="v$(node -p 'require("./package.json").version')"
git tag -a "$tag" -m "release $tag" -m "macOS: local" &&
  git push origin main &&
  git push origin "$tag" &&
  npm run release:mac -- upload "$tag"
```

- 推送后立即核对远端分支和标签。上传命令可与核对及项目根目录的 `cargo clean` 并行执行。保持本机在线，直至两个输入上传成功。上传失败需单独报告并处理。
- 本机只读取标签对应提交的文件和该次 Actions 运行生成的前端，核对提交和前端压缩包摘要。两个架构分别使用独立源码快照，Cargo 缓存保存在 `~/Library/Caches/cockpit-release/macos/<target>`。项目根目录的清理不影响该缓存。
- 每个架构编完便向独立草稿 `mac-inputs-<run-id>` 上传压缩的宿主和 CLI，最后上传清单。草稿只供传输，不公开。对应的 macOS 任务在导入签名凭据前验证草稿、上传账号、版本、提交、运行 ID、架构和 SHA-256，随后只执行打包、签名、公证和发布。Universal 继续复用两份经过验证的输入。正式更新全部通过公开校验后，工作流删除本次传输草稿。
- 上传中断后，重新运行 `npm run release:mac -- upload "$tag"`。已完成架构不重复上传，未上传成功的本地输入保存在缓存的 `pending/<run-id>` 中。单架构等待上限为 60 分钟。若已超时，补传后在同一次运行中重跑失败任务。校验失败会停止对应架构的签名，不能直接把其他提交或其他运行的文件补进来。
- **纯远端模式**继续使用普通附注标签 `git tag -a "$tag" -m "release $tag"`，依次推送分支和标签即可，无需运行本地上传命令。手动触发的工作流也使用纯远端模式。已推送的版本若要切换到纯远端，可在原运行结束后手动对同一标签运行 `release.yml`，按原授权设置 `publish`。无需重建标签。原运行失败遗留的传输草稿需按运行 ID 单独核对。

### macOS 远端缓存与打包

macOS 纯远端构建和 `warm-macos-release-cache.yml` 共用独立的依赖缓存，固定在同一 Rust 版本，并分别按 ARM 和 Intel 编译目标保存。预热在 `main` 的构建配置或依赖变更时后台运行，也可在 `main` 手动启动；用 Tauri 的正式编译参数，只编译，不签名、打包或发布。正式 tag 仅读取缓存，不等待预热；缓存缺失时直接编译。普通 PR CI 的 `ci` profile 缓存保持独立；Windows/Linux 继续使用原有缓存。

新推送不会取消正在编译的预热任务。同一版的 `main` 和 tag 紧接着推时，正式构建可能在缓存写入前就已经开始。需要缩短打 tag 后的等待时，可在准备版本期间让 `main` 预热先完成；这不是发版门槛。下一次发布在 macOS ARM 和 Intel 的任务摘要看 `Exact match`，再对照 Rust 编译耗时；`false` 只表示没有精确匹配，是否恢复了部分缓存以步骤日志为准。

Universal 不再从源码重编两套宿主。ARM 和 Intel release job 在本轮构建后通过 `scripts/release/macos-universal.cjs --mode stage` 上传宿主薄二进制，附带版本、commit、workflow run ID 和 SHA-256。Universal job 使用同一 run 的具名 artifact；`--mode merge` 校验身份、文件哈希和实际架构，合并宿主并逐片比对原始内容，再用 `tauri bundle` 打包。缺失或不匹配直接失败，不回退到其他版本或旧产物。

正式 workflow 只生成一次前端 `dist`，各平台使用同一份 artifact；`tauri.prebuilt-frontend.conf.json` 只覆盖构建钩子，不替换正式 Tauri 配置或更新地址。

ARM 和 Intel 在纯远端模式使用 `tauri build --bundles app`，接收本地输入后使用 `tauri bundle --bundles app`。Universal 始终使用 `tauri bundle --bundles app`，保留已签名公证的 `.app` 及 Tauri 更新包。随后三个 job 都直接用 `scripts/release/inject-dmg-readme.cjs` 从 `.app` 生成最终 DMG，不先制作另一份镜像。安装说明、Finder 布局、卷图标和文件命名保持不变；仍在安装包生成后签名并公证最终镜像。

CI matrix 中的 Universal 源码构建仍保留，用于独立兼容性验证；安装排查步骤的唯一来源是 [`dmg-readme.txt`](../scripts/release/assets/dmg-readme.txt)，README 链接该文件。

macOS 构建使用 `npm run tauri -- build ...` 或 `node scripts/tauri.cjs build ...`（正式 workflow 同样使用后者），在构建结束或失败时清理本轮新增的 Tauri `bundle/macos/rw.*.dmg` 临时挂载，不碰构建前已有的卷及最终 DMG。直接使用 `npx tauri build` 会绕过这层清理。

DMG 重建与验证共用 `scripts/release/dmg-mounts.cjs` 管理本次创建的挂载。正常完成、验证失败及可处理的 `SIGINT` / `SIGTERM` 退出都会尝试卸载；仅卸载本次挂载，不强制推出用户磁盘。卸载失败时打包必须失败，并保留镜像和临时目录供排查，禁止带着挂载删除临时文件。系统强制结束进程（如 `SIGKILL`）或断电无法保证执行清理。

本地测试包统一使用以下入口打包已构建的 `.app`，不需要另写临时挂载脚本：

```bash
node scripts/release/package-local-dmg.cjs \
  --app "target/release/bundle/macos/Cockpit Tools.app" \
  --output ".tmp/local-packages/Cockpit-Tools_<version>_arm64_test.dmg"
```

该入口保留原 App 签名，校验镜像、挂载后逐文件比较内容和符号链接，并验证 App 签名；全部通过且卸载完成后才替换输出文件并写入 `.sha256`。`--stage <directory>` 可替代 `--app`，用于复用已核验的完整暂存目录。脚本不会代替宿主构建、签名或 Apple 公证，也不会自动推出用户安装时另行打开的 DMG。

上游 Tauri release build 使用仓库配置的 updater signing secrets：

- `TAURI_SIGNING_PRIVATE_KEY`
- `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`

这两个密钥仅用于 Tauri updater artifact 签名，与 Apple Developer ID 签名不同，必须继续保留。Windows Authenticode 不在本次流程范围内。

### macOS Developer ID 与 Apple 公证

在 GitHub 仓库的 Settings → Secrets and variables → Actions 中配置以下 repository secrets。适用的凭据缺失时，对应发布任务失败，不降级为未签名包：

| Secret | 内容 | 适用任务 |
| --- | --- | --- |
| `APPLE_CERTIFICATE` | 包含私钥的 Developer ID Application `.p12` 文件的 Base64 | 上游、Fork |
| `APPLE_CERTIFICATE_PASSWORD` | `.p12` 导出密码 | 上游、Fork |
| `APPLE_SIGNING_IDENTITY` | 完整 `Developer ID Application: … (TEAMID)` 证书名 | 上游、Fork |
| `APPLE_TEAM_ID` | 与签名证书一致的 10 位团队 ID | 上游、Fork |
| `APPLE_ID` | 公证用 Apple 账号邮箱 | 上游 |
| `APPLE_PASSWORD` | Apple App 专用密码，不是账号登录密码 | 上游 |
| `APPLE_API_KEY` | App Store Connect API 私钥 `.p8` 文件的 Base64 | Fork |
| `APPLE_API_KEY_ID` | 该 API 私钥的 Key ID | Fork |
| `APPLE_API_ISSUER` | 该 API 私钥的 Issuer ID | Fork |

上游的 `macos-signing.cjs prepare` 在 runner 临时目录创建独立钥匙串、导入证书并验证公证凭据。构建步骤通过 Tauri 完成应用签名、公证和票据附加，开启 hardened runtime；不默认放宽 entitlement。自动更新包继续由 Tauri 生成与签名。

随后直接生成包含安装说明的 DMG，再由 `macos-signing.cjs finalize` 签名并提交最终 DMG 公证，等待上限 30 分钟。校验覆盖原应用、解压后的自动更新应用和最终 DMG 内的应用，要求正确 Developer ID 团队、hardened runtime、有效公证票据及 Gatekeeper 认可；最终 DMG 本身也需通过签名、票据和 Gatekeeper 检查。全部通过后才进入资产暂存、上传与校验和生成。Universal 合并后仍由 Tauri 重新签名，不能复用合并前的签名。

上游每个 macOS job 上限 120 分钟，结束时 `if: always()` 恢复钥匙串搜索列表并删除本轮临时钥匙串；导入后的 `.p12` 临时文件立即删除。Apple 返回拒绝、超时或凭据错误时停止发布，不移除隔离属性绕过校验。首次公证可能等待较久，超时应检查 Apple submission 状态后重试，不能当作已通过。

本流程不会补签已经发布的历史安装包。只有实际完成签名与公证的产物才能标注为已验证。证书、私钥、专用密码均不得提交到仓库或写入日志。

普通本地构建及 Fork Build Matrix 的中间产物使用 [`bundle.macOS`](../src-tauri/tauri.conf.json) 配置的完整临时签名（ad-hoc），上传前执行 `codesign --verify --deep --strict`。正式 Fork Release 还须完成[云端签名与公证](#upstream-sync)后才能公开；安装排查统一见[随包说明](../scripts/release/assets/dmg-readme.txt)。

## 4. Release assets 与 updater manifests

正式标签触发 GitHub 并行构建。准备任务校验上个公开版本的 11 份平台清单及 `latest.json`，将其复制到新草稿。旧清单仍指向原版本的安装包。手动运行的验证模式只生成构建产物，不写 Release。

Windows、macOS 和 Linux 按架构独立完成打包，保留原有签名和 Apple 公证检查。每个任务通过 `stage_release_assets.cjs` 规范化文件，先上传签名和安装包并比对摘要，再用 `build_target_latest_json.cjs` 为本组更新目标生成清单。单个任务中的安装包共享构建步骤，例如 Windows x64 的 MSI 和 NSIS。独立 Linux CLI 和 macOS Universal 不触发首次公开。

`publish-first` 是唯一将草稿公开的任务。发现首份新版平台清单后，核对对应安装包及签名，公开为 latest 并验证下载地址。其他架构完成时只更新自己的清单。平台在下次检查更新时获得对应版本。仍读取总清单的旧客户端等全部平台完成后再收到更新。

如果某个平台失败，在同一 Actions 运行中选择 **Re-run failed jobs**。保留原标签和 Release，已发布的安装包不会被覆盖。补发任务按标签、Release ID 和远端摘要复用已上传的文件。中途失败时，已验证的平台继续可用。发布状态按实际完成验证的平台报告，不能仅凭 Release 已公开就宣布全平台可更新。

所有平台完成后，`finalize-legacy-latest` job 会下载 release assets，并用：

```bash
node scripts/release/build_merged_latest_json.cjs
```

生成完整 legacy `latest.json`。workflow 会检查其中至少包含：

- `darwin-aarch64`
- `darwin-x86_64`
- `windows-x86_64`
- `windows-x86_64-nsis`
- `windows-aarch64-nsis`
- Linux x86_64 / aarch64 的 AppImage、deb、rpm targets

随后会通过 `scripts/release/verify_published_updater_manifests.cjs` 对公开 updater 状态做端到端验证。

## 5. SHA256SUMS

`finalize-legacy-latest` job 复用同一次下载的 release assets，在生成完整 `latest.json` 后计算 SHA-256，并一并上传两个文件：

```text
SHA256SUMS.txt
```

不要依赖文档中不存在的 `npm run release:checksums` 命令。当前 checksum 的权威实现位于 release workflow 本身；`scripts/release/gen_checksums.cjs` 是可单独调用的脚本，但不是 `package.json` 中的标准 npm script。

## 6. Homebrew Cask

release workflow 会下载已发布的 Universal DMG，计算 SHA-256，然后更新：

```text
Casks/cockpit-tools.rb
```

该更新通过自动创建的 PR 提交，而不是本地 `npm run release:github-and-cask`。当前 `package.json` 没有这个 npm script，因此不要按旧文档中的本地一键脚本操作。

## 7. 发版顺序

0. **确定范围并收齐**：未指定只发某项时，「发版」和「快速发版」都包含本项目所有已完成、尚未公开发布的改动，不限于当前会话。以最近一个仍公开的正式版为基线，对照本地 `main` 的提交、未提交改动和待发日志；如仍有分散开发的遗留改动，由发版会话核对对应分支、工作区和归档快照，只合入尚未包含的最终实现。只有同一功能存在冲突且无法从代码和历史判断取舍时，才询问具体冲突。
1. 更新 `package.json` 版本。
2. 按最近公开正式版到本次准备发布的实际代码差异，更新 `CHANGELOG.md` 与 `CHANGELOG.zh-CN.md`，不把未合入内容写成已发布。
3. 执行 `npm run sync-version`。标准发布按 `AGENTS.md` 执行本地检查；明确指定快速发布时跳过这些检查，不等待普通 CI 或缓存预热。
4. 在共享的本地 `main` 提交已收齐的改动。打 tag 前对照最终提交和待发日志，告知用户本次包含什么、哪些已知改动未纳入及原因。范围明确时无需再次审批。
5. 从核对过的 `main` 提交创建 `v<version>` 标签，先推送 `main`，再推送标签。按[macOS 本地并行编译](#macos-本地并行编译)选择标签附注并完成相应上传。
6. 分支和 tag 到达远端即报告「已触发构建」。平台清单及下载地址验证通过后可报告对应平台可更新。所有平台及 `latest.json` 通过公开验证后再报告全平台可更新。Homebrew Cask 在发布后异步更新。

```bash
npm run sync-version
npm run release:preflight
```

4. 提交并合并发布所需改动。
5. 从期望发布的 commit 创建 `v<version>` 标签，先推送分支，再推送标签。
6. 检查 GitHub Actions 的 release workflow 完整成功。
7. 检查 GitHub Release 的平台 assets、target manifests、`latest.json` 和 `SHA256SUMS.txt`。
8. 检查 Homebrew Cask 自动 PR 的版本和 SHA-256 是否与 Universal DMG 一致。

报告发布进度时应区分“分支与标签已推送”和“安装包已公开可下载”；后者还须核实构建、资产上传、更新清单和公共下载校验结果。

快速发布不强制清理本地 Rust/Tauri 编译产物。仅讨论发布、修改规则或验证代码不授权提交、推送或触发发布。

## 8. 草稿发布与公开校验

`publish-first` 在首个平台通过校验后公开草稿并设置为 latest，尚未就绪的平台继续使用上个公开版本的清单。其余平台按第 4 节的流程分别发布。全部构建完成后，`finalize-legacy-latest` 生成并上传总清单与校验和，`publish-release` 验证所有公开更新地址。

GitHub 公共 latest 路由可能晚于 Release 状态变更。如果公开校验仍返回旧版本，应核对 Release API、公共下载重定向与本轮清单内容，保留版本、签名和资产归属校验；确认传播完成后可单独重跑发布校验 job。

同版本撤回重发必须经用户明确授权，先核对并清理旧同版本 Release 和标签，再从新提交重建标签。发布后应额外比较公开清单与新 Release 资产的内容哈希，避免同版本旧缓存仅凭版本号通过检查。已安装同版本的用户需要重新下载安装，不会因同版本号重发而自动升级。

<a id="upstream-sync"></a>

## 9. Fork 上游同步与更新包

[`upstream-sync.yml`](../.github/workflows/upstream-sync.yml) 是同步入口及上游仓库、目标分支、定时周期的唯一配置源；仅在该文件指定的 Fork 默认分支运行。签名工作流及其控制脚本也须位于默认分支，GitHub 才会在发布入口完成后触发签名。同步任务定期查询上游最新正式 Release，忽略草稿和预发布版，不跟随尚未发版的 `main` 提交。定时任务按 GitHub 调度执行，可能延迟；公开仓库长期无活动时可能被停用，见 [GitHub schedule 规则](https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows#schedule)。

[`upstream_sync.cjs`](../scripts/release/upstream_sync.cjs) 校验上游版本标签、提交及其 `package.json.version`，并与本 Fork 的 `package.json.forkUpstream` 基线核对，拒绝上游降级或同版本替换。已合入的提交直接跳过；新版本先从当前定制分支创建 `sync/upstream-*` 候选，正常合并上游，保留本地修改。候选引用记录该上游提交与本地基线的尝试；候选准备或构建失败、取消时不启动晋升，已有尝试默认不重复打包。候选引用保留作排障证据，不用于正式发布。

合并成功后，以不可变候选 SHA 调用现有 [Build Matrix](../.github/workflows/build-matrix.yml)，执行前置检查、定制席位轮换回归和全部平台构建。候选代码只有只读仓库权限和只读缓存，不继承签名 Secrets。控制脚本始终来自本次运行的默认分支提交，不能由候选代码替换。所有构建成功后，再核对候选身份及定制分支基线，以原子比较方式仅快进更新；构建期间有其他提交则停止，不覆盖新工作。

晋升成功后调用 [`fork-publish.yml`](../.github/workflows/fork-publish.yml)，复用本次所有平台的构建产物，先创建绑定到已验证源码提交的 Release 草稿并上传中间资产。发布入口成功后，独立的 [`🍎 Fork Apple signing`](../.github/workflows/fork-apple-sign.yml) 工作流从默认分支运行可信控制脚本，不执行候选代码。它绑定对应的构建运行和源码，校验定制分支提交、更新地址和公钥，在 GitHub Actions 完成 Apple 签名、公证和产物验证，并使用 `FORK_UPDATER_PRIVATE_KEY` 签名和验证更新包及校验和清单。签名后的资产上传并验证后仍保留草稿，不自动公开。

发布版本的唯一来源是 `package.json.version`，标签为 `fork-v<version>`；上游来源单独记录在 `package.json.forkUpstream`。Fork 版本以在上游补丁号末尾追加 `1` 为基础，例如上游 `1.3.78` 对应 Fork `1.3.781`；补丁号按十进制规范化，不保留前导零。同一上游基线的后续修订可继续递增 Fork 补丁号。同步新上游时，[版本策略](../scripts/release/fork-version.cjs)取该映射结果与当前 Fork 补丁号加一中的较大者，确保客户端只升级到更高版本。首次发布或重试构建时，在默认分支 Actions → **📦 Fork updater release** 手动运行。它对定制分支当前提交重新执行 Build Matrix；分支变化、版本降级或任一平台失败均停止。已有草稿只能续传指向相同提交的资产，公开版本不会被覆盖。

Fork 发布任务需要配置 `FORK_UPDATER_PRIVATE_KEY` 和[表中标为 Fork 的 Apple 签名及公证凭据](#macos-developer-id-与-apple-公证)。Fork 公证使用 App Store Connect API 私钥；签名任务在 runner 的临时钥匙串中导入证书，并在结束时清理。证书私钥、公证凭据和更新私钥保存在 GitHub Actions Secrets 中，不得提交到仓库或写入日志。签名后的 ARM、Intel 和 Universal App 及最终 DMG 需完成 Developer ID 签名、公证、票据附加和 Gatekeeper 校验；更新包、来源记录、清单和校验和也须通过验证。

任务运行中或失败时，草稿可能包含尚未签名或仅部分替换的资产，不能公开。发布入口成功只表示中间草稿就绪；确认对应的 **🍎 Fork Apple signing** 工作流成功后，核对签名产物、Apple 公证记录、更新清单与校验和，再手动公开 Release。公开后还须核对公开下载和 updater 清单；签名工作流不会执行公开后的验证。

本 Fork 不发布 Homebrew Cask；更新包使用本 Fork 的独立公钥和 Release 地址，旧版上游 App 需先手动安装 Fork 包才能进入此通道。Tauri 更新签名与 Apple 签名、公证分别校验，Windows Authenticode 不在此流程范围内。

在 Actions 运行摘要查看同步及发布结果；构建中的 **Artifacts** 是临时测试包，名称与保留期以 Build Matrix 为准，公开的安装包与更新清单位于本 Fork 的 Releases。部分平台已有产物不代表整次构建或发布成功。GitHub 的定时调度可能延迟；自动更新仍取决于 App 内的更新设置。

失败后，先查看失败 job 和候选引用，修复冲突或权限问题；需要重试同一同步基线时，在默认分支 **Run workflow** 勾选 **retry**。若晋升推送中断，先核对远端分支是否已更新，不凭连接错误判定未成功。晋升成功但草稿构建失败时，手动运行 **📦 Fork updater release**。签名失败时，检查 Actions 日志及 Apple 公证状态：若尚未替换草稿资产，可在对应签名工作流中重跑；若已替换资产，重新运行发布入口恢复完整中间草稿，再等待新的签名工作流。公开后的校验按[第 8 节](#8-草稿发布与公开校验)所述核对版本、清单和公共下载。手工更新定制分支后会形成新的基线。

云端同步和草稿任务使用内置 `GITHUB_TOKEN`，不要求个人 PAT；若上游涉及工作流变更而 GitHub 拒绝推送，则停止并要求人工处理，不跳过这些变更或扩大权限。失败通知遵循 GitHub 账号的 Actions 通知设置，本流程不额外发送邮件或创建 Issue。

回归检查复用 `npm run test:release`，包含临时 Git 仓库中的合并、冲突、重试、版本校验与并发更新测试。它们不访问真实账号或修改远端分支。
