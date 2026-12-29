# Data and privacy

[Documentation](README.md) · [中文](../zh/DATA_AND_PRIVACY.md) · English

## Session sources

Yes Sessions reads local data under the current macOS user’s home directory. No file import or model API key is required.

| Source | Default location |
| --- | --- |
| CodeBuddy CLI | `~/.codebuddy/projects/<project>/*.jsonl` and `~/.codebuddy/sessions/*.json` |
| CodeBuddy CN | `~/Library/Application Support/CodeBuddyExtension/Data/<account>/CodeBuddyIDE/<user>/history/<workspace>/<session>/` |
| WorkBuddy | `~/.workbuddy/workbuddy.db` and `~/.workbuddy/projects/<project>/*.jsonl` |
| Claude Code | `~/.claude/projects/<project>/*.jsonl` |
| OpenCode | `~/.local/share/opencode/opencode.db` |
| Codex CLI | `~/.codex/sessions/**/*.jsonl` and `~/.codex/session_index.jsonl` |
| Antigravity | `~/.gemini/antigravity-cli/conversation_summaries.db` and `~/.gemini/antigravity-cli/brain/<conversation_id>/.system_generated/logs/transcript_full.jsonl` (or `transcript.jsonl`) |
| Cursor (including versions renamed to Grok Build) | `~/Library/Application Support/Cursor/User/globalStorage/state.vscdb` (and `profiles/*/globalStorage/state.vscdb` when present), `~/.cursor/projects/*/agent-transcripts/*/*.jsonl`, `~/.grok/agent-host-daemon/projects/*/agent-transcripts/**/*.jsonl`, `~/.grok/agent-host-daemon/sessions/*/meta.json`, and `~/Library/Application Support/Cursor/logs/**/Cursor Structured Logs*.log` |
| Pi | `~/.pi/agent/sessions/**/*.jsonl` (overridable with `PI_CODING_AGENT_SESSION_DIR` or `sessionDir` in `<agent dir>/settings.json`) |

Session lists use lightweight reads (and CodeBuddy CLI additionally accelerates warm listings with a summary cache and two-phase loading). Cross-session search reads session metadata and message bodies within the selected tool’s scope, and may read tool content. Usage statistics scan local session records and save a rebuildable index cache. Supported OpenCode v1/v2 data (including `session_part` rows) is parsed with migrated sessions deduplicated.

### CodeBuddy CN coverage

The list reads the IDE’s saved indexes. Details load indexed messages, including saved reasoning, tool calls and results, images, and request-level usage. Workspace paths are recovered from CodeBuddy CN’s `User/workspaceStorage` data. Empty sessions without displayable content are omitted.

IDE-supplied environment information and rules are collapsed by default; the original message remains available to copy. This changes presentation without rewriting source records. Messages never saved locally, deleted history, and missing attachments cannot be recovered.

### WorkBuddy coverage

The SQLite index is opened read-only. The list includes local sessions that are not marked deleted and have local JSONL transcripts, plus their subagent records. Details and search reuse the CodeBuddy format parser for messages, reasoning, tool calls and results, attachments, and recorded usage. Cloud sessions and terminal resume are not supported. The index has no message counts, so the sidebar shows session and subagent counts only.

### OpenCode coverage

`~/.local/share/opencode/opencode.db` is opened read-only for supported OpenCode v1 and v2 tables, with migrated sessions deduplicated. When a shell tool call invokes a Pi `pi` command and the local Pi sessions directory exists, Yes Sessions lazily reads that directory to link the matching Pi session for side-view inspection. Pi session loading is skipped when no shell command mentions Pi or the Pi sessions directory is absent. Ephemeral or informational Pi invocations such as `pi --no-session`, `pi --help`, and `pi --version` are not linked.

### Antigravity coverage

`conversation_summaries.db` is opened read-only to list sessions and subagents. Opening a session reads its local transcript (`transcript_full.jsonl`, falling back to `transcript.jsonl`), media attachments, reasoning, tool calls/results, and token usage. Antigravity stores `input_tokens` as uncached input only; Yes Sessions adds `cache_read_tokens` (and cache writes when present) to report total input, so cache hit rate is calculated against the full prompt size. When a `run_command` tool call invokes `opencode run ...` or a Pi `pi` command, Yes Sessions queries `~/.local/share/opencode/opencode.db` or the local Pi sessions directory read-only (if present) to link the matching OpenCode or Pi session for side-view inspection. Paired tool results’ `Created At:` and `Completed At:` execution timestamps extend the Pi matching window when an approval delay separates the tool call from execution. Ephemeral or informational Pi invocations such as `pi --no-session`, `pi --help`, and `pi --version` are not linked.

### Pi coverage

Pi sessions are read-only JSONL files under `~/.pi/agent/sessions/**/*.jsonl` (or the directory configured by `PI_CODING_AGENT_SESSION_DIR` or `sessionDir` in `~/.pi/agent/settings.json`). Session lists read bounded head and tail windows of each file; opening a session or searching reads the full transcript. Pi stores prompts, reasoning, tool calls and results, bash executions, compaction and branch summaries, custom messages, and token usage. Tree sessions use the active branch from the latest entry back through its parents. Pi records uncached input, so Yes Sessions adds cache reads and cache writes to report total input and calculate cache hit rate against the full prompt size. Pi sessions can be resumed in a terminal with `pi --session <id>`.

### Cursor coverage

Cursor’s global `state.vscdb` databases are opened read-only to list non-draft composer sessions and read their message bubbles, reasoning, tool calls/results, workspace paths, model names, and recorded token counts. For workspace edits where Cursor saved `composer.content.*` snapshots, the edit tool card shows the before/after diff. When a session has no stored message bubbles but a local `~/.cursor/projects/*/agent-transcripts/*/*.jsonl` transcript exists, the transcript is read as a fallback. Versions renamed to Grok Build store agent sessions under `~/.grok/agent-host-daemon/projects/*/agent-transcripts/**/*.jsonl` (including sub-agent transcripts under `subagents/`), with titles, timestamps, archive state, and workspace paths in `~/.grok/agent-host-daemon/sessions/*/meta.json`. Sessions with only a transcript are listed from these directories. Drafts, empty sessions, and unrecoverable messages are omitted. Cursor sessions are browse-only and cannot be resumed in a terminal.

For token usage, Yes Sessions reads Cursor’s structured logs (`~/Library/Application Support/Cursor/logs/**/Cursor Structured Logs*.log`) to recover exact per-request `inputTokens`, `outputTokens`, and `cacheReadTokens` when those logs are still present, matching each request to its conversation and user turn. Older sessions whose logs have been pruned fall back to the local database: later user turns store a `contextWindowStatusAtCreation.tokensUsed` snapshot, reported as input and total tokens, and a session without any snapshot uses its final `contextTokensUsed` value for the last reply. Output and cache counts remain unknown for those fallback records rather than being estimated.

## What the app stores

The app’s configuration directory is `~/Library/Application Support/yes-sessions/`, including:

- `settings.json`: language, theme, content width, chat layout, terminal preferences, and experience toggles.
- `window-state.json`: window position, dimensions, and related state.

Rebuildable caches are stored separately in `~/Library/Caches/yes-sessions/`:

- `token-usage-v1.json`: cached token-usage index used by the Token usage dashboard.
- `codebuddy-summary-cache.json`: cached CodeBuddy CLI session summaries keyed by file size and modification time.

Opening an embedded attachment may create a file in the system temporary directory for an external app to open. Save as writes to the location you choose.

## Local access and external actions

Session browsing, searching, usage aggregation, and project previews run locally. Previews do not modify source sessions or project files. The app has no cloud account service for syncing conversations.

Opening a remote attachment or link delegates to an external app and may access its network address. Resuming starts the original CLI; subsequent model requests, charges, and workspace changes follow that tool’s configuration and permissions. Installation and updates download releases from GitHub or Homebrew.

## Before sharing an issue

Sessions may contain source code, file paths, terminal output, and credentials. Remove API keys, personal information, and private code before sharing screenshots or examples. Prefer a minimal sanitized excerpt over an entire history directory.

Uninstalling the app does not clean up the source tools’ history. Homebrew’s `--zap` removes app settings and other paths listed by the Cask; read the [uninstall instructions](HOMEBREW_CASK_GUIDE.md) first.
