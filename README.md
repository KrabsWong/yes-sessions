# Yes Sessions

**Browse, search, analyze, and resume your AI coding sessions in one native macOS app.**

English · [中文](README.zh.md)

Yes Sessions brings local history from CodeBuddy CLI, CodeBuddy CN, WorkBuddy, Claude Code, OpenCode, Codex CLI, Antigravity, Cursor, and Pi into a native macOS workspace. Find earlier requests, inspect tool activity and token usage, preview workspace files and diffs, or jump back to the terminal without digging through log files.

| Dark | Light |
| :--- | :--- |
| <img width="500" alt="image" src="https://github.com/user-attachments/assets/1ac3ade6-cbae-4e4f-9843-5d90ea381f23" /> | <img width="500" alt="image" src="https://github.com/user-attachments/assets/b38748d7-37a4-467d-a430-ae11c24cb84a" /> |

### Token Usage Dashboard

Track locally recorded usage across tools, projects, models, and sessions with **Bar** / **Line** trend charts, **Total** / **By model** / **Cache split** breakdowns, and cache hit rate metrics:

<img width="500" alt="image" src="https://github.com/user-attachments/assets/fed4cc4b-9eaf-4056-8ce2-be7a7692aab3" />

[Download](https://github.com/KrabsWong/yes-sessions/releases/latest) · [User guide](docs/en/USER_GUIDE.md) · [FAQ](docs/en/FAQ.md) · [Releases](docs/en/RELEASES.md) · [Report an issue](https://github.com/KrabsWong/yes-sessions/issues)

## What you can do

- **Recover context**: Browse sessions by project, date, or working directory, with Git worktree indicators and optional archived OpenCode session visibility. Search messages, tool content, and session metadata across the active tool (`⇧⌘F`) with time-range, working-directory, and message-role filters, then jump directly to matching turns.
- **Analyze token usage**: Aggregate locally recorded tokens by tool, project, model, session, or main/subagent split across preset or custom date ranges. Inspect daily trends in Bar or Line charts with Total, By model, and Cache split breakdowns.
- **Follow the work**: Read Markdown, syntax-highlighted code, formatted JSON replies, reasoning, tool calls, attachments, Mermaid diagrams, and subagent trees. Expand collapsible system cards (subagent results, background shells, context compactions, injected context) or open linked OpenCode or Pi sessions triggered from Antigravity or OpenCode in a side companion window.
- **Inspect code and changes**: Browse the current project tree, search filenames, preview text and images, and review staged, unstaged, and untracked Git diffs in unified or side-by-side views.
- **Export shareable snapshots**: Save a main session and its loadable subagent pages as self-contained static HTML with in-page role filters (enable the Export HTML header button in **Settings → Experience**). Exports respect current reading settings and omit remote images.
- **Resume in a terminal**: Hand supported CLI sessions off to Ghostty, Kitty, or Terminal.app directly from the session header (enable the Resume header button in **Settings → Experience**).
- **Read comfortably**: Jump between prompts via the right-edge question navigator or `g g` / `Shift+G`, keep your reading position as new messages arrive, and customize language, theme, chat layout (left-aligned or bubbles), and reading width presets (`Compact`, `Standard`, `Wide`, `Full`).

## Supported tools

| Tool | Browse and search local history | Resume in a terminal |
| --- | --- | --- |
| CodeBuddy CLI | Yes (with summary cache and fast listing) | Yes (`codebuddy`) |
| CodeBuddy CN (IDE) | Yes (separates IDE context from user prompts) | No |
| WorkBuddy | Yes (local sessions and subagents) | No |
| Claude Code | Yes | Yes (`claude`) |
| OpenCode | Yes (v1 and v2 data, optional archived sessions, linked Pi side views) | Yes (`opencode` / `opencode2`) |
| Codex CLI | Yes | Yes (`codex`) |
| Antigravity | Yes (with linked OpenCode and Pi side views) | Yes (`agy`) |
| Cursor | Yes (IDE chats and agent transcripts) | No |
| Pi | Yes (local JSONL sessions and tree branches) | Yes (`pi`) |

Displayed details depend on what the source tool saved locally. Yes Sessions does not reconstruct missing messages or provide model services; resuming a session requires the corresponding CLI to be installed and configured.

## Installation

Requires an **Apple Silicon Mac running macOS 13 Ventura or later**. Intel, Windows, and Linux packages are not currently available.

### Homebrew

```bash
brew tap krabswong/yes-sessions
brew trust krabswong/yes-sessions
brew install --cask yes-sessions
```

If Homebrew reports that the tap is untrusted, run `brew trust krabswong/yes-sessions` first, then retry installation.

To update:

```bash
brew update
brew upgrade --cask yes-sessions
```

### Download manually

Download `Yes-Sessions-<version>-arm64.dmg` from [GitHub Releases](https://github.com/KrabsWong/yes-sessions/releases/latest), open it, and drag `Yes Sessions.app` into **Applications**.

Check the release notes for signing and notarization status.

On first launch, if macOS says it cannot verify that the app is free of malware and offers to move it to the Trash, close that alert and open **System Settings → Privacy & Security**. Under Security, find the message that the app was blocked, choose **Open Anyway**, and confirm when prompted. Make sure the installer came from the official GitHub Releases page above; managed devices may restrict this option.

See the [installation script reference](docs/en/INSTALL_SCRIPT.md) for an optional interactive CLI installer.

## Getting started

1. Generate local session history in one of the supported tools, then launch Yes Sessions.
2. Choose a tool in the sidebar, group by **Date** or **Directory**, and click a session to read its transcript.
3. Press `⌘F` to search within the current conversation, or `⇧⌘F` to search across all sessions for the selected tool.
4. Click the chart icon in the title bar to open **Token usage**, or the right-side panel toggle to browse workspace **Files** and Git **Changes**.

Press `⌘,` to open **Settings** and customize language, light/dark/system theme, detail reading width (`Compact` / `Standard` / `Wide` / `Full`), preferred terminal, and **Experience** toggles (such as **Show export action**, **Show resume action**, **Include archived sessions**, **Show thinking**, and **Chat layout**). See the [user guide](docs/en/USER_GUIDE.md) for full details.

## Data and privacy

Browsing, searching, and usage analytics run locally against files and SQLite databases in your macOS user directory. No model API keys or cloud accounts are required. Settings and window state are stored locally under `~/Library/Application Support/yes-sessions/`, and rebuildable caches live under `~/Library/Caches/yes-sessions/`. See [Data and privacy](docs/en/DATA_AND_PRIVACY.md) for exact source paths and access boundaries.

The Files and Changes panel provides a read-only view of your **current workspace on disk**, not historical snapshots from when a conversation happened. Resuming a session launches the original CLI, whose network requests, file edits, and costs are governed by that tool.

## Documentation and contributions

- [Documentation index](docs/en/README.md): installation, usage, troubleshooting, and maintenance.
- [Development and contributions](docs/en/CONTRIBUTING.md): local builds, validation, issue reports, and pull requests.
- [Release process](docs/en/RELEASE_PIPELINE.md): versioning, signing, notarization, and Homebrew distribution.

Built in Rust with GPUI Kit for a native macOS experience. Only Mermaid diagrams use the system WKWebView; no browser engine is bundled.

## License

Declared under the MIT license in [Cargo.toml](Cargo.toml). Third-party components retain their own licenses; see [third-party notices](crates/yes-app/third-party/).
