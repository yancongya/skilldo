# Changelog

All notable changes to this project will be documented in this file.

## [Unreleased]

## [0.7.25] - 2026-12-13

### CLI 与同步
- 新增统一台账，区分仅登记、已安装、已部署；扫描或登记不会移动源码或自动分发。
- Profile 支持按 Git 提交和内容摘要恢复，新增预览、确认、回执和失败续跑。导出排除本机路径、凭据型地址和自定义安装命令；同步遇到不安全旧基线会停止。
- 设备状态检查缺库不创建、旧库不迁移；Git 更新支持来源和工作树校验。npm 来源 Skill 暂不支持自动更新。

### 安装与更新
- 发布 CLI 资产校验清单，独立 CLI 和桌面共用版本；Windows 配套 CLI 可安全等待旧进程退出、处理失败回执。Mac 配套自动换版尚未交付。
- Mac 产物未完成 Developer ID 公证与实机验收；更新清单签名不等于 Apple 公证。剩余工作见仓库的 `docs/TODO.md`。

### 新增
- 新增 `skilldo link-local --path <目录>`：把外部独立开发目录登记为技能的实时来源，中心仓库条目改为 junction/symlink 指向它；改开发目录后所有已分发的 agent 目录立刻同步，无需 `update` / `sync`。目录须含 `SKILL.md` 且在中心仓库之外，链接创建失败时拒绝静默回退 Copy
- 转换已有实体副本时保留为 `.skilldo-old-link-*` 同级备份；`update --skill` 对链接型来源为空操作，不会把链接替换成过期副本；`update --all` 仍只刷新 Git 来源
- 中英文 README 新增「外部开发目录实时链接」章节与命令表条目
- 新增 4 项链接收编回归单测：两层链接的实时双向传播与幂等、实体副本备份、换源不删旧开发目录、拒绝中心仓库内部来源；并验证根链接下复制与内容哈希仍正确跟随

### 修复
- `delete` 删除中心仓库条目改用只删链接的 `remove_path_any`：当来源是 `link-local` 建立的 junction 时，旧的 `remove_dir_all` 会顺着链接删掉用户的外部开发目录
- Windows 同步链路：识别 NTFS junction 存储的 `\\?\` 目标前缀（含大小写、尾部分隔符与 `canonicalize` 兜底），`sync` / `update` 不再把健康 junction 误判为「指向别处」后删除并回灌实体副本
- 删除或覆盖同步目标时只移除链接本身，不再对 junction 调用 `remove_dir_all`，避免顺着 junction 删到 Central Repo 的实体文件（`unsync` / `delete` 同步受益）
- Windows 优先创建 junction（目录软链需要管理员权限）；失败时清理 `junction` crate 遗留的空目录、输出告警，并让 CLI 告警真正可见（新增 stderr logger），回退 Copy 不再静默
- `SyncOutcome.mode_used` 返回真实链接模式，junction 不再被记成 symlink，数据库 `mode` 与文件系统一致
- GUI 预检查改用 `symlink_metadata`，悬空链接不再被当成不存在而重复同步

### 更新
- Release 流水线新增 Linux x64 CLI 构建任务，发布 `skilldo-cli-linux-x64.tar.gz` 与 `.sha256`；`install-cli.sh`、`install.sh`、npm 安装器同步支持 Linux x64，旧版本缺资产时明确提示从源码构建
- 中英文 README、npm README 与落地页同步平台矩阵与 npm 包发布节奏说明
- 补充 Windows junction 回归单测：前缀识别、幂等同步、删除链接不伤源、真实 mode 上报

## [0.7.24] - 2026-11-08

### 修复
- 安装脚本在 GitHub Release CDN 返回 5xx 时自动改用 GitHub API 资源端点下载；Windows 安装脚本显式启用 TLS 1.2、超时与重试
- Linux 暂无预编译 CLI 包时，安装脚本与 npm 安装器改为明确提示从源码构建，不再请求不存在的资源
- 交互式安装器强制校验 SHA-256（不再跳过校验），修正 Windows 与 Linux 分支引导，修正 agent prompt 中的工具数量
- npm 安装器修正 macOS / Windows 资源与二进制命名（含 Windows `.exe`），补齐 SHA-256 校验、API 回退与失败报错，不再静默安装空壳
- 安装脚本兼容 `sha256sum` / `shasum`，并在压缩包内容异常时拒绝继续安装
- 迁移 GitHub Actions 的 macOS runner 标签（`macos-14` 镜像已于 2026-11-02 退役），修复签名构建无法分配 runner、导致 Release 缺少 macOS 资产的问题

### 文档
- 中英文 README 修正 CLI 安装路径（Windows 为 `%LOCALAPPDATA%\SkillDo\bin`）、Release 资产清单与 npm 包版本提示，补充 Linux 常见问题
- npm 包 README 修正平台矩阵与安装说明；同步项目文档中的 AI 工具数量（47）

## [0.7.23] - 2026-10-12

### 更新
- Improve WebDAV backup directory diagnostics
- 说明 WebDAV 首次同步所需权限

## [0.7.22] - 2026-10-12

### 更新
- 修正 WebDAV MKCOL 分支 lint
- 支持首次同步创建 WebDAV 远程目录

## [0.7.21] - 2026-10-12

### 更新
- 同步读取前校验 WebDAV 远程目录

## [0.7.20] - 2026-10-12

### 更新
- 区分 WebDAV 目录与文件 404

## [0.7.19] - 2026-10-12

### 更新
- 改进 WebDAV 权限错误提示
- chore: update featured-skills.json
- chore: update featured-skills.json

## [0.7.18] - 2026-10-10

### 更新
- fix: refresh skill metadata on CLI update

## [0.7.17] - 2026-10-10

### 更新
- 补充本地技能来源保护说明
- 修复本地技能来源误判
- chore: update featured-skills.json

## [0.7.16] - 2026-10-09

### 更新
- fix: validate managed skill update sources

## [0.7.15] - 2026-10-09

### 更新
- Fix credential integration CI lints
- Scrub legacy GitHub credential after vault update
- Store SkillDo credentials in bwvault
- 切换 GitHub 凭据消费到 bwvault
- Use vault credential for WebDAV auth
- feat(credentials): add safe legacy vault migration core
- feat(credentials): add alias existence lookup
- feat(credentials): support secure bwvault writes
- feat(credentials): add bwvault provider module

## [0.7.14] - 2026-10-09

### 更新
- 移除 SkillDo 备份与 GitHub 凭据泄漏路径

## [0.7.13] - 2026-10-09

### 更新
- 避免备份清单静默丢失同步目标
- 修复设备状态查询的只读副作用

## [0.7.12] - 2026-10-09

### 更新
- 改进 WebDAV TLS 错误诊断

## [0.7.11] - 2026-10-09

### 修复
- fix(source-repair): 保留 Git 来源的 pull-only 推送策略，归属重校验不得静默授予 `git_push`。

## [0.7.10] - 2026-10-09

### 更新
- feat(cli): 新增 `skilldo repair origin`，可在验证 Git 远端和 Skill 子目录后，将手动 `local_copy` 覆盖迁移为 Git 更新；事务只改来源元数据并保留 Skill 与目标记录。

## [0.7.9] - 2026-10-09

### 更新
- feat: harden SkillDo source and profile workflows

## [0.7.8] - 2026-10-09

### 更新
- 忽略 SkillDo 生成缓存文件
- chore: update featured-skills.json
- chore: update featured-skills.json
- chore: update featured-skills.json
- chore: update featured-skills.json
- chore: update featured-skills.json
- chore: update featured-skills.json
- chore: update featured-skills.json
- chore: update featured-skills.json
- chore: update featured-skills.json
- chore: update featured-skills.json
- chore: update featured-skills.json
- chore: update featured-skills.json
- chore: update featured-skills.json
- chore: update featured-skills.json
- chore: update featured-skills.json
- chore: update featured-skills.json

## [0.7.7] - 2026-09-23

### 更新
- **破坏性变更｜应用标识符改名**：`APP_IDENTIFIER` 由 `com.qufei1993.skillshub` 改为 `com.yancongya.skilldo`（`tauri.conf.json` 的 `identifier` 同步，`config.rs` 的一致性断言一并更新）。旧标识已加入 `LEGACY_APP_IDENTIFIERS`，首次启动会自动迁移既有数据库，无需手工搬家；但 macOS 会按新 Bundle ID 安装，旧版 `.app` 需自行删除。
- fix(cli): `skilldo update` 不再把所有软链目标物化成实目录副本。CLI 路径原先无条件拷贝，会把「一份物理副本 + N 个软链」的目标全部重建为真目录，而 DB 里的 `mode` 仍是 `symlink`（`skilldo list` 自检看不出来）。现改为以文件系统实际状态为准：目标已是正确软链则跳过，`mode=="copy"` 或 cursor 才拷贝，其余走自愈同步；新增回归测试覆盖「软链保持 / copy 覆盖 / 实目录自愈」三条路径。
- feat(build): `build.sh` 新增 `slim` 子命令，并让打包（`release` / `universal` / `cli-cross`）完成后自动瘦身——清 `debug/` 编译缓存、`release/bundle` 打包中间态、dmg 中断残留（`rw.*.dmg`）与前端 `dist`，保留 `release/` 增量缓存；设 `KEEP_BUILD_CACHE=1` 可保留完整缓存。
- fix(build): 交叉编译失败时清理 `target/<triple>/` 残骸（半个依赖树会持续膨胀），并把失败日志尾部 5 行回显出来，不再静默跳过。
- docs(readme): 构建脚本章节补 `cli-cross` / `clean` / `slim` 说明与缓存策略，中英双语同步。

## [0.7.6] - 2026-09-04

### 更新
- fix(fmt): cargo fmt 格式修复（CI rustfmt 检查失败）
- feat(npm): npm install -g skilldo 支持
- feat(install): 交互式安装脚本 + README/落地页统一入口
- fix(build): install-cli.sh 支持 Linux + build.sh 新增 cli-cross 交叉编译
- fix(build): 桌面端 .app 清理多余的 CLI 二进制
- refactor(build): 三端独立构建 + 保留编译缓存 + 新增 clean 子命令
- fix(skilldo): 完整迁移保留 .git 并修复 push 卡死
- chore: update featured-skills.json
- ci: add workflow_dispatch trigger to docs deploy
- ci: add GitHub Pages deployment workflow for docs/
- docs(readme): 修正官方 logo、清理占位截图、对齐中英双语 README

## [0.7.5] - 2026-09-02

### Changed
- **发布默认可见性改回公开**：发布弹窗默认值与 CLI 默认恢复为 public（v0.7.4 发布时默认私有），用户仍可在弹窗中切换私有/公开。

## [0.7.4] - 2026-09-01

### 更新
- fix(publish): 复用 gh 登录态获取 token，推送后清除 remote 明文 token
- feat(ui): default new publishes to private + show visibility in plan
- feat(ui): add 'Publish to GitHub' for local (un-repoified) skills
- feat: add WorkBuddy adapter and refresh bilingual README
- feat(cli): add `skilldo publish` to repo-ify and push local skills

## [0.7.3] - 2026-09-01

### Fixed
- **Windows updater 签名**：Windows NSIS 构建不再使用会禁用 updater 签名生成的 `--no-sign` 参数，确保 Release 包含可验证的 `.exe.sig`。

## [0.7.2] - 2026-09-01

### Added
- **客户端自动更新通知**：桌面客户端启动后自动检查新版本，并复用现有更新弹窗展示中文更新说明与安装入口。
- **Windows 自动更新清单**：Release 流水线现在校验并发布 Windows x64、ARM64 安装包签名，并将四个平台完整写入 `updater.json`。
- **Main 自动发布**：代码推送到 `main` 并通过 CI 后，自动递增补丁版本、生成中文版本记录、创建标签并触发签名 Release 流水线。

### Changed
- **中文 Release 规范**：GitHub Release 标题、更新说明、安装提示和平台限制默认使用中文。
- **完整版本同步**：版本设置和检查现在同时覆盖 npm 与 Cargo 的清单和锁文件，避免自动发布出现版本漂移。

### Fixed
- **安装后立即重启**：macOS 和 Windows 完成更新安装后可直接从客户端重新启动，不再仅提示用户手动退出。

## [0.7.1] - 2026-09-01

### Fixed
- **Release updater signing**: Provision a dedicated updater signing key so macOS and Windows release artifacts include verifiable signatures and `updater.json` can be published reliably.

## [0.7.0] - 2026-09-01

### Added
- **Complete cross-device synchronization**: Add union-based pull and publish pipelines for Git/package Skills, global targets, tags, revisions, and portable settings across multiple devices.
- **Portable Profile v3**: Track project-owned Skills by parent repository URL, branch/revision, and repository-relative path without leaking device-specific absolute paths.
- **Lossless WebDAV backup**: Preserve the complete SQLite state, settings, origins, targets, tags, discovery data, and configured credentials in a checksummed backup payload.
- **Standalone CLI distribution**: Publish verified macOS and Windows CLI archives with SHA-256 checksums, plus shell and PowerShell installers that do not require cloning the repository.
- **Device pipelines**: Add CLI, shell, batch, and desktop actions for inspecting, pulling, and publishing complete device state.
- **Source repair and ownership detection**: Recover Git provenance for incorrectly local Skills, distinguish owned and third-party sources, and detect the current author from an authenticated GitHub CLI session.

### Changed
- **Project Skill ownership**: Project-local Skills now follow their parent project repository; untracked project Skills remain visible locally but are excluded from portable Profiles until committed.
- **Unified configuration**: Expand structured CLI and desktop settings for Explore sources, author identity, cache policy, WebDAV, GitHub authentication status, and backup/restore operations.
- **SkillDo branding**: Replace legacy app/frontend artwork with a consistent terminal-inspired SkillDo mark across desktop and light/dark UI surfaces.

### Fixed
- **Repository source recognition**: Improve Git worktree, subpath, lock metadata, plugin manifest, and content-based source detection so repository-backed Skills are not incorrectly treated as local-only.
- **Concurrent device changes**: Merge independent Skill lists, tags, and targets while surfacing source/revision and delete-versus-edit conflicts instead of silently overwriting another device.

## [0.6.1] - 2026-05-16

### Fixed
- **Window close behavior**: Closing the main window now exits the app instead of hiding it in the background, fixing cases where the app kept running but could not be reopened from the Dock or taskbar ([PR #68](https://github.com/qufei1993/skills-hub/pull/68)).

## [0.6.0] - 2026-05-05

### Added
- **Skill tags**: Add custom tags to managed skills for easier organization and filtering.
- **Tags page**: Manage tags from a dedicated Tags page, including create, rename, delete, and quick navigation back to filtered My Skills views.
- **Tag filtering**: Filter My Skills by one or more tags with OR matching, including a virtual `Untagged` filter for skills without tags.
- **Per-skill tag editor**: Edit a skill's tag assignments directly from the skill card.
- **Import search**: Search discovered skill candidates by name, description, or path before importing from a local directory or Git repository.

### Changed
- **My Skills filter bar**: Removed the manual refresh button; install, delete, sync, and tag-edit flows already refresh the list automatically.

### Fixed
- **Chinese filter bar layout**: Removing the refresh button fixes the cramped button layout in Chinese.
- **Discovered skills review**: The discovered skills review dialog now supports search and keeps selection counts aligned with filtered results.

## [0.5.0] - 2026-04-16

### Added
- **Project-level skill sync**: Skills can now be synced to selected project directories instead of only global tool directories.
- **Skill scope controls**: My Skills cards now show a scope badge (`Global` / project count) and include a scope modal for switching between global and project sync.
- **Scope filtering**: My Skills can be filtered by All / Global / Project scope.
- **Hermes Agent adapter**: Added global sync support for Hermes Agent via `~/.hermes/skills` ([#54](https://github.com/qufei1993/skills-hub/issues/54)).

### Changed
- **My Skills filter bar**: The section title now displays the total skill count, search is more compact, and filter controls stay on one line in the default window.
- **Default window size**: Increased the default desktop window from `800x600` to `960x680`.
- **macOS close behavior**: Closing the main window now hides it instead of quitting the app; reopening from the Dock restores and focuses the window.
- **Project sync support matrix**: Project-level sync is now treated as an explicit per-tool capability; tools without a confirmed project skills directory are global-only.

### Fixed
- **Import takeover for identical skills**: Importing an existing skill can now safely take over same-name targets when the content hash matches.
- **Import modal close behavior**: The local Skill import modal now closes correctly after partial import failures, including when some sync targets already exist.
- **Unsynced tool re-enable entry**: Tool buttons that were unsynced from a skill remain visible so they can be re-enabled.
- **SKILL.md metadata parsing**: YAML block scalar descriptions in frontmatter now render correctly in skill cards and detail views.

## [0.4.3] - 2026-04-11

### Added
- **Copaw tool adapter**: Support for Copaw AI coding tool (thanks @LeonDevLifeLog [PR#50](https://github.com/qufei1993/skills-hub/pull/50)).

### Fixed
- **Git skill install & frontmatter rendering**: Fixed issues with Git-based skill installation and frontmatter metadata rendering.
- **Git skill discovery for container paths**: Fixed skill discovery failing when repository uses container-style directory paths.

## [0.4.2] - 2026-04-06

### Fixed
- **New tools modal style**: "New tools detected" dialog now uses consistent header/footer structure (`modal-header` + `modal-footer`) matching all other modals, fixing missing padding and border separators ([#46](https://github.com/qufei1993/skills-hub/issues/46)).
- **Git skill name derivation**: Installing a Git skill from a repo root (subpath `"."`) now correctly derives the name from the repository URL instead of using `"."` as the display name.

## [0.4.1] - 2026-03-21

### Added
- **Frontmatter metadata table**: Markdown files with YAML frontmatter now render a GitHub-style metadata table at the top of the skill detail view.

## [0.4.0] - 2026-03-20

### Added
- **In-app update check**: Check for updates directly within Settings, download and install without leaving the app ([#33](https://github.com/qufei1993/skills-hub/issues/33)).
- **QoderWork tool adapter**: Support for QoderWork desktop AI agent (`~/.qoderwork/skills/`) ([#34](https://github.com/qufei1993/skills-hub/issues/34)).

### Changed
- **Settings promoted to full page**: Settings moved from a modal dialog to a dedicated page view, consistent with My Skills / Explore navigation pattern.
- **Curated skills aggregation**: Explore page now sources skills from a curated list of 7 high-quality repositories.

### Fixed
- Language toggle briefly flashing "Installing Skills..." loading overlay on Explore page.

## [0.3.0] - 2026-03-15

### Added
- **Explore page**: Explore promoted from a modal tab to an independent page with My Skills / Explore top-level navigation.
- **Featured skills**: Explore page displays curated skills from ClawHub API (updated daily via GitHub Actions) with frontend filtering and one-click install.
- **Online skill search**: Real-time search via skills.sh API (triggered at 2+ characters, 500ms debounce), results deduplicated against the featured list and shown in separate sections.
- **Skill detail view**: Click a skill name to browse its files with a file tree, Markdown rendering (GFM + frontmatter stripping), and syntax highlighting (40+ languages, light/dark theme adaptive).
- **Skill description field**: Description extracted from SKILL.md frontmatter at install time, stored in database, and displayed on My Skills cards.
- **GitHub Token setting**: Optional GitHub Token input in settings to increase API rate limit from 60 to 5,000 requests/hour.
- **MoltBot tool adapter**: Added standalone MoltBot tool support after OpenClaw rename/split.

### Fixed
- Git install deriving skill name as "skills" when URL points to a `skills/` subdirectory, causing duplicated sync paths ([#28](https://github.com/qufei1993/skills-hub/issues/28)).
- GitHub API rate-limit errors now display the exact reset time instead of a generic message.
- Windows "Access Denied" OS error 5 when syncing to tools ([#20](https://github.com/qufei1993/skills-hub/issues/20)).
- Git repo directory structures not correctly recognized as skills ([#18](https://github.com/qufei1993/skills-hub/issues/18), [#8](https://github.com/qufei1993/skills-hub/issues/8)).
- Repos using `.claude/skills/` directory format not detected ([#27](https://github.com/qufei1993/skills-hub/issues/27)).
- OpenClaw path updated from `.moltbot/skills` to `.openclaw/skills` ([#29](https://github.com/qufei1993/skills-hub/issues/29)).

### Changed
- My Skills list: tool badges now only show synced tools, collapsing to `+N more` beyond 5.
- Manual Add modal simplified to Local Directory / Git Repository tabs only (Explore tab removed).
- Multi-skill repo online install now auto-matches target skill (exact → unique-contains → fallback to manual picker).

## [0.2.0] - 2026-02-01

### Added
- **Windows platform support**: Full support for Windows build and release (thanks @jrtxio [PR#6](https://github.com/qufei1993/skills-hub/pull/6)).
- Support and display for many new tools (e.g., Kimi Code CLI, Augment, OpenClaw, Cline, CodeBuddy, Command Code, Continue, Crush, Junie, iFlow CLI, Kiro CLI, Kode, MCPJam, Mistral Vibe, Mux, OpenClaude IDE, OpenHands, Pi, Qoder, Qwen Code, Trae/Trae CN, Zencoder, Neovate, Pochi, AdaL).
- UI confirmation and linked selection for tools that share the same global skills directory.
- Local import multi-skill discovery aligned with Git rules, with a selection list and invalid-item reasons.
- New local import commands for listing candidates and installing a selected subpath with SKILL.md validation.

### Changed
- Antigravity global skills directory updated to `~/.gemini/antigravity/global_skills`.
- OpenCode global skills directory corrected to `~/.config/opencode/skills`.
- Tool status now includes `skills_dir`; frontend tool list/sync is driven by backend data and deduped by directory.
- Sync/unsync now updates records across tools sharing a skills directory to avoid duplicate filesystem work and inconsistent state.
- Local import flow now scans candidates first; single valid candidate installs directly, multi-candidate opens selection.

## [0.1.1] - 2026-01-26

### Changed
- GitHub Actions release workflow for macOS packaging and uploading `updater.json` (`.github/workflows/release.yml`).
- Cursor sync now always uses directory copy due to Cursor not following symlinks when discovering skills: https://forum.cursor.com/t/cursor-doesnt-follow-symlinks-to-discover-skills/149693/4
- Managed skill update now re-syncs copy-mode targets using copy-only overwrite, and forces Cursor targets to copy to avoid accidental relinking.

## [0.1.0] - 2026-01-25

### Added
- Initial release of Skills Hub desktop app (Tauri + React).
- Central repository for Skills; sync to multiple AI coding tools (symlink/junction preferred, copy fallback).
- Local import from folders.
- Git import via repository URL or folder URL (`/tree/<branch>/<path>`), with multi-skill selection and batch install.
- Sync and update: copy-mode targets can be refreshed; managed skills can be updated from source.
- Migration intake: scan existing tool directories, import into central repo, and one‑click sync.
- New tool detection and optional sync.
- Basic settings: storage path, language, and theme.
- Git cache with cleanup (days) and freshness window (seconds).

### Build & Release
- Local packaging scripts for macOS (dmg), Windows (msi/nsis), Linux (deb/appimage).
- GitHub Actions build validation and tag-based draft releases (release notes pulled from `CHANGELOG.md`).

### Performance
- Git import and batch install optimizations: cached clones reduce repeated fetches; timeouts and non‑interactive git improve stability.
