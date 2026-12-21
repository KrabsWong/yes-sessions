# Releases

[Documentation](README.md) · [中文](../zh/RELEASES.md) · English

## 11.12.0

- Upgrade the **Token usage** trend chart with **Bar** (stacked) and **Line** modes, plus **Total**, **By model** (top 9 models + `Others`), and **Cache split** (`Cached`, `Uncached input`, `Input (cache unknown)`, `Output`) breakdowns, compact Y-axis ticks, wrapping legends, and hover breakdown tooltips.

## 11.11.0

- Detect sessions running in linked Git worktrees and display a worktree badge in the detail header and companion metadata bar.
- Split header action visibility into independent default-off toggles in **Settings → Experience** for **Export HTML** (`Show export action`) and **Resume** (`Show resume action`).

## 11.10.2

- Add four **Content width** presets in **Settings → General**: `Compact` (760 px), `Standard` (960 px), `Wide` (1200 px), and `Full` (100%).

## 11.10.1

- Improve parsing and rendering of system messages (including OpenCode v2 synthetic and compaction messages) into aligned, collapsible cards with subtype icons/labels, exit/status badges, single-line summaries, and subagent jump actions.

## 11.10.0

- Add **Antigravity** session support (`~/.gemini/antigravity-cli`), including subagents, media attachments, `agy --conversation` resume, and clickable cross-provider links to OpenCode sessions that open in a companion side window.
- Optimize CodeBuddy CLI session listing with a persistent summary cache (`codebuddy-summary-cache.json`) and two-phase loading.

## 11.9.0

- Upgrade UI framework to `gpui-kit` 0.13 and `gpui-webview`.
- Add the **Include archived sessions** setting in **Settings → Experience** for OpenCode, marking archived sessions with an **Archived** badge.

## 11.8.2

- Read externalized `session_part` rows for OpenCode v2 messages and format pure JSON assistant replies as syntax-highlighted JSON blocks or a virtualized formatted JSON viewer.

## 11.8.1

- Add static HTML session export. The main conversation and loadable subagent pages are saved together with in-page role filters, following the current language, reading layout, reasoning visibility, and tool-folding settings. Remote images are omitted, and sub-sessions that cannot be loaded are listed in the report.
- Move Rust CI and Release to the supported `macos-15` arm64 runner and upgrade the artifact upload action to Node.js 24.

GitHub Releases continues to generate detailed release notes automatically. This page records the main user-facing changes.
