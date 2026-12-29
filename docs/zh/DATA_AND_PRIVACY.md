# 数据与隐私

[文档首页](README.md) · 中文 · [English](../en/DATA_AND_PRIVACY.md)

## 会话从哪里来

Yes Sessions 读取当前 macOS 用户目录中的本地数据，不需要导入文件或提供模型 API Key。

| 数据源 | 默认位置 |
| --- | --- |
| CodeBuddy CLI | `~/.codebuddy/projects/<project>/*.jsonl` 与 `~/.codebuddy/sessions/*.json` |
| CodeBuddy CN | `~/Library/Application Support/CodeBuddyExtension/Data/<account>/CodeBuddyIDE/<user>/history/<workspace>/<session>/` |
| WorkBuddy | `~/.workbuddy/workbuddy.db` 与 `~/.workbuddy/projects/<project>/*.jsonl` |
| Claude Code | `~/.claude/projects/<project>/*.jsonl` |
| OpenCode | `~/.local/share/opencode/opencode.db` |
| Codex CLI | `~/.codex/sessions/**/*.jsonl` 与 `~/.codex/session_index.jsonl` |
| Antigravity | `~/.gemini/antigravity-cli/conversation_summaries.db` 与 `~/.gemini/antigravity-cli/brain/<conversation_id>/.system_generated/logs/transcript_full.jsonl`（回退 `transcript.jsonl`） |
| Cursor（含更名为 Grok Build 的版本） | `~/Library/Application Support/Cursor/User/globalStorage/state.vscdb`（如有 `profiles/*/globalStorage/state.vscdb` 也会读取）、`~/.cursor/projects/*/agent-transcripts/*/*.jsonl`、`~/.grok/agent-host-daemon/projects/*/agent-transcripts/**/*.jsonl`、`~/.grok/agent-host-daemon/sessions/*/meta.json` 与 `~/Library/Application Support/Cursor/logs/**/Cursor Structured Logs*.log` |
| Pi | `~/.pi/agent/sessions/**/*.jsonl`（可通过 `PI_CODING_AGENT_SESSION_DIR` 或 `<agent dir>/settings.json` 的 `sessionDir` 覆盖） |

列表采用轻量读取（CodeBuddy CLI 还结合摘要缓存和两阶段加载加速首次显示）；打开详情时才加载完整消息。跨会话搜索会读取所选工具范围内的会话信息与消息正文，也可能读取工具内容。用量统计会扫描本地会话记录，并保存可重建的索引缓存。OpenCode 同时解析受支持的 v1/v2 数据（含 `session_part` 表）并对迁移记录去重。

### CodeBuddy CN 的范围

列表读取 IDE 保存的索引，详情按索引读取消息，展示已保存的思考、工具调用与结果、图片和请求级用量。工作区路径通过 CodeBuddy CN 的 `User/workspaceStorage` 信息还原。没有可展示内容的空会话不出现在列表中。

IDE 注入的环境与规则默认折叠，原始消息仍可复制。这只是阅读方式的调整，不会重写源记录。未在本地保存的消息、已清理的历史或缺失附件无法恢复。

### WorkBuddy 的范围

只读查询 SQLite 会话索引，显示未标记删除且有本地 JSONL 正文的本地会话及其子代理记录。打开详情或搜索时复用 CodeBuddy 格式解析，支持消息、思考、工具调用与结果、附件和已记录的用量。暂不读取云端会话，也不提供终端恢复。索引没有消息总数，因此侧栏只显示会话与子代理数量。

### OpenCode 的范围

以只读方式打开 `~/.local/share/opencode/opencode.db`，兼容受支持的 OpenCode v1 与 v2 表并对迁移记录去重。当 Shell 工具调用包含 Pi 的 `pi` 命令且本地 Pi 会话目录存在时，Yes Sessions 会按需延迟读取该目录，关联对应的 Pi 会话以便在旁窗口中查看；没有 Shell 命令提及 Pi 或 Pi 会话目录不存在时不会读取 Pi 会话。`pi --no-session`、`pi --help`、`pi --version` 等临时或信息类调用不会关联会话。

### Antigravity 的范围

以只读方式打开 `conversation_summaries.db` 列出主会话与子代理。查看详情时按需读取本地 `transcript_full.jsonl`（回退 `transcript.jsonl`），解析媒体附件、思考过程、工具调用与结果及 Token 用量。Antigravity 的 `input_tokens` 只记录未命中缓存的输入，Yes Sessions 会加上 `cache_read_tokens`（以及存在时的缓存写入）作为完整输入量，因此缓存命中率按完整提示词规模计算。当 `run_command` 调用包含 `opencode run ...` 或 Pi 的 `pi` 命令时，会在 `~/.local/share/opencode/opencode.db` 或本地 Pi 会话目录存在的情况下只读查询并关联对应 OpenCode 或 Pi 会话，以便在旁窗口中查看。若审批延迟导致工具调用与执行时间分离，会使用配对的工具结果中 `Created At:` 和 `Completed At:` 执行时间戳扩展 Pi 匹配窗口。`pi --no-session`、`pi --help`、`pi --version` 等临时或信息类调用不会关联会话。

### Pi 的范围

Pi 会话以只读方式读取 `~/.pi/agent/sessions/**/*.jsonl`（或由 `PI_CODING_AGENT_SESSION_DIR`、`~/.pi/agent/settings.json` 的 `sessionDir` 指定的目录）。会话列表只读取文件首尾的有限窗口，打开详情或搜索时才读取完整记录。Pi 记录了提问、思考、工具调用与结果、Bash 执行、上下文压缩与分支摘要、自定义消息及 Token 用量。树状会话从最后一个条目沿父级回溯当前活动分支。Pi 的输入仅记录未命中缓存的部分，Yes Sessions 会加上缓存读取与缓存写入作为完整输入量，因此缓存命中率按完整提示词规模计算。Pi 会话可在终端通过 `pi --session <id>` 恢复。

### Cursor 的范围

以只读方式打开 Cursor 的全局 `state.vscdb`，列出非草稿的 composer 会话，并读取消息气泡、思考过程、工具调用与结果、工作区路径、模型名称及已记录的 Token 数量。对于 Cursor 保存了 `composer.content.*` 快照的代码编辑，工具卡片会展示修改前后的差异。当会话没有已保存的消息气泡、但存在本地会话记录时，会回退读取 `~/.cursor/projects/*/agent-transcripts/*/*.jsonl`；更名为 Grok Build 后的版本会将 Agent 会话写入 `~/.grok/agent-host-daemon/projects/*/agent-transcripts/**/*.jsonl`（含 `subagents/` 下的子 Agent 记录），并从 `~/.grok/agent-host-daemon/sessions/*/meta.json` 读取标题、时间、归档状态和工作区路径。仅存在会话记录的会话也会从这些目录列出。草稿、空会话及无法恢复的消息不会显示。Cursor 会话仅支持浏览，不支持在终端恢复。

用量方面，Yes Sessions 会读取 Cursor 的结构化日志（`~/Library/Application Support/Cursor/logs/**/Cursor Structured Logs*.log`），在日志仍保留时按会话与用户轮次还原每次请求的 `inputTokens`、`outputTokens` 与 `cacheReadTokens`。日志已被清理的旧会话回退到本地数据库：后续用户轮次中保存的 `contextWindowStatusAtCreation.tokensUsed` 上下文快照会作为输入与总 Token；若会话没有任何快照，则用最终的 `contextTokensUsed` 记到最后一条回复。这些回退记录的 Output 与缓存数量保持未知，不做估算。

## 应用保存什么

应用配置目录为 `~/Library/Application Support/yes-sessions/`，包括：

- `settings.json`：语言、主题、详情宽度、对话布局、终端偏好及体验开关等设置。
- `window-state.json`：窗口位置与尺寸等状态。

可重建缓存保存在用户缓存目录 `~/Library/Caches/yes-sessions/`，与应用设置分开：

- `token-usage-v1.json`：用量统计面板使用的 Token 用量索引缓存。
- `codebuddy-summary-cache.json`：按文件大小与修改时间缓存的 CodeBuddy CLI 会话摘要。

打开内嵌附件时，应用可能在系统临时目录生成文件供外部程序打开；「另存为」会写入你选择的位置。

## 读取与外部操作的边界

会话浏览、搜索、用量汇总和项目预览在本机进行，预览不修改会话源文件或项目文件。应用没有用于同步会话的云端账号服务。

打开远程附件或链接会交给外部程序，可能访问对应网络地址。恢复会话会启动原 CLI；后续模型请求、费用和工作区修改遵循该工具的配置与权限。安装与更新需要从 GitHub 或 Homebrew 下载发布文件。

## 分享问题前

会话可能包含源代码、路径、终端输出和凭据。提交截图或复现样例前，请删除 API Key、个人信息和私有代码；优先提供最小化、脱敏后的片段，不要直接上传整个历史目录。

卸载应用不会代替原工具清理历史。Homebrew 的 `--zap` 会清理 Cask 列出的应用设置等文件，使用前请阅读 [卸载说明](HOMEBREW_CASK_GUIDE.md)。
