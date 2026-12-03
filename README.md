<!-- @author kongweiguang -->

<div align="center">
  <img src="resources/icons/nndesk-256.png" width="76" height="76" alt="nnDesk 图标" />
  <h1>nnDesk</h1>
  <p><strong>Rust + GPUI + Iroh P2P 原生超低延迟远程桌面</strong></p>
  <p>原生硬编硬解 · 4:4:4 真彩锐利文字 · 无需中心服务器即可跨网与局域网直连，亦支持一键对接自建服务端</p>
  <p>
    <a href="#界面一览">界面一览</a> ·
    <a href="#核心亮点">核心亮点</a> ·
    <a href="#跨网与局域网连接原理">连接原理</a> ·
    <a href="#自建服务端">自建服务端</a> ·
    <a href="#快速开始">快速开始</a> ·
    <a href="#系统架构">系统架构</a>
  </p>
</div>

![nnDesk 远程桌面会话实窗：36px 超薄顶栏、实时 HEVC 硬件解码画面、控制中心画质子菜单与右下角性能浮窗](docs/assets/readme/session-control-center.png)

**nnDesk** 是一款用 Rust、GPUI 和 GPUI Kit 构建的开源原生远程桌面软件。基于 **Iroh 1.5 QUIC** 提供全程 TLS 1.3 端到端加密通道，配合 Windows 原生 **DXGI 显存采集 + Native NVENC 4:4:4 / 10-bit HDR 硬编 + D3D11VA 硬解**，兼顾接近本机的操控跟手感与锐利文字显示。无需注册账号即可开箱直连，也支持配合单二进制自建服务端 [**nnDesk Server**](https://github.com/kongweiguang/nndesk-server) 实现多端设备同步与私有加密中继。

<sub>Windows 11 原生 GPUI 窗口实拍（演示与本机回环数据）。</sub>

## 界面一览

![nnDesk 浅色主控制台：极简顶栏、设备列表侧栏、一体化桌面预览卡、文件传输/观看模式/端口映射动作条与快速启动](docs/assets/readme/console-light.png)

<details>
<summary>查看更多实窗截图（深色控制台 / 远程协助 / 全部设备）</summary>

<br />

![nnDesk 深色主控制台](docs/assets/readme/console-dark.png)

![nnDesk 远程协助页：分享口令自动拆填、本机协助凭证与局域网 mDNS 实时发现](docs/assets/readme/quick-assist.png)

![nnDesk 全部设备清单：在线状态与设备分组一览](docs/assets/readme/all-devices.png)

</details>

## 核心亮点

- **零拷贝硬编与真彩 4:4:4**：Windows 端采用 DXGI 显存采集（静态自动降至 `0–1 fps` 节能）+ HLSL 色彩着色器 + 动态加载 Native NVENC，支持 **H.264 / HEVC 4:4:4 真彩**与 **10-bit HDR**，远程看代码、细线条不发虚；硬件不可用时按 `Native NVENC / VideoToolbox → Media Foundation → OpenH264` 自动回退。
- **四平面 QUIC 优先级隔离**：单条连接隔离控制（P0）、鼠移与音频（P1）、视频帧（P2，拥塞即 `reset` 丢弃旧帧）和文件/端口映射（P3，限窗切片），满速传大文件不卡顿画面与键鼠。
- **画质稳定与弱网抗压**：无限 GOP + 0.5s VBV + 静止画面精细化补帧消除周期性模糊呼吸感；内置路径感知 ABR、国内 STUN 探测与中继帧率保护。
- **顺手且安全的远控工具箱**：控制中心集成画质/码率/帧率调节、多屏与超级屏（虚拟屏）、隐私黑屏、被控端一键静音、快捷键发送、双栏流式文件传输、TCP 端口映射与性能 HUD；`ViewOnly` 观看模式全链路门控，独立 `nndesk-host` 支持 Windows 系统服务（UAC / 锁屏穿透）。
- **本地安全与零配置起步**：SQLite WAL 设备簿、原子 TOML 配置与 `Argon2id + XChaCha20-Poly1305` 凭据加密库；开箱免登录即可使用。

## 跨网与局域网连接原理

<p align="center">
  <img src="docs/assets/readme/iroh-discovery.svg" width="100%" alt="nnDesk Iroh P2P 寻址与同局域网、跨公网默认、自建服务端三种路由路径" />
</p>

每个 nnDesk 节点由持久化 Ed25519 公钥标识（`EndpointId`），按网络环境自动选择最优路径：

| 场景 | 中继策略 | 发现方式 | 实际传输路径 |
| --- | --- | --- | --- |
| **同局域网** | `DefaultN0` 或 `Disabled` | mDNS 自动发现 / `nnd1:` 票据 | `DirectLan` 纯局域网直连（实测 RTT 约 1–4 ms，零公网流量） |
| **跨公网（开箱即用）** | `DefaultN0`（默认） | n0 DNS / STUN / `nnd1:` 票据 | 优先并发 UDP 打洞切 `DirectWan` 直连；打不通自动加密中继兜底 |
| **跨公网（自建私有）** | `Custom`（对接 `nnDesk Server`） | 自建账号设备簿 / `nnd1:` 票据 | QAD 证书固定 + 打洞直连优先，失败走私有加密中继，零公共外联 |
| **纯内网 / 离线** | `Disabled` | mDNS / 直连 IP 票据 | 仅直连，不发起任何公网请求 |

> [!TIP]
> 跨公网且双方均在普通 NAT 后时，需要保持默认 `DefaultN0` 或配置自建 [**nnDesk Server**](https://github.com/kongweiguang/nndesk-server) / `iroh-relay` 来协调打洞；中继层仅转发密文，无法解密任何画面、音频或按键。

## 自建服务端

如需跨设备同步「我的设备」、查看实时在线状态并掌控私有加密中继，可一键部署官方配套服务端：

👉 **[kongweiguang/nndesk-server](https://github.com/kongweiguang/nndesk-server)**（单二进制、内置 SQLite 与 `iroh-relay` + UDP QAD，零外置数据库）

在客户端「设置 → 账号与服务端」填入自建服地址，客户端会自动发现私有中继地址、UDP QAD 端口与固定证书并支持一键切换。

## 快速开始

### 环境准备

- 安装仓库锁定的 Rust 工具链（见 [rust-toolchain.toml](rust-toolchain.toml)，Edition `2024` / MSRV `1.98`）：
  - **Windows**：Visual Studio MSVC 构建工具
  - **macOS**：Xcode Command Line Tools
  - **Linux (Ubuntu/Debian)**：安装 X11 / Wayland / Vulkan / ALSA 等系统开发包（见 [.github/workflows/ci.yml](.github/workflows/ci.yml)）

### 运行桌面客户端

```bash
git clone https://github.com/kongweiguang/nndesk.git
cd nndesk

# 启动桌面端（内置主控 + 被控双能力）
cargo run --release -p nndesk-desktop
```

### 运行无头被控服务（`nndesk-host`）

```bash
# 前台调试运行（Windows / macOS / Linux）
cargo run --release -p nndesk-host -- --run-console

# 安装 / 卸载 Windows 系统服务（管理员权限，用于 UAC 与锁屏穿透）
nndesk-host.exe --install-service
nndesk-host.exe --uninstall-service
```

> 数据隔离：正式构建默认使用 `~/.nndesk`，开发构建使用 `~/.nndesk-dev`，可通过 `NNDESK_CONFIG_ROOT` 指定独立目录。运行全仓 CI 门禁：`cargo --locked run -p xtask -- ci`。

## 系统架构

<p align="center">
  <img src="docs/assets/readme/architecture.svg" width="100%" alt="nnDesk 低延迟媒体管线、Iroh 四平面 QUIC 复用与 9-Crate DDD 单向架构" />
</p>

<details>
<summary>查看 9-Crate 模块职责与本机硬件实测参考</summary>

<br />

| Crate | 职责 |
| --- | --- |
| `nndesk-domain` | 设备、会话状态机、画质预设与访问策略（零 I/O 与 OS 依赖） |
| `nndesk-protocol` | `nndesk/1` 线缆协议、24B 视频帧头、控制/批量帧与 HID 键码契约 |
| `nndesk-application` | 出站端口 Traits 与主控/被控/账号同步/文件传输/端口映射编排 |
| `nndesk-transport` | Iroh 1.5 端点、mDNS、STUN / QAD 证书固定、四平面 QUIC 与 ABR |
| `nndesk-media` | 跨平台桌面采集、硬件编解码、音频热切换与键鼠输入注入 |
| `nndesk-infrastructure` | SQLite WAL、原子 TOML、加密 Vault、剪贴板、电源/服务与虚拟屏 |
| `nndesk-ui` | GPUI + `gpui-kit` 纯原生双窗界面、主题令牌与控制中心 |
| `nndesk-desktop` / `nndesk-host` | 桌面客户端（含托盘）与无头守护服务两个独立组合根 |

**Windows 11 实测参考**（RTX 5080 + 1080p 300 帧 `--release` 本机基准，结果随硬件与网络变化）：

- **VRAM 色彩转换**：HLSL `BGRA → AYUV (4:4:4)` `P50 = 14 µs`；`D3D11VP BGRA → NV12` `P50 = 56 µs`
- **Native NVENC 零拷贝硬编**：H.264 4:4:4 `P50 = 2.02 ms`；HEVC 4:4:4 `P50 = 2.21 ms`；HEVC 10-bit HDR `P50 = 2.32 ms`
- **编解码闭环**：H.264 `P50 ≈ 4.1 ms`；HEVC `P50 ≈ 5.0 ms`；32 MiB 文件满速传输时 Plane 0 控制往返 `P50 = 5.08 ms`、视频 60fps 零丢帧

</details>

## 平台支持

| 平台 | 当前状态 | 后端实现 |
| --- | --- | --- |
| **Windows 11 (x64)** | 已原生实测 | DXGI、Native NVENC / MF / D3D11VA、WASAPI、`SendInput`、Windows Service |
| **macOS (Apple Silicon)** | 原生后端与 CI 已接入 | ScreenCaptureKit、VideoToolbox、CoreAudio Process Tap、`CGEvent`（实机回归完善中） |
| **Linux (x64, X11 / Wayland)** | 原生后端与 CI 已接入 | Wayland PipeWire Portal / X11 XShm、OpenH264、`.monitor` 音频、Portal / XTest / uinput（实机回归完善中） |

## 开源协议

nnDesk 使用 **GPL-3.0-or-later** 协议开源。详见 [LICENSE](LICENSE)、[设计规范](design.md) 与自建服务端 [nnDesk Server](https://github.com/kongweiguang/nndesk-server)。
