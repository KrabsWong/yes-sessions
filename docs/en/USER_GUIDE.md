# User guide

[Documentation](README.md) · [中文](../zh/USER_GUIDE.md) · English

## Browse sessions

Select a data source, then open a session from the list grouped by **Date** or **Directory**. Expand entries with subagent sessions to read their history. Content comes from the source tool, so message, usage, and tool-result coverage varies.

- **Git worktree indicator**: Sessions whose working directory is a linked Git worktree show a worktree badge in the detail header and companion bar.
- **OpenCode archived sessions**: Enable **Include archived sessions** in **Settings → Experience** to list archived OpenCode sessions, marked with an **Archived** badge.
- **Linked sessions (side view)**: In Antigravity sessions, `run_command` tool calls that invoke `opencode run ...` or a Pi `pi` command can link to the matching OpenCode or Pi session. In OpenCode sessions, shell tool calls that invoke `pi` can link to a Pi session. Click **Open Side View** to open the linked session in a companion window next to the main window; links refresh when local session files change.

Conversations display Markdown, syntax-highlighted code blocks, formatted JSON replies (highlighted code blocks for smaller payloads and a virtualized formatted viewer for large JSON responses), tool calls and results, reasoning, and attachments. CodeBuddy CN questions are separated from IDE-supplied context—expand **Attached context** to read environment information and rules, or copy the original message. System messages (such as subagent results, background shell output, context compactions, injected context, and local commands) render as categorized, collapsible cards and auto-expand when jumped to from search.

Use the navigation marks on the right to jump to questions and hover for a summary, or press `g g` and `Shift+G` in the conversation pane to jump to the top or bottom. Incoming messages preserve your position when reading older content; select **Jump to latest** when new messages arrive. Mermaid diagrams support zoom, pan, and reset; if rendering fails, view the source and retry.

## Search

- `⌘F`: search the current conversation (filter by **All**, **My messages**, or **AI replies**).
- `⇧⌘F`: search across the selected tool’s sessions for messages, tool content, and session information.
- Filter cross-session results by the session’s last-updated time (quick presets or custom range) and working directory; directory filters can include subdirectories. Message-role filters can limit matches to your messages or AI replies.
- Select a result to jump directly to its message; press `Escape` to close search.

Cross-session search reads message bodies in the matching scope, so a large history can take longer than listing sessions. Results are capped at 1,000, and sessions that cannot be read are reported, so results may be incomplete. Press Enter to search and use the arrow keys to select a result.

## Token usage

Select the **Token usage** icon in the title bar to review usage recognized in local history.

- **Time range & filters**: Choose `Today`, `Last 7 days`, `Last 30 days`, `All time`, or a `Custom range` with calendar pickers, and filter by tool, project, or model.
- **Trend chart**: Switch between **Bar** and **Line** views and toggle between **Total**, **By model** (top 9 models plus `Others`), and **Cache split** (`Cached`, `Uncached input`, `Input (cache unknown)`, `Output`). Hover any bucket to inspect exact values.
- **Breakdowns**: Switch tabs across **Tools**, **Projects**, **Models**, **Sessions** (click a row to jump to that session), and **Main / subagents**.

Usage is reported by each source tool; missing fields are not reconstructed, so totals may be incomplete.

## Export a session

Enable **Show export action** in **Settings → Experience** to display the **Export HTML** icon in the session detail header. Select it and choose a destination to write a main HTML file plus linked subagent pages in a matching `<name>_subagents` directory. The export follows the current language, reading layout, reasoning visibility, and tool-folding settings, and includes in-page role filters. Sub-sessions that cannot be loaded are listed in the report, and remote images are omitted. Exported files are a static snapshot and do not update with the source session.

## Resume a session

Enable **Show resume action** in **Settings → Experience** to display the **Resume** button in the session detail header for supported CLI sessions (`CodeBuddy CLI`, `Claude Code`, `OpenCode`, `Codex CLI`, and `Antigravity`). Selecting **Resume** opens your preferred terminal and invokes the original tool (`opencode2` for OpenCode v2 sessions, `opencode` for v1, `agy --conversation` for Antigravity). Install the corresponding CLI and complete its login or configuration first.

Supported terminals are Ghostty, Kitty, and Terminal.app. Automatic selection tries them in that order, falling back to an available option if needed. If the project directory still exists, the command runs from that directory.

CodeBuddy CN, WorkBuddy, and Cursor sessions cannot be resumed through a CLI.

## Files and Git changes

Open the panel with the collapse/expand icon on the right of the title bar. Drag its boundary to resize it.

- **Files**: expand directories, search filenames, and preview text or images. Explicit file paths in tool calls can also open a preview.
- **Changes**: inspect the current branch and staged, unstaged, and untracked files. Text supports unified and side-by-side views; image revisions can be compared side by side.
- **Refresh**: when Git changes are detected, refresh to load them. The current preview is not replaced automatically.

Use the preview’s back button or `Escape` to return to the list. Press `Escape` in the list to close the panel.

Previews show current files and Git state, **not historical conversation snapshots**, and do not edit files. Files are limited to 4 MiB; text to 100,000 lines and 32 KiB per line. File search returns at most 500 matches and has traversal limits. Unsupported formats and exceeded limits show a notice.

## Settings and windows

Use `⌘,` to configure:

- **General**: language (`English` / `简体中文`), theme (`System` / `Light` / `Dark`), **Content width** (`Compact` 760px, `Standard` 960px, `Wide` 1200px, `Full` 100%), and default application.
- **Experience**: title marquee, collapse Bash by default, show thinking, **Show export action**, **Show resume action**, **Include archived sessions** (OpenCode), and chat layout (`Left aligned` / `Bubbles`).
- **Terminal**: preferred external terminal (`Auto-detect`, `Ghostty`, `Kitty`, `Terminal.app`).

The documentation’s default language does not change the app’s language setting.

| Shortcut | Action |
| --- | --- |
| `⌘,` | Open settings |
| `⌘F` | Search this conversation |
| `⇧⌘F` | Search across the selected tool’s sessions |
| `g g` | Scroll to the top of the conversation |
| `Shift+G` | Scroll to the bottom of the conversation |
| `⌘W` | Hide the app and keep the reading state |
| `⌘M` | Minimize the window |
| `⌘Q` | Quit |

A normal exit saves window position, size, and maximized/full-screen state. Reopening a hidden app from the Dock returns to the current reading position.
