<!-- @author kongweiguang -->

# NNDesk 工程规范与架构纪律

## 1. 核心基线与工具链
- **许可协议**：`GPL-3.0-or-later`（详见根目录 `LICENSE`）。
- **工具链锁定**：Rust Edition `2024`、`rust-version = "1.100"`、`rust-toolchain.toml` 锁定 `1.100.0`。
- **UI 版本锁**：`gpui-kit = "=1.2.0"`、`gpui = "=0.3.0"` 与 `gpui_platform = "=0.3.0"`，禁止小版本漂移或混入旧版 `gpui-pre` 快照。
- **共享底座 `gpui-kong`**：按最小特性集合引入 `kong-*`（默认 `default-features = false`）；`nndesk-ui` 禁止启用 `kong-updater` 的 `transport-*`/`archive` 及 OS 特性；Windows 升级统一经无界面薄二进制 `apps/update-helper`（`nndesk-update-helper`）委托 `kong_updater_apply::run_helper_cli`，严禁在仓库内重复实现已收敛的原子写、更新器、提权、菜单原语或弹窗状态机（详见根目录 `.agents/skills/gpui-kong/SKILL.md`）。
- **注释与署名**：人工维护文件顶部保留 `@author kongweiguang`；新增或修改函数必须使用中文函数级注释说明设计意图、约束与取舍。

## 2. DDD 单向依赖红线（由 `cargo xtask architecture` 强制校验）
- `nndesk-domain`：纯领域模型与显式状态机，零运行时/I/O/平台依赖（仅允许 `serde`、`thiserror`、`uuid`、`chrono`）。
- `nndesk-protocol`：纯线缆协议与零分配帧头编解码，仅依赖 `nndesk-domain` 及纯编解码库，严禁 I/O、异步运行时或 UI 依赖。
- `nndesk-application`：用例编排、共享 `ApplicationTaskExecutor`、有界 `ShutdownDeadline` 与全部出站端口 Trait；禁止依赖具体适配器或 UI crate。
- `nndesk-transport` / `nndesk-media` / `nndesk-infrastructure`：三者彼此**严禁横向依赖**，只面向 `nndesk-domain` / `nndesk-protocol` / `nndesk-application` 实现端口。
- `nndesk-ui`：纯 GPUI + `gpui-kit` 界面层，严禁直接依赖 `tokio`、`iroh`、`rusqlite`、`keyring`、`windows`、`windows-sys`、`cpal`、`enigo`、`arboard` 及任何 WebView/Tauri crate，也禁止在 `src/` 中直接调用 `std::fs`、`std::process` 或原始网络套接字。
- `nndesk-desktop` 与 `nndesk-host`：唯二的组合根（Composition Roots），负责装配各层实现与统一优雅关闭。

## 3. 代码组织与测试分离
- 生产源码放各 crate 的 `src/`；全部单元测试与集成测试必须外置在各 crate 的 `tests/` 目录，严禁在 `src/` 中写 `#[test]`、`#[tokio::test]` 或内联 `#[cfg(test)] mod tests { ... }` 测试实现（仅允许 `#[cfg(test)] #[path = "../tests/..."] mod tests;`）。
- 单文件达到约 500 行时触发职责拆分审查，保持模块高内聚低耦合。

## 4. 根因修复与零妥协门禁
- 遇到任何编译、架构、并发、内存或画质缺陷，必须先复现、下钻底层原理定位根因、在坏数据源头修复、全仓排查同类问题并用 `tests/` 回归测试永久锁死；严禁用 `#[allow(...)]`、`sleep` 或吞错掩盖问题。
- 所有改动在提交前必须 100% 通过 `cargo xtask ci`（包含 `architecture` + `fmt` + `clippy -D warnings` + `test`）。
- 提交遵循精确路径原则：仅 `git add <具体路径>`，禁止 `git add -A` / `git add .`。

## 5. UI 设计单一定义源
- 所有主控制台与远程会话窗的视觉令牌、布局预算、交互状态与快捷键契约均以 `design.md` 为唯一真值源。
