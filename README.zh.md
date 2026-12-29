# Yes Sessions

**在一个原生 macOS 应用中，浏览、搜索、分析并继续你的 AI 编程会话。**

[English](README.md) · 中文

Yes Sessions 将 CodeBuddy CLI、CodeBuddy CN、WorkBuddy、Claude Code、OpenCode、Codex CLI、Antigravity、Cursor 和 Pi 的本地历史集中到一个原生 macOS 界面。找回之前的提问、查看工具调用与 Token 用量、预览项目文件与 Git 变更，或回到终端继续工作，无需逐个翻找日志文件。

| Dark | Light |
| :--- | :--- |
| <img width="500" alt="image" src="https://github.com/user-attachments/assets/a5687be9-090d-4a4b-a31f-8a5151680bf4" /> | <img width="500" alt="image" src="https://github.com/user-attachments/assets/f86185be-efb5-426e-8dfd-1f2d7bec5f9b" /> |

### Token 用量统计面板

按工具、项目、模型与会话汇总本地记录的 Token 消耗，支持 **柱状图** / **折线图** 趋势展示、**总量** / **按模型** / **按缓存** 拆解以及缓存命中率统计：

<img width="500" alt="image" src="https://github.com/user-attachments/assets/91c05d48-ae5e-4f56-8fe8-ac8dc87e62ae" />

[下载安装](https://github.com/KrabsWong/yes-sessions/releases/latest) · [使用指南](docs/zh/USER_GUIDE.md) · [常见问题](docs/zh/FAQ.md) · [版本记录](docs/zh/RELEASES.md) · [反馈问题](https://github.com/KrabsWong/yes-sessions/issues)

## 你可以用它做什么

- **找回上下文**：按项目、日期或工作目录浏览会话，支持 Git Worktree 标识和可选的 OpenCode 已归档会话展示；支持跨会话搜索当前工具的消息、工具内容和会话信息（`⇧⌘F`），按时间范围、工作目录和消息角色筛选并直接跳转。
- **分析 Token 用量**：在预设或自定义日期范围内，按工具、项目、模型、会话或主会话／子代理分布汇总本地记录的用量；通过柱状图或折线图查看总量、按模型或按缓存拆解的每日趋势。
- **读懂执行过程**：查看 Markdown、代码高亮、格式化 JSON 回复、思考内容、工具调用、附件、Mermaid 图表和子会话树；展开可折叠系统消息卡片（子任务结果、后台命令、上下文压缩摘要、自动注入上下文）以及 CodeBuddy CN 的附加上下文；在 Antigravity 或 OpenCode 中点击关联的 OpenCode 或 Pi 会话并在旁窗口同步查看。
- **查看代码与变更**：在右侧面板浏览当前项目文件、搜索文件名、预览文本与图片，并以合并或左右对比视图查看已暂存、未暂存和未跟踪的 Git 变更。
- **导出可分享快照**：将主会话及可加载的子 Agent 页面导出为本地静态 HTML，保留页面内角色筛选并遵循当前阅读设置（可在「设置 → 体验」中开启导出入口）；远端图片不会下载。
- **在终端恢复工作**：将支持的 CLI 会话交给 Ghostty、Kitty 或系统终端继续执行（可在「设置 → 体验」中开启恢复入口）。
- **舒适地阅读长会话**：通过右侧提问导航或 `g g` / `Shift+G` 快速定位，阅读时保留位置并按需跳转到新消息；支持中英文、浅色／深色／跟随系统主题、左对齐或气泡布局，以及四档阅读宽度预设（紧凑、标准、宽松、铺满）。

## 支持的工具

| 工具 | 浏览与搜索本地历史 | 在终端恢复 |
| --- | --- | --- |
| CodeBuddy CLI | 支持（含摘要缓存与快速加载） | 支持（`codebuddy`） |
| CodeBuddy CN（IDE） | 支持（分离 IDE 上下文与用户提问） | 不支持 |
| WorkBuddy | 支持（本地会话与子代理） | 不支持 |
| Claude Code | 支持 | 支持（`claude`） |
| OpenCode | 支持（兼容 v1 与 v2 数据，可选展示已归档会话，支持关联 Pi 旁窗口查看） | 支持（`opencode` / `opencode2`） |
| Codex CLI | 支持 | 支持（`codex`） |
| Antigravity | 支持（支持关联 OpenCode 与 Pi 旁窗口查看） | 支持（`agy`） |
| Cursor | 支持（IDE 会话与 Agent 会话记录） | 不支持 |
| Pi | 支持（本地 JSONL 会话与树状分支） | 支持（`pi`） |

展示内容取决于原工具实际保存的本地记录。Yes Sessions 不会补全缺失消息，也不提供模型服务；恢复会话需要本机已安装并配置好对应 CLI。

## 安装

需要 **Apple Silicon Mac，macOS 13 Ventura 或更高版本**。当前不提供 Intel、Windows 或 Linux 安装包。

### Homebrew

```bash
brew tap krabswong/yes-sessions
brew trust krabswong/yes-sessions
brew install --cask yes-sessions
```

如果 Homebrew 提示 tap 不受信任，请先运行 `brew trust krabswong/yes-sessions`，再重新安装。

更新已安装的应用：

```bash
brew update
brew upgrade --cask yes-sessions
```

### 手动下载

从 [GitHub Releases](https://github.com/KrabsWong/yes-sessions/releases/latest) 下载 `Yes-Sessions-<版本>-arm64.dmg`，打开后将 `Yes Sessions.app` 拖入「应用程序」。

签名与公证状态以对应版本的发布说明为准。

首次打开时，如果 macOS 提示无法验证应用是否包含恶意软件并建议移到废纸篓，请关闭提示窗口，打开「系统设置 → 隐私与安全」，在安全性区域找到应用被阻止的信息并选择「仍要打开」，按提示再次确认即可启动。请先确认应用来自上方的官方 GitHub Releases 页面；受管理的电脑可能限制此操作。

其他安装方式见 [安装脚本说明](docs/zh/INSTALL_SCRIPT.md)。

## 开始使用

1. 先在支持的工具中产生本地会话记录，然后打开 Yes Sessions。
2. 在左侧选择工具，按「日期」或「目录」分组找到会话，点击查看详情。
3. 使用 `⌘F` 搜索当前会话，或使用 `⇧⌘F` 跨会话搜索当前工具的历史。
4. 点击标题栏中的统计图标打开 **用量统计**，或点击右侧面板按钮浏览工作区 **文件** 与 Git **变更**。

按 `⌘,` 打开 **设置**，可切换界面语言、主题、详情阅读宽度（紧凑／标准／宽松／铺满）、首选终端，以及「体验」选项（如 **显示导出入口**、**显示恢复入口**、**包含已归档会话**、**显示思考内容** 和 **对话布局**）。完整说明见 [使用指南](docs/zh/USER_GUIDE.md)。

## 数据与隐私

会话浏览、搜索与用量统计均直接读取本机用户目录下的历史文件或 SQLite 数据库，无需提供模型 API Key 或云端账号。应用设置与窗口状态保存在 `~/Library/Application Support/yes-sessions/`，可重建缓存保存在 `~/Library/Caches/yes-sessions/`。数据源路径与读取边界详见 [数据与隐私](docs/zh/DATA_AND_PRIVACY.md)。

文件与 Git 面板为只读预览，展示的是**当前磁盘工作区**，而非会话发生时的历史快照。恢复会话会启动原 CLI，后续的网络请求、文件修改与费用由对应工具决定。

## 文档与贡献

- [文档首页](docs/zh/README.md)：安装、使用、常见问题与维护文档。
- [开发与贡献](docs/zh/CONTRIBUTING.md)：本地运行、验证、提交问题和贡献代码。
- [发布流程](docs/zh/RELEASE_PIPELINE.md)：面向维护者的版本、签名与分发说明。

项目使用 Rust 与 GPUI Kit 构建原生 macOS 界面，仅 Mermaid 图表使用系统 WKWebView，不附带浏览器内核。

## 许可证

项目在 [Cargo.toml](Cargo.toml) 中声明使用 MIT 许可证。第三方组件保留各自许可证，相关声明见 [第三方许可目录](crates/yes-app/third-party/)。
