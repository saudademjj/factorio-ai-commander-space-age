# 参与贡献

[English](CONTRIBUTING.md) · **简体中文**

欢迎参与 Factorio AI Commander！报 Bug、提建议、改文档、交代码都可以，Issue、讨论区和 PR 用中文或英文写都行。

参与项目即表示你同意遵守 [行为准则](CODE_OF_CONDUCT.md)。

## 参与方式

- **提问、交流想法或晒工厂**：欢迎发到 [GitHub Discussions](https://github.com/saudademjj/factorio-ai-commander-space-age/discussions)。
- **报 Bug**：用 Bug 表单填写游戏版本、模组版本、建造模式和日志，如果能附带存档或最小复现步骤就更好了。
- **提功能建议**：说明你在游戏里碰到的场景，以及希望 AI 怎么做。
- **改文档**：小改动直接提 PR 就行。
- **写代码**：新手可以先看看带 [`good first issue`](https://github.com/saudademjj/factorio-ai-commander-space-age/issues?q=is%3Aissue+is%3Aopen+label%3A%22good+first+issue%22) 标签的任务；较大的改动建议先开 Issue 对齐思路。

安全问题请不要发在公开 Issue 里，按 [SECURITY.md](SECURITY.md) 私下报告。

## 本地开发环境

需要安装稳定版 Rust 工具链、CMake 和 C++ 编译器。只有在做游戏内实测时才需要 Factorio 2.1。

```bash
git clone https://github.com/saudademjj/factorio-ai-commander-space-age.git
cd factorio-ai-commander-space-age/rust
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
- 提 PR 前先确认 `cargo test --locked --all-targets` 全部通过。

## 许可证

提交代码即表示你的贡献按 [MIT 许可证](LICENSE)发布。
