<!-- @author kongweiguang -->

<div align="center">
  <img src="resources/icons/nndesk-256.png" width="76" height="76" alt="NNDesk 图标" />
  <h1>NNDesk</h1>
  <p><strong>Rust + GPUI + Iroh P2P 原生超低延迟远程桌面：原生硬编硬解、4:4:4 真彩锐利文字、无需中心服务器即可跨网与局域网直连，亦支持一键对接自建服务端。</strong></p>
  <p>
    <a href="#界面一览">界面一览</a> ·
    <a href="#网络寻址与跨网--局域网连接原理">Iroh 寻址原理</a> ·
    <a href="#核心能力">核心能力</a> ·
    <a href="#自建服务端与多端同步">自建服务端</a> ·
    <a href="#系统架构与性能参考">系统架构</a> ·
    <a href="#从源码运行">从源码运行</a> ·
    <a href="design.md">设计规范</a>
  </p>
</div>

![NNDesk 远程桌面会话实窗，展示 36px 超薄顶栏、实时 HEVC 硬件解码画面、精炼控制中心画质子菜单与右下角性能监控浮窗](docs/assets/readme/session-control-center.png)

NNDesk 是用 Rust、GPUI 和 GPUI Kit 构建的开源原生桌面远程控制软件。它基于 **Iroh 1.5 QUIC** 构建端到端加密点对点隧道，Windows 端具备 **DXGI 显存采集 + HLSL 色彩着色器 + 原生 NVENC 4:4:4 / 10-bit HDR 硬编 + D3D11VA 硬解**，并已接入 macOS（ScreenCaptureKit / VideoToolbox / CoreAudio Process Tap / CGEvent）与 Linux（Wayland PipeWire Portal / X11 XShm / XTest / uinput）原生后端。无需注册账号即可开箱直连，也支持配合官方单二进制自建服务端 [**nndesk-server**](https://github.com/kongweiguang/nndesk-server) 实现多端账号同步与私有加密中继。

<sub>Windows 11 原生 GPUI 窗口实拍，使用演示与本机回环数据。</sub>

## 界面一览

![NNDesk 浅色主控制台，展示 40px 极简顶栏、我的设备与远程协助侧栏、一体化桌面预览卡、五格动作条与快捷场景预设](docs/assets/readme/console-light.png)

<details>
<summary>查看更多实窗截图（深色主控制台 / 三段式远程协助 / 全部设备）</summary>

<br />

![NNDesk 深色主控制台，保持一致语义令牌层级与高对比状态胶囊](docs/assets/readme/console-dark.png)

![NNDesk 远程协助页，包含顶部焦点连接命令卡、智能口令解析、本机协助凭证开关与局域网 mDNS 自动发现](docs/assets/readme/quick-assist.png)

![NNDesk 全部设备分组清单，标示本机、在线状态与快捷入口](docs/assets/readme/all-devices.png)

</details>

## 网络寻址与跨网 / 局域网连接原理

<p align="center">
  <img src="docs/assets/readme/iroh-discovery.svg" width="100%" alt="NNDesk Iroh P2P 寻址与同局域网、跨公网默认、私有中继三种自动路由路径" />
</p>

NNDesk 将**“如何找到对方（地址发现）”**与**“数据如何传输（直连 / 中继）”**彻底解耦，每个节点由一对持久化 Ed25519 密钥标识，公钥即节点身份 `EndpointId`：

1. **地址发现（把 `EndpointId` 解析为可达地址）**：
   - **同局域网**：通过内置 **mDNS 组播**（`iroh-mdns-address-lookup`，服务名 `nndesk`）互相广播 `EndpointId + 局域网 IP:Port`，零配置秒级发现。
   - **跨公网默认（`DefaultN0`）**：上线后将 `EndpointId → Home Relay URL` 签名发布至 n0 公共 Pkarr/DNS 发现服务，另一端凭 `EndpointId` 即可寻址。
   - **自建服务端发现（`nndesk-server`）**：登录自建 [`nndesk-server`](https://github.com/kongweiguang/nndesk-server) 后，通过 `GET /api/v1/health` 自动获取自定义中继 URL、QUIC/UDP 地址发现端口（QAD，默认 `UDP :7842`）与证书固定 PEM，并在账号内同步设备在线态与直连地址列表。
   - **连接票据（`nnd1:...`）**：直接打包 `EndpointId + 直连地址列表 + Relay URL`，粘贴分享口令即可跳过 DNS 查询直拨。
2. **协调打洞与无缝直连**：跨网建链时先经中继瞬间建立 **TLS 1.3 端到端加密**通道（中继无法解密画面、键鼠或文件），同时结合 **QUIC 地址发现（QAD）**与 **国内 STUN Cone-NAT 探测** 互换公网映射地址并在后台并发执行 UDP 打洞；打通后 QUIC 自动热迁移到 P2P 直连路径，仅在对称型 NAT 等极端受限网络下自动回落加密中继兜底。
3. **没有中继服务器能否连通？**
   - **同局域网**：**完全不需要中继服务器**，靠 mDNS 自动发现局域网 IP 直接建链。
   - **不同网络 / 跨公网**：若一方拥有公网 IP、端口映射或同处 WireGuard / Tailscale 等组网内，把直连地址放入 `nnd1:` 票据即可直连；若**双方均在普通 NAT 之后且彻底禁用中继**，物理上无法凭空协调双端打洞，此时需保持默认的公共 N0 中继或配置自建 [`nndesk-server`](https://github.com/kongweiguang/nndesk-server) / 独立 `iroh-relay`。

### 支持的网络场景与策略对照

| 场景 | 设置中的中继策略 | 寻址发现方式 | 实际传输路径 |
| --- | --- | --- | --- |
| **同局域网（最常见）** | 默认 `DefaultN0` 或 `Disabled` | mDNS 自动发现 / `nnd1:` 票据 | `DirectLan`（纯局域网直连，不绕公网，实测 RTT 约 1–4 ms） |
| **不同网络（公司 ↔ 家里）** | 默认 `DefaultN0`（开箱即用） | n0 DNS/Pkarr 或 `nnd1:` 票据 | 优先 UDP 打洞切 `DirectWan` P2P 直连；打不通自动兜底加密 `Relay` |
| **不同网络（自建服务端 / 私有中继）** | `Custom`（对接 [`nndesk-server`](https://github.com/kongweiguang/nndesk-server) 一键自动填充或手动填 `iroh-relay`） | 自建账号设备簿同步 / 含 `relay_url` 的 `nnd1:` 票据（`Custom` 走 `presets::Minimal`，不连公共 N0 DNS） | 结合 QAD 证书固定 + STUN 探测优先 P2P 打洞直连，失败走私有加密中继 |
| **纯内网 / 离线环境** | `Disabled` | mDNS 或直连 IP 票据 | 仅直连，绝不发起任何公网请求 |

> [!TIP]
> **自建私有中继小提示**：`Custom` 模式刻意采用 `presets::Minimal` 屏蔽公共 N0 基础设施以保证隐私隔离。推荐直接部署配套的 [`nndesk-server`](https://github.com/kongweiguang/nndesk-server)（内置 `iroh-relay` + UDP QAD），在客户端设置页填入服务器地址即可自动同步中继配置并一键切换；若仅使用独立 `iroh-relay`，请确保主控端与被控端配置同一地址，或在首次配对时使用包含 `relay_url` 的 `nnd1:` 票据。

## 核心能力

### 超低延迟硬件采集与真彩编码

- **显存零拷贝采集与编码（Windows）**：优先使用 DXGI Desktop Duplication 获取 VRAM 纹理（附带脏区检测，静态画面自动降至 `0–1 fps` 节能，同时独立提取硬件光标形状实现 `0 ms` 本地光标反馈）。
- **真 4:4:4 锐利文字与 10-bit HDR**：运行时动态加载 `nvEncodeAPI64.dll`（无闭源 SDK 静态链接，免带外置 DLL），搭配自研 D3D11 HLSL `BGRA → AYUV` 色彩着色器（1:1 像素采样 + BT.709 矩阵）与 `ID3D11VideoProcessor`，在支持的显卡上直接启用 **H.264 / HEVC 4:4:4 真彩编码**与 **HEVC 10-bit HDR (`P010`)**，并支持 `NV12 / P010 / AYUV` 硬件解码，消除远程看代码、细线条时的红蓝字发虚。
- **画质稳定与抗呼吸效应**：采用无限 GOP + 0.5s VBV 缓冲控制、NVENC P4 帧率同步与静止画面精细化补帧（Still-Frame Refinement），消除周期性关键帧模糊“呼吸感”；自动能力探测按 `Native NVENC / VideoToolbox → Media Foundation 硬件 MFT (NVENC/AMF/QSV) → OpenH264 软编解` 优雅回退。

### 四平面 QUIC 复用与弱网抗压

- **严格优先级隔离**：单条 Iroh QUIC 连接内划分为四个逻辑平面——**Plane 0**（最高优可靠双向流，承载鉴权、按键/点击、光标、PLI/IDR、剪贴板与系统控制）、**Plane 1**（不可靠 Datagram，承载高频鼠标移动合并、48kHz 音频与 RTT 探测）、**Plane 2**（每帧独立单向流，流水线在途帧预算控制，拥塞时立即 `reset()` 丢弃过期旧帧防积压）、**Plane 3**（低优双向流，16 KiB 切片 + 1/8 连接窗口上限，承载流式双栏文件传输与 TCP 端口映射，满速传大文件绝不卡顿画面与键鼠）。
- **路径感知 ABR 与音频热切换**：按直连/中继路径自动切换初始码率与中继清晰度帧率上限，结合 RTT 抖动与丢包执行非对称快降慢升调码；Windows 端内置 `IMMNotificationClient` 监听，插拔耳机/蓝牙时自动无感重绑 WASAPI，并支持远程一键可逆静音被控端物理扬声器（`MuteHostAudio`）。

### 精炼操控体验、无人值守与安全边界

- **极简双窗与控制中心**：主控制台聚焦设备列表、一体化桌面预览卡、快捷场景预设、账号云同步与三段式远程协助（粘贴微信/飞书分享口令自动拆填票据与 PIN）；远程会话窗配备 36px 超薄顶栏、控制中心（画质/帧率/编码、多屏切换、隐私黑屏、超级屏、被控端静音、快捷键发送、双栏流式文件传输、TCP 端口映射抽屉、快速启动与电源控制）与鼠标穿透等宽性能监控浮窗（HUD）。
- **跨平台 HID 输入与防卡键**：统一 USB HID Usage / 硬件扫描码映射（含 `MacKeyMapping` 热重载）与负坐标多屏精准坐标映射；按键 `Down/Up` 走最高优可靠流，窗口失焦、断线或会话换代自动补发 `ReleaseAllModifiers`；`ViewOnly` 观看模式在控制面与文件/端口批量通道全链路强门控；支持桌面本地光标与游戏相对锁鼠切换。
- **无人值守服务、隐私黑屏与超级屏保护**：独立 `nndesk-host` 支持 Windows Service（Session 0 → 活跃会话监管、`winsta0\winlogon` 安全桌面 UAC/锁屏穿透）；隐私黑屏（Privacy Curtain）与虚拟显示器（超级屏）激活前均持久化物理状态基线，正常断开或进程异常退出均自动还原。
- **本地加密与原子存储**：SQLite WAL 设备簿、乐观 `revision` 门禁原子 TOML 设置（损坏时进入可读恢复态不覆盖原文件）、`Argon2id` + `XChaCha20-Poly1305` 加密凭据 Vault 与系统密钥环集成。

## 自建服务端与多端同步

如果你希望在多台电脑之间自动同步「我的设备」列表、实时查看在线状态，并在跨公网环境下使用自己掌控的私有加密中继，可以部署官方配套的单二进制服务端：

👉 **[kongweiguang/nndesk-server](https://github.com/kongweiguang/nndesk-server)**（单二进制、零外置数据库、SQLite WAL + 内置 `iroh-relay` + UDP QAD 打洞辅助）

- **零配置依然可用**：不配置任何服务端地址时，NNDesk 完全以纯本地设备簿 + mDNS / 公共 N0 寻址运行。
- **接入自建服**：在客户端「设置 → 账号与服务端」填入自建服地址（如 `https://api.example.com`），客户端自动拉取 `GET /api/v1/health` 获取私有中继与 QAD 证书固定信息，支持一键切换私有中继。
- **端到端隐私保证**：自建服仅处理账号鉴权、设备目录心跳与加密密文中继转发，**无法解密**客户端之间的任何音视频、键鼠或文件数据。

## 系统架构与性能参考

<p align="center">
  <img src="docs/assets/readme/architecture.svg" width="100%" alt="NNDesk 零拷贝媒体数据流、四平面 QUIC 复用与 9 个 Rust crate 单向 DDD 架构图" />
</p>

工作区采用 **9 个产品 crate + `xtask`** 的 Rust 模块化单体 DDD 架构，由 `cargo --locked run -p xtask -- ci` 在本地与 3-OS GitHub Actions CI 中强制校验依赖红线：

| Crate | 职责 | 边界约束 |
| --- | --- | --- |
| `nndesk-domain` | 设备、会话状态机（含 `SessionGeneration` 防串扰）、画质预设、访问策略、传输任务 | 零异步运行时、零网络/UI/OS 依赖 |
| `nndesk-protocol` | `nndesk/1` 线缆协议、24B 定长视频帧头、Datagram、控制与批量帧、HID 键码契约 | 零 I/O、零运行时依赖 |
| `nndesk-application` | 出站端口 Traits、主控/被控/设备簿/账号同步/文件传输/端口映射用例编排与有界关闭 | 仅依赖 `domain` 与 `protocol` |
| `nndesk-transport` | Iroh 1.5 端点、mDNS 发现、国内 STUN / QAD 证书固定、四平面 QUIC 复用与 ABR | 实现传输端口，与 `media`/`infrastructure` 零横向依赖 |
| `nndesk-media` | Windows DXGI/NVENC/MF/WASAPI、macOS SCK/VideoToolbox/CoreAudio/CGEvent、Linux PipeWire/XShm/XTest/uinput | 实现媒体端口，专用高优 OS 线程 |
| `nndesk-infrastructure` | SQLite WAL、revision TOML 设置、加密 Vault、持久剪贴板 Worker、WoL、电源/服务/权限端口、虚拟屏 | 实现存储与系统端口 |
| `nndesk-ui` | GPUI + `gpui-kit` 纯原生视图、`ThemeTokens` 单一令牌源、双窗交互与控制中心 | 禁止直接引入 `tokio`、`iroh`、`rusqlite`、`windows` 与 WebView |
| `nndesk-desktop` / `nndesk-host` | 桌面客户端（主控 + 被控 + 托盘）与无头守护服务两个独立组合根 | 装配全部实现并管理有界回收 |

### 本机硬件实测参考

> 测试环境：Windows 11 x64 · NVIDIA GeForce RTX 5080 + AMD Radeon iGPU · 1080p 300 帧 `--release` 基准与本机双 Iroh Endpoint 压测（结果随显卡型号、分辨率与网络环境变化）：

- **VRAM 色彩转换**：HLSL `BGRA → AYUV (4:4:4)` `P50 = 14 µs / P95 = 76 µs`；`D3D11VideoProcessor BGRA → NV12` `P50 = 56 µs / P95 = 160 µs`
- **VRAM 零拷贝硬件编码（Native NVENC）**：H.264 4:4:4 `P50 = 2.02 ms`；HEVC 4:4:4 `P50 = 2.21 ms`；HEVC 10-bit HDR `P50 = 2.32 ms`
- **编码 + D3D11VA 硬件解码闭环**：H.264 合计 `P50 ≈ 4.1 ms`；HEVC 合计 `P50 ≈ 5.0 ms`；300 帧缓冲池稳态复用率 `100%`
- **四平面并发 QoS（32 MiB Plane 3 满速灌流 79.3 Mbps + BLAKE3 校验）**：Plane 0 控制往返 `P50 = 5.08 ms / P95 = 15.16 ms`，Plane 2 60fps 视频发送零丢帧

## 从源码运行

### 环境准备

- 安装仓库锁定的 Rust 工具链（见 [rust-toolchain.toml](rust-toolchain.toml)，Edition `2024` / MSRV `1.98`）与平台 C/C++ 工具链：
  - **Windows**：Visual Studio MSVC 构建工具；
  - **macOS**：Xcode Command Line Tools；
  - **Linux (Ubuntu/Debian)**：需安装 X11 / Wayland / Vulkan / ALSA / Fontconfig 等系统开发包（完整包列表见 [.github/workflows/ci.yml](.github/workflows/ci.yml)）。

```bash
git clone https://github.com/kongweiguang/nndesk.git
cd nndesk

# 启动桌面端（内置主控 + 被控双能力）
cargo run --release -p nndesk-desktop
```

### 无头被控服务（`nndesk-host`）

```bash
# 前台调试运行（Windows / macOS / Linux）
cargo run --release -p nndesk-host -- --run-console

# 安装 / 卸载 Windows 系统服务（需管理员权限，用于 UAC 与锁屏穿透）
nndesk-host.exe --install-service
nndesk-host.exe --uninstall-service
```

### 数据隔离与统一 CI 门禁

- 正式构建默认使用 `~/.nndesk`，开发构建默认使用 `~/.nndesk-dev`；可通过环境变量 `NNDESK_CONFIG_ROOT` 指定独立目录隔离测试数据。
- 运行全仓统一质量门禁（DDD 架构边界 + 格式检查 + `clippy -D warnings` + 全量测试）：

```bash
cargo --locked run -p xtask -- ci
```

## 平台支持与当前边界

| 平台 | 状态 | 说明 |
| --- | --- | --- |
| **Windows 11 (x64)** | 已原生实测 | 完成 DXGI、Native NVENC / MF / D3D11VA、WASAPI 热切换与静音、`SendInput`、GPUI 实窗与双节点联调验证 |
| **macOS (Apple Silicon)** | 原生后端与 CI 已接入 | 已实现 ScreenCaptureKit 采集、Apple VideoToolbox 硬编解、CoreAudio Process Tap、CGEvent 输入与 `macos-latest` CI；实机体验回归持续打磨中 |
| **Linux (x64, X11 / Wayland)** | 原生后端与 CI 已接入 | 已实现 Wayland PipeWire Portal / X11 XShm 采集、OpenH264 与硬件能力探测、`.monitor` 音频、Portal / XTest / uinput 输入与 `ubuntu-latest` CI；实机体验回归持续打磨中 |

> 提示：自动化测试不修改宿主机真实分辨率或注册系统服务，真实 Windows Service 提权安装、UAC 安全桌面切换与物理 IddCx 虚拟屏驱动切屏需在管理员环境下实机验证。

## 开源协议

NNDesk 使用 **GPL-3.0-or-later** 协议开源。详见 [LICENSE](LICENSE)、[设计规范](design.md) 与配套自建服务端 [nndesk-server](https://github.com/kongweiguang/nndesk-server)。
