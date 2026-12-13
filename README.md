<a id="readme-top"></a>

<p align="center">
  <a href="https://github.com/yancongya/skilldo">
    <img src="docs/assets/logo.svg" alt="SkillDo Logo" width="96" height="96">
  </a>
</p>

<h1 align="center">SkillDo</h1>

<p align="center">
  <a href="https://github.com/yancongya/skilldo/actions"><img alt="Build" src="https://img.shields.io/github/actions/workflow/status/yancongya/skilldo/ci.yml?branch=main"></a>
  <a href="https://github.com/yancongya/skilldo/releases"><img alt="Version" src="https://img.shields.io/github/v/release/yancongya/skilldo"></a>
  <a href="https://github.com/yancongya/skilldo/blob/main/LICENSE"><img alt="License" src="https://img.shields.io/github/license/yancongya/skilldo"></a>
  <a href="https://github.com/yancongya/skilldo"><img alt="Platforms" src="https://img.shields.io/badge/platforms-Windows%20%7C%20macOS%20%7C%20Linux-blue"></a>
  <a href="https://github.com/yancongya/skilldo/stargazers"><img alt="Stars" src="https://img.shields.io/github/stars/yancongya/skilldo?style=social"></a>
</p>

<p align="center">
  <b>Install once, sync everywhere.</b> The agent-native skill manager for 47 AI coding tools.
  <br />
  <a href="docs/README.zh.md"><strong>简体中文</strong></a>
</p>

> [!NOTE]
> This README and the Chinese version (`docs/README.zh.md`) are kept structurally mirrored — same section outline, same tool count (47), same terminology. Use `readme-please`'s `check_bilingual_headings.py` to verify.

---

## Table of Contents

<details>
  <summary>Click to expand</summary>

- [About the Project](#about-the-project)
- [Features](#features)
- [Quick Start](#quick-start)
- [CLI Commands](#cli-commands)
- [Architecture](#architecture)
- [Live Development Directories](#live-development-directories)
- [Cross-device Profiles](#cross-device-profiles)
- [Supported Tools](#supported-tools)
- [Build Scripts](#build-scripts)
- [Tech Stack](#tech-stack)
- [Roadmap](#roadmap)
- [FAQ](#faq)
- [Supported Platforms](#supported-platforms)
- [Contributing](#contributing)
- [License](#license)

</details>

---

## About the Project

SkillDo manages AI Agent Skills from a single source of truth (the Central Repo) and syncs them to all your coding tools. Use the **CLI** for automation, the **desktop app** for visual management, or let **agents** drive it programmatically via structured JSON output.

**Why SkillDo:**
- *One source of truth* — install a skill once in the Central Repo, sync everywhere (symlink → junction → copy triple fallback).
- *47 AI tools, one workflow* — Claude Code, Codex, Cursor, Windsurf, WorkBuddy, MiMo Desktop, MiMoCode, and 40 more, with per-tool global/project-level targets.
- *Agent-native* — every command speaks `--json`; agents discover `skilldo` via `SKILL.md` in their skill directories.

<p align="right">(<a href="#readme-top">back to top</a>)</p>

## Features

- **Explore**: browse curated skills and search online, install and sync to all detected tools in one click.
- **Tags**: create, rename, and delete custom tags on a dedicated page; jump to the matching skill list.
- **Tag filtering**: tag skills and filter My Skills by tag, including `no-tag` skills.
- **Global / project-level sync**: sync to the global directory (all projects) or scope to a single project.
- **Sync scope control**: switch a skill between global and project scope, manage project directories, filter by scope.
- **Skill detail**: click a skill to view full file content with tree browser, Markdown rendering, and 40+ language syntax highlighting.
- **Unified view**: see total Hub-hosted skills, scope badges, and per-tool status.
- **Migration takeover**: scan tools' existing skills, import them into the Central Repo, and sync in one click.
- **Multi-source import**: local directory / Git URL (with searchable multi-skill candidate selection and `.claude/skills/` support).
- **Update**: pull from source into the Central Repo and back-fill copy-mode targets.
- **New-tool detection**: prompt to sync all managed skills when a new tool is detected.

<p align="right">(<a href="#readme-top">back to top</a>)</p>

## Quick Start

### Install without cloning

```bash
# npm — the published package may lag behind GitHub Releases; use the scripts below for the latest version
npm install -g skilldo
```

One command launches an interactive installer — choose CLI, desktop app, or let your agent handle it:

```bash
curl -fsSL https://raw.githubusercontent.com/yancongya/skilldo/main/scripts/install.sh | bash
```

The installer detects your platform (macOS/Linux/Windows), shows what's already installed, and lets you pick:

| Option | What it installs | How |
|---|---|---|
| **CLI** | `skilldo` → `~/.local/bin` (macOS/Linux) or `%LOCALAPPDATA%\SkillDo\bin` (Windows, PATH added automatically) | Auto-download + SHA-256 verify |
| **Desktop** | `SkillDo.app` / `.exe` | Opens GitHub Releases to download |
| **Agent** | CLI via agent proxy | Copies a prompt for Claude Code / Codex / Cursor |

Direct links (no interactive menu):

```bash
# CLI only — macOS / Linux x64
curl -fsSL https://raw.githubusercontent.com/yancongya/skilldo/main/scripts/install-cli.sh | bash
```

```powershell
# CLI only — Windows PowerShell
irm https://raw.githubusercontent.com/yancongya/skilldo/main/scripts/install-cli.ps1 | iex
```

Releases include `skilldo-cli-macos-{aarch64,x86_64}.tar.gz`, `skilldo-cli-windows-{x64,arm64}.zip` and `skilldo-cli-linux-x64.tar.gz`, each with a `.sha256` file. The Linux x64 CLI asset is produced by the `release-cli-linux` job, so releases created before that job existed have no Linux asset — the installer tells you to build from source with `./scripts/build.sh cli` in that case. Linux arm64 and the Linux desktop app still need a source build. Cloning the source repository is only required for development.

### CLI (recommended for agents & automation)

```bash
# Install from GitHub
skilldo install --url https://github.com/anthropics/skills/tree/main/skills/skill-creator --yes

# Sync to all tools
skilldo sync --skill skill-creator --tool claude_code
skilldo sync --skill skill-creator --tool codex

# Check status
skilldo list --json
skilldo status --json
skilldo author detect --apply --json
skilldo project skills --path . --json

# Update all git-managed skills
skilldo update --all --yes

# Complete cross-device pipelines
skilldo device status --json
skilldo device pull --json
skilldo device publish --yes --json
# Explicitly include upstream Skill refresh after reviewing updates
skilldo device publish --yes --update-skills --json

# Browse the skill market
skilldo explore --query "rag" --json
```

### Desktop App

Download the `.dmg` for macOS or `.exe` for Windows from [Releases](https://github.com/yancongya/skilldo/releases). The GUI provides visual skill management, explore, and one-click sync. Linux can currently be built from source but is not part of the release matrix.

The desktop app checks for updates after startup and shows the Chinese release notes when a newer version is available. macOS users can download, install, and relaunch from the prompt. On Windows, the NSIS updater exits the running app automatically before installation. Manual checks remain available under **Settings → App updates**.

Because the updater signing key was established in v0.7.1, installations older than v0.7.1 must install a current release manually once. Windows v0.7.1 also requires one manual upgrade to the first release that includes the Windows updater manifest. Do not rotate the updater key for ordinary releases; losing it breaks the trusted update chain for installed clients.

### Development

```bash
git clone https://github.com/yancongya/skilldo.git
cd skilldo
npm install
npm run tauri:dev          # Desktop app (GUI + Rust backend)
npm run dev                # Web preview only (no backend)
./scripts/build.sh         # Build for current platform
```

<p align="right">(<a href="#readme-top">back to top</a>)</p>

## CLI Commands

All commands support `--json` for agent-friendly structured output and `--yes` to skip confirmations. The desktop buttons and `scripts/skilldo-pull|publish` (`.sh`/`.bat`) call the same shared pipeline.

<details>
  <summary>Show all commands</summary>

| Command | Description |
|---------|-------------|
| `skilldo list [--json]` | List managed skills and sync targets |
| `skilldo status [--json]` | Show which of 47 AI tools are installed |
| `skilldo device status\|pull\|publish [--yes] [--json]` | Inspect, retrieve, or publish complete cross-device state |
| `skilldo author status\|detect\|set [--json]` | Detect or configure the current environment author without exposing the `gh` token |
| `skilldo project skills [--path <project>] [--json]` | Discover project-local Skills with parent Git repository, revision, and repository-relative paths |
| `skilldo explore [--query Q] [--json]` | Browse the skill market |
| `skilldo install --url <repo> [--name] [--yes]` | Install from git URL or local path |
| `skilldo sync --skill <name> --tool <key> [--scope project --project-path <path>]` | Sync globally or into one project |
| `skilldo unsync --skill <name> --tool <key> [--scope project --project-path <path>]` | Remove a global or project target |
| `skilldo config get\|set <key> [value] [--stdin] [--json]` | Read/write scalar or structured config; use stdin for secrets |
| `skilldo github token-set --stdin` | Store a token from stdin without placing it in command arguments |
| `skilldo github token-get` | Report whether a token is configured; never reveal its value |
| `skilldo github token-validate` | Validate the stored token |
| `skilldo update --skill <name> [--yes]` | Update from source (auto git pull) |
| `skilldo track-local --skill <name> --path <dir> [--yes]` | Track a validated local Skill directory; preserve old Git provenance without performing Git operations |
| `skilldo link-local [--skill <name>] --path <dir> [--yes]` | Make the central entry a live link to an external development directory (no copying) |
| `skilldo update --all [--yes]` | Update all git-managed skills |
| `skilldo delete --skill <name> [--yes]` | Delete skill and all targets |
| `skilldo push --skill <name> [-m "msg"]` | Commit & push git-managed skill |
| `skilldo sources list [--json]` | List explore sources |
| `skilldo backup file [path] [--json]` | Export a complete SQLite snapshot without local authentication credentials |
| `skilldo backup webdav [--json]` | Upload the complete snapshot without local authentication credentials |
| `skilldo restore file <path> [--json]` | Validate and restore a local snapshot |
| `skilldo restore webdav [--json]` | Validate and restore the WebDAV snapshot |
| `skilldo profile check [--json]` | Verify the WebDAV collection with a read-only PROPFIND, then check the Profile with GET |
| `skilldo profile status [--json]` | Preview the WebDAV profile merge without writing |
| `skilldo profile sync [--yes] [--update-skills] [--json]` | Merge and apply the shared profile; refresh upstream Skills only with `--update-skills` |
| `skilldo repair sources [--apply] [--json]` | Audit local records and promote verified Git-worktree sources |
| `skilldo repair source --skill <name> --url <repo> [--subpath <path>] [--apply] [--json]` | Verify a remote Skill identity, then reconnect one source |
| `skilldo repair origin --skill <name> --url <repo> [--subpath <path>] (--dry-run\|--apply) [--json]` | Migrate a verified Git Skill from a manual local-copy override to Git updates |
| `skilldo profile export <path> [--json]` | Export a portable Profile without WebDAV |
| `skilldo profile import <path> [--strategy abort\|local\|remote] [--json]` | Merge an offline Profile |
| `skilldo profile resolve --strategy local\|remote [--json]` | Resolve current WebDAV conflicts and synchronize |

</details>

<p align="right">(<a href="#readme-top">back to top</a>)</p>

## Architecture

```
┌─────────────┐     ┌─────────────┐     ┌──────────────┐
│  CLI (clap)  │     │  GUI (React)│     │  Agent scripts│
└──────┬──────┘     └──────┬──────┘     └──────┬───────┘
       │                   │                    │
       └─────────┬─────────┘                    │
                 │                              │
          ┌──────▼──────┐              ┌────────▼────────┐
          │  core/ (Rust)│◄─────────────│  SKILL.md      │
          │  Pure logic  │              │  Agent discovery│
          └──────┬──────┘              └─────────────────┘
                 │
          ┌──────▼──────┐
          │   SQLite     │
          │  (shared db) │
          └──────────────┘
```

- **Three front-ends** share one `core/` engine and one SQLite database
- CLI and GUI state stay in sync automatically
- Agents discover `skilldo` via `SKILL.md` in their skill directories

<p align="right">(<a href="#readme-top">back to top</a>)</p>

## Live Development Directories

By default `install --url <local-path>` **copies** a directory into the Central Repo, so later edits in the original folder do not propagate. Use `link-local` when the folder you develop in should stay the single source of truth:

```bash
# One-time registration. The central entry becomes a junction (Windows) or symlink (macOS/Linux).
skilldo link-local --skill my-skill --path D:\dev\my-skill --yes

# Distribute to a tool. Targets that already exist keep working without being rebuilt.
skilldo sync --skill my-skill --tool claude_code
```

```
D:\dev\my-skill  ──live link──▶  ~/.skillshub/my-skill  ──junction──▶  ~/.claude/skills/my-skill
```

- Editing the development directory is visible through the central path and every synced agent **immediately**, with no `update` or `sync` step. The chain resolves to the same file, so an edit made from an agent side is visible in the development directory too.
- `update --skill` is a no-op for linked skills; it will never replace the link with a stale copy. `update --all` still refreshes git-managed skills only.
- `delete` removes only the links. Your development directory is never deleted.
- Converting a skill that already has a materialised central copy keeps it as a `.skilldo-old-link-*` sibling instead of deleting it.
- The source must contain `SKILL.md` and live outside the Central Repo. Link creation must succeed: a silent copy fallback is refused, because a copy would stop edits from propagating.

<p align="right">(<a href="#readme-top">back to top</a>)</p>

## Cross-device Profiles

On every new device, install either the desktop app or standalone CLI, then configure the same WebDAV endpoint. The NAS filesystem path is not entered on clients; use its HTTPS WebDAV URL and remote directory.

```bash
skilldo config set webdav.url "https://dav.example.com" --json
skilldo config set webdav.user "username" --json
printf '%s' 'password' | skilldo config set webdav.password --stdin --json
skilldo config set webdav.remote_dir "services/skillsdo" --json

# Verify saved non-secret values and test remote Profile access (read-only PROPFIND + GET)
skilldo config get webdav --json
skilldo profile check --json
# Preview the merge; this does not upload or apply Skills
skilldo device status --json

# Retrieve and merge the shared state
skilldo device pull --json
```

In the desktop app, enter the same values under Settings → WebDAV, save them, choose **Check device state**, then **Get updates from other devices**. To publish changes back after reviewing them, use **Publish to other devices** or `skilldo device publish --yes --json`.

The WebDAV URL must use HTTPS because WebDAV authentication uses HTTP Basic Auth. Plain HTTP is rejected for remote hosts. The endpoint must allow authenticated `PROPFIND` and `GET` for read checks. The first publish creates a missing remote directory with `MKCOL` and uploads the Profile with conditional `PUT`; the WebDAV account and any proxy in front of it must allow those methods and the account must have directory-create and write permission. `profile check` is read-only and reports a missing remote directory; it never creates it. The versioned `skilldo-profile.json` stores portable desired state: Git/package Skill sources and revisions, standard global targets, tags, manual origin rules, language, cache policy, and Explore sources. Git-managed Skills are cloned or pulled on the receiving computer. Independent Skill lists, tags, and targets are merged as a union.

Use the DNS hostname covered by the server certificate's Subject Alternative Name (SAN) in the HTTPS URL; connecting by IP or an unlisted alias will fail hostname validation. SkillDo keeps TLS certificate validation enabled and uses the CA roots bundled with its HTTP client. A private or self-signed CA must be supported by that trust set; SkillDo does not offer a certificate-validation bypass or per-server CA setting. If a connection reports a TLS certificate error, confirm the URL hostname and have the WebDAV administrator provide a certificate chaining to a trusted CA.

Passwords, WebDAV credentials, storage paths, custom scan directories, per-tool path overrides, project targets, and local-only Skills never enter the Profile. A new device must enter WebDAV credentials once before it can download anything. `config get` deliberately redacts the password. Deletions are reported as pending unless explicitly confirmed. Concurrent edits are merged against each device's last synchronized base; the upload uses WebDAV ETags to prevent overwriting a newer remote revision.

If an older import was incorrectly recorded as local, run `skilldo repair sources --json` first. The audit reads standard `.agents/.skill-lock.json` provenance, content-matched Codex plugin manifests, and real Git worktrees. Review the structured report, then use `skilldo repair sources --apply --json`. Ambiguous central copies remain unresolved. For a confirmed source that lacks local metadata, use `repair source`; SkillDo clones the remote and verifies the selected directory contains a matching `SKILL.md` before writing. When a local checkout is the desired authority, use `track-local` and then `update --skill`; this copies the current working tree without fetching or resetting it. Source repair preserves existing `publish_strategy=none`; it never grants Git push capability just because a repository owner matches.

For a Git Skill whose older manual override pinned updates to `local_copy`, preview `skilldo repair origin --skill <name> --url <recorded-repository> --subpath <recorded-path> --dry-run --json`. Before applying, create a full-state backup with `skilldo backup file <path> --json`; new backups exclude stored GitHub and WebDAV credentials. Then rerun the reviewed migration with `--apply`. The migration verifies the registered remote and Skill directory, updates only the origin record in one transaction, and leaves the Skill record and all target registrations intact.

The separate `skilldo-backup.json` v2 format embeds a consistent SQLite image as Base64 with a SHA-256 checksum. It preserves database data while clearing GitHub and WebDAV passwords. Restore keeps credentials configured on the current device and ignores credentials in older v2 files. Repository working trees and local-only skill files are filesystem content, not database data; use the Profile/Git flow to reconstruct repository skills on another computer.

<p align="right">(<a href="#readme-top">back to top</a>)</p>

## Supported Tools

SkillDo supports **47** AI coding tools. Project-level skill directories are relative to the selected project root. Tools marked "not supported" have no confirmed project-level skill directory and only support global sync.

| tool key | Tool | Global skills directory (relative to ~) | Project-level skills directory (relative to project root) | Detected if present (relative to ~) |
| --- | --- | --- | --- | --- |
| `cursor` | Cursor | `.cursor/skills` | `.agents/skills` | `.cursor` |
| `claude_code` | Claude Code | `.claude/skills` | `.claude/skills` | `.claude` |
| `codex` | Codex | `.codex/skills` | `.agents/skills` | `.codex` |
| `opencode` | OpenCode | `.config/opencode/skills` | `.agents/skills` | `.config/opencode` |
| `antigravity` | Antigravity | `.gemini/antigravity/skills` | `.agents/skills` | `.gemini/antigravity` |
| `amp` | Amp | `.config/agents/skills` | `.agents/skills` | `.config/agents` |
| `kimi_cli` | Kimi Code CLI | `.config/agents/skills` | `.agents/skills` | `.config/agents` |
| `augment` | Augment | `.augment/skills` | `.augment/skills` | `.augment` |
| `openclaw` | OpenClaw | `.openclaw/skills` | `skills` | `.openclaw` |
| `copaw` | Copaw | `.copaw/skill_pool` | `.copaw/skill_pool` | `.copaw` |
| `cline` | Cline | `.agents/skills` | `.agents/skills` | `.agents` |
| `codebuddy` | CodeBuddy | `.codebuddy/skills` | `.codebuddy/skills` | `.codebuddy` |
| `command_code` | Command Code | `.commandcode/skills` | `.commandcode/skills` | `.commandcode` |
| `continue` | Continue | `.continue/skills` | `.continue/skills` | `.continue` |
| `crush` | Crush | `.config/crush/skills` | `.crush/skills` | `.config/crush` |
| `junie` | Junie | `.junie/skills` | `.junie/skills` | `.junie` |
| `iflow_cli` | iFlow CLI | `.iflow/skills` | `.iflow/skills` | `.iflow` |
| `kiro_cli` | Kiro CLI | `.kiro/skills` | `.kiro/skills` | `.kiro` |
| `kode` | Kode | `.kode/skills` | `.kode/skills` | `.kode` |
| `mcpjam` | MCPJam | `.mcpjam/skills` | `.mcpjam/skills` | `.mcpjam` |
| `mistral_vibe` | Mistral Vibe | `.vibe/skills` | `.vibe/skills` | `.vibe` |
| `mux` | Mux | `.mux/skills` | `.mux/skills` | `.mux` |
| `openclaude` | OpenClaude IDE | `.openclaude/skills` | `.openclaude/skills` | `.openclaude` |
| `openhands` | OpenHands | `.openhands/skills` | `.openhands/skills` | `.openhands` |
| `pi` | Pi | `.pi/agent/skills` | `.pi/skills` | `.pi` |
| `qoder` | Qoder | `.qoder/skills` | `.qoder/skills` | `.qoder` |
| `qoderwork` | QoderWork | `.qoderwork/skills` | `.qoderwork/skills` | `.qoderwork` |
| `qwen_code` | Qwen Code | `.qwen/skills` | `.qwen/skills` | `.qwen` |
| `trae` | Trae | `.trae/skills` | `.trae/skills` | `.trae` |
| `trae_cn` | Trae CN | `.trae-cn/skills` | `.trae/skills` | `.trae-cn` |
| `zencoder` | Zencoder | `.zencoder/skills` | `.zencoder/skills` | `.zencoder` |
| `neovate` | Neovate | `.neovate/skills` | `.neovate/skills` | `.neovate` |
| `pochi` | Pochi | `.pochi/skills` | `.pochi/skills` | `.pochi` |
| `adal` | AdaL | `.adal/skills` | `.adal/skills` | `.adal` |
| `kilo_code` | Kilo Code | `.kilocode/skills` | `.kilocode/skills` | `.kilocode` |
| `roo_code` | Roo Code | `.roo/skills` | `.roo/skills` | `.roo` |
| `goose` | Goose | `.config/goose/skills` | `.goose/skills` | `.config/goose` |
| `gemini_cli` | Gemini CLI | `.gemini/skills` | `.agents/skills` | `.gemini` |
| `github_copilot` | GitHub Copilot | `.copilot/skills` | `.agents/skills` | `.copilot` |
| `clawdbot` | Clawdbot | `.clawdbot/skills` | `.clawdbot/skills` | `.clawdbot` |
| `droid` | Droid | `.factory/skills` | `.factory/skills` | `.factory` |
| `windsurf` | Windsurf | `.codeium/windsurf/skills` | `.windsurf/skills` | `.codeium/windsurf` |
| `moltbot` | MoltBot | `.moltbot/skills` | `.moltbot/skills` | `.moltbot` |
| `hermes_agent` | Hermes Agent | `.hermes/skills` | not supported | `.hermes` |
| `workbuddy` | WorkBuddy | `.workbuddy/skills` | `.workbuddy/skills` | `.workbuddy` |
| `mimo_desktop` | MiMo Desktop | `.claude/skills` | `.claude/skills` | `Library/Application Support/Xiaomi MiMo` |
| `mimocode` | MiMoCode | `.config/mimocode/skills` | `.mimocode/skills` | `.config/mimocode` |

> Tool count is generated from source via `readme-please`'s `gen_tool_table.py` — keep it in sync, do not hand-edit.

Full path rules and detection logic are in [`src-tauri/src/core/tool_adapters/mod.rs`](src-tauri/src/core/tool_adapters/mod.rs).

<p align="right">(<a href="#readme-top">back to top</a>)</p>

## Build Scripts

```bash
./scripts/build.sh            # macOS DMG
./scripts/build.sh universal  # Universal DMG (Intel + Apple Silicon)
./scripts/build.sh cli        # CLI binary only
./scripts/build.sh release    # Build + install CLI to ~/.local/bin
./scripts/build.sh cli-cross  # Cross-compile CLI (macOS + Linux x64/arm64)
./scripts/build.sh win        # Windows NSIS installer
./scripts/build.sh linux      # Linux AppImage + deb
./scripts/build.sh clean      # Full clean: target/ + dist/ + output/ (next build recompiles from scratch)
./scripts/build.sh slim       # Trim cache: drop debug/ + packaging leftovers, keep release/ incremental
```

Build artifacts are collected to `out/` with intermediates cleaned up. A packaged build (`release` / `universal` / `cli-cross`) trims the build cache automatically afterwards — `cargo`'s `target/` only ever grows, and `debug/` is never used by a release bundle. Set `KEEP_BUILD_CACHE=1` to keep the full cache.

Pushes to `main` are released automatically after CI succeeds when changes affect application or CLI code. The automation increments the patch version, promotes the Unreleased changelog into a Chinese version section, creates the tag, and dispatches the existing signed macOS/Windows release workflow. Documentation-only changes, the generated featured catalog, commits containing `[skip release]`, and failed CI runs do not publish a release.

Per-system build commands (from `package.json`):

- macOS (dmg): `npm run tauri:build:mac:dmg`
- macOS (universal dmg): `npm run tauri:build:mac:universal:dmg`
- Windows (MSI): `npm run tauri:build:win:msi`
- Windows (NSIS exe): `npm run tauri:build:win:exe`
- Windows (MSI + NSIS): `npm run tauri:build:win:all`
- Linux (deb): `npm run tauri:build:linux:deb`
- Linux (AppImage): `npm run tauri:build:linux:appimage`
- Linux (deb + AppImage): `npm run tauri:build:linux:all`

<p align="right">(<a href="#readme-top">back to top</a>)</p>

## Tech Stack

- **Frontend**: React 19 + TypeScript + Vite 7 + Tailwind CSS 4
- **Backend**: Rust (Tauri 2) + SQLite (rusqlite) + libgit2
- **CLI**: clap + same core engine as the desktop app
- **Sync**: Symlink → junction (Windows) → copy (triple fallback)

<p align="right">(<a href="#readme-top">back to top</a>)</p>

## Roadmap

- [x] Desktop app (macOS + Windows) with visual skill management
- [x] Standalone CLI with structured `--json` output
- [x] Cross-device profiles via WebDAV
- [ ] First-class Linux release matrix (deb + AppImage in release pipeline)
- [ ] More AI tools and refined project-level path detection
- [ ] Richer Explore marketplace and curated catalogs

See [open issues](https://github.com/yancongya/skilldo/issues) for the full list.

<p align="right">(<a href="#readme-top">back to top</a>)</p>

## FAQ

- **Where do skills live?** The Central Repo defaults to `~/.skillshub` and is configurable in Settings.
- **Can I keep developing a skill in its own folder?** Yes — `skilldo link-local --skill <name> --path <dir> --yes` makes the Central Repo entry a live link to that folder, so edits reach every synced agent immediately (see [Live Development Directories](#live-development-directories)). A plain `install --url <local-path>` copies instead, and `track-local` still needs `update --skill` after each edit.
- **What are tags for?** Tags only help you find and organize skills; they do not change a skill's sync directory or which tools can use it.
- **What is project-level sync?** A shared skill is still stored once in the Central Repo; the project directory is just a sync target. Project-owned skills should be committed directly to the parent project's Git repo. The cross-device Profile stores only the repo URL, branch/revision, and repo-relative paths — never another computer's absolute project path.
- **Why is Cursor forced to Copy?** Cursor does not currently support symlink/junction skill directories, so syncing to Cursor always uses directory copy.
- **Why does it sometimes fall back to Copy?** The default is a junction on Windows / symlink on macOS (directory symlinks need elevation on Windows), but link creation can still fail due to permissions/policy. SkillDo cleans up a half-created junction, prints a warning to stderr and then falls back to a directory copy — it is never a silent fallback. Re-running `sync` on a healthy link is a no-op; it does not replace the link with a copy.
- **What does `TARGET_EXISTS|...` mean?** The target directory already exists and is not overwritten by default (for safety). Clean the target first, or retry through the explicit takeover/overwrite flow.
- **macOS Gatekeeper note** (unsigned/unnotarized builds may behave differently across macOS versions): if you see "damaged / cannot verify developer", run `xattr -cr "/Applications/SkillDo.app"` ([ref](https://v2.tauri.app/distribute/#macos)).
- **Why does the Linux CLI fail on an older release?** The Linux x64 CLI asset is published by the `release-cli-linux` workflow job. Releases created before that job existed only contain macOS/Windows CLI archives; either update to a newer release or build from source with `./scripts/build.sh cli`. Linux arm64 has no prebuilt CLI.

<p align="right">(<a href="#readme-top">back to top</a>)</p>

## Supported Platforms

- **macOS** — verified
- **Windows** — expected per architecture, not locally verified
- **Linux** — x64 CLI prebuilt from the `release-cli-linux` job; arm64 CLI / desktop app build from source

<p align="right">(<a href="#readme-top">back to top</a>)</p>

## Contributing

1. Fork the repository
2. Create your feature branch (`git checkout -b feature/amazing-feature`)
3. Commit your changes (`git commit -m 'Add some amazing feature'`)
4. Push to the branch (`git push origin feature/amazing-feature`)
5. Open a Pull Request

Please run `npm run check` before submitting. Code changes affecting app/CLI trigger an automatic release after CI; add `[skip release]` to the commit message to suppress it.

<p align="right">(<a href="#readme-top">back to top</a>)</p>

## License

Distributed under the [MIT License](LICENSE).
