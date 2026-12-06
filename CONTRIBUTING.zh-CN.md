# 参与贡献

[English](CONTRIBUTING.md) · **简体中文**

欢迎参与 Factorio AI Commander！报 Bug、提建议、改文档、交代码都可以，Issue、讨论区和 PR 用中文或英文写都行。

参与项目即表示你同意遵守 [行为准则](CODE_OF_CONDUCT.md)。

## 参与方式

- **提问、交流想法或晒工厂**：欢迎发到 [GitHub Discussions](https://github.com/saudademjj/factorio-ai-commander-space-age/discussions)。
- **报 Bug**：用 Bug 表单填写游戏版本、模组版本、建造模式和日志，如果能附带存档或最小复现步骤就更好了。
- **提功能建议**：说明你在游戏里碰到的场景，以及希望 AI 怎么做。
- **补文档、写示例或翻译（无需安装 Rust）**：文档教程、`@ai` 指令示例和 Lua 模组语言包（`mod/factorio_ai_bridge/locale/`）都不需要安装 Rust、CMake 或 Factorio，可以直接在 GitHub 网页端编辑并提交 PR，CI 会自动校验。可以直接从带 [`no-rust`](https://github.com/saudademjj/factorio-ai-commander-space-age/issues?q=is%3Aissue+is%3Aopen+label%3A%22no-rust%22) 标签的任务开始。
- **写代码**：新手可以先看看带 [`good first issue`](https://github.com/saudademjj/factorio-ai-commander-space-age/issues?q=is%3Aissue+is%3Aopen+label%3A%22good+first+issue%22) 标签的任务；较大的改动建议先开 Issue 对齐思路。

安全问题请不要发在公开 Issue 里，按 [SECURITY.md](SECURITY.md) 私下报告。

## 本地开发环境

仅改文档或语言包不需要本地装任何 Rust 工具。

如果改动 Rust 代码，只有做游戏内实测时才需要 Factorio 2.1，开发环境有两套方式：

### 方式一：GitHub Codespaces（免本地配置）

在仓库页面点击 **Code -> Codespaces -> Create codespace on main**。仓库内置的 [`.devcontainer/devcontainer.json`](.devcontainer/devcontainer.json) 会自动配好稳定版 Rust、CMake 和 C++ 编译器（内置 HiGHS 求解器需要）并预拉取依赖，打开浏览器就能直接跑测试。

### 方式二：本机编译

需要安装稳定版 Rust 工具链、CMake 和 C++ 编译器。

```bash
git clone https://github.com/saudademjj/factorio-ai-commander-space-age.git
cd factorio-ai-commander-space-age/rust

# 调试单个模块时只跑对应库测试（无需先编译全部 6 个二进制）：
cargo test --locked --lib argparse

# 提 PR 前跑完整构建与测试：
cargo build --locked --bins
cargo test --locked --all-targets
```

Windows 下请用 `pwsh -NoProfile -File rust/scripts/cargo.ps1 <cargo 参数>`。更多编译细节见 [docs/BUILDING.md](docs/BUILDING.md)，代码分层见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)。

## 改动规范

- 每个 PR 只解决一件事，不要混入无关的格式化改动。
- 遵守 `docs/ARCHITECTURE.md` 的分层规则：模块只能依赖下层，`geometry` 保持纯计算不做 I/O。
- 守住安全规则：不拆改玩家建筑，Lua 模组保持多人确定性，常规模式不加作弊指令。
- 记得补测试或更新测试。规划与布局改动需要附带单元测试，或补充 `rust/tests/fixtures/` 下的离线回归用例。
- 改了 Lua 模组请跑一遍 `fai check-mod`，并提升 `mod/factorio_ai_bridge/info.json` 里的版本号。
- 改了工具参数请同步更新 `rust/assets/mcp_tools.json`、Agent 提示词和 `docs/TOOLS.md`。
- 代码风格与周围保持一致，新建文件跑一下 `cargo fmt`。

## 提交与 Pull Request

- 提交说明第一行保持简短，直接说清改了什么，例如 `Fix lane feed when the bus crosses water`。
- 按 PR 模板填写改动内容、原因和测试方式；如果有游戏内实测，写清楚游戏版本和建造模式。
- 改动 Rust 代码时，提 PR 前先确认 `cargo test --locked --all-targets` 通过（本机或 Codespaces 均可）；纯文档与语言包 PR 由 GitHub Actions 自动完成校验。

## 许可证

提交代码即表示你的贡献按 [MIT 许可证](LICENSE)发布。
