//! 远程会话顶栏信号格、网络详情浮层与右下角性能 HUD 共享的纯数据模型与格式化函数。
//!
//! 拆离自 `session/network_popover.rs` 以保持单文件 `<500` 行高内聚，零 GPUI 渲染依赖。
//!
//! @author kongweiguang

use nndesk_proto::{
    ChromaSubsampling, ColorDepth, DeviceOs, P2pUpgradePhase, TelemetrySnapshot, TransportPathKind,
    VideoCodecKind,
};
use nndesk_session_core::StreamNegotiation;

/// 顶栏信号强度语义等级（按真实路径、RTT 与丢包率统一判定）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignalQualityTone {
    /// 正在建立传输路径。
    Connecting,
    /// 直连低延迟且无明显丢包（3 格）。
    Good,
    /// 中继路径、延迟偏高（`>= 45ms`）或轻度丢包（`>= 0.5%`）（2 格）。
    Fair,
    /// 高延迟（`>= 120ms`）或明显丢包（`>= 3.0%`）（1 格）。
    Poor,
}

/// 顶栏三格信号条与弹层头部共用的质量评估结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SignalQualitySummary {
    /// 点亮的信号格数（`0..=3`）。
    pub bars: u8,
    pub tone: SignalQualityTone,
}

/// 实时数值告警级别（用于丢包率等单指标着色）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MetricSeverity {
    Normal,
    Warning,
    Critical,
}

/// 按真实传输路径、RTT 与丢包率计算信号格数（`0..=3`）与对应语义色调：
/// 杜绝直连高延迟或高丢包时格数降为 1 格却仍显示绿色健康态的误导现象。
pub fn evaluate_signal_quality(telemetry: &TelemetrySnapshot) -> SignalQualitySummary {
    if telemetry.path_kind == TransportPathKind::Connecting {
        return SignalQualitySummary {
            bars: 0,
            tone: SignalQualityTone::Connecting,
        };
    }
    if telemetry.packet_loss_pct >= 3.0 || telemetry.rtt_ms >= 120 {
        SignalQualitySummary {
            bars: 1,
            tone: SignalQualityTone::Poor,
        }
    } else if telemetry.path_kind == TransportPathKind::Relay
        || telemetry.packet_loss_pct >= 0.5
        || telemetry.rtt_ms >= 45
    {
        SignalQualitySummary {
            bars: 2,
            tone: SignalQualityTone::Fair,
        }
    } else {
        SignalQualitySummary {
            bars: 3,
            tone: SignalQualityTone::Good,
        }
    }
}

/// 智能格式化实时带宽占用：`< 1000 kbps` 展示 `Kbps`，`>= 1000 kbps` 展示 `Mbps`，
/// 避免静屏低码率被粗糙四舍五入为 `0.0 Mbps` 误导用户以为断流。
pub fn format_bandwidth_label(bitrate_kbps: u32) -> String {
    if bitrate_kbps < 1_000 {
        format!("{bitrate_kbps} Kbps")
    } else {
        format!("{:.1} Mbps", f64::from(bitrate_kbps) / 1_000.0)
    }
}

/// 格式化加密传输通道可读标签，诚实区分局域网直连、公网直连与加密中继。
pub fn format_encrypted_channel_label(path_kind: TransportPathKind) -> &'static str {
    match path_kind {
        TransportPathKind::DirectLan => crate::i18n::t("session.network.channel_direct_lan"),
        TransportPathKind::DirectWan => "UDP P2P",
        TransportPathKind::Relay => crate::i18n::t("session.network.channel_relay"),
        TransportPathKind::Connecting => crate::i18n::t("session.network.channel_connecting"),
    }
}

/// 格式化单帧画面的真实分辨率标签（如 `3840×2160 (4K)` / `2560×1440 (2K)` / `1920×1080`）。
pub fn format_resolution_label(effective_res: (u32, u32), telemetry: &TelemetrySnapshot) -> String {
    let (w, h) = if telemetry.width > 0 && telemetry.height > 0 {
        (telemetry.width, telemetry.height)
    } else {
        effective_res
    };
    if w == 0 || h == 0 {
        "--".to_owned()
    } else if w >= 3840 && h >= 2160 {
        format!("{w}×{h} (4K)")
    } else if w == 2560 && h == 1440 {
        format!("{w}×{h} (2K)")
    } else {
        format!("{w}×{h}")
    }
}

/// 综合被控端 `PeerCapabilitiesExt` 权威上报、协商编码标准与本地解码器真实运行态推导「编解码器」标签（如 `硬编 / 硬解`）。
///
/// 设计依据：
/// - 新版被控端握手后通过 `PeerCapabilitiesExt` 权威上报 `telemetry.host_hw_encode: Some(bool)`，彻底消除靠中文文案猜测软硬编的盲区；
/// - 仅当连接未发送 `PeerCapabilitiesExt` 的旧版对端（`host_hw_encode == None`）时，才回退既有兼容推导。
pub fn format_codec_accel_label(
    telemetry: &TelemetrySnapshot,
    negotiated: Option<&StreamNegotiation>,
    hardware_codec_enabled: bool,
) -> &'static str {
    let encoder_hw = if let Some(authoritative_hw) = telemetry.host_hw_encode {
        authoritative_hw
    } else {
        let codec = telemetry
            .codec
            .or_else(|| negotiated.map(|n| n.selected_codec));
        let negotiated_sw_fallback = negotiated.is_some_and(|n| {
            n.adjustment_reasons.iter().any(|r| {
                let lower = r.to_ascii_lowercase();
                r.contains("软编")
                    || r.contains("软件编码")
                    || lower.contains("openh264")
                    || lower.contains("software encoder")
                    || lower.contains("software encoding")
            })
        });
        match codec {
            Some(VideoCodecKind::Hevc | VideoCodecKind::Av1) => true,
            Some(VideoCodecKind::H264) => hardware_codec_enabled && !negotiated_sw_fallback,
            None => hardware_codec_enabled,
        }
    };
    let decoder_hw = telemetry.hw_accelerated;
    match (encoder_hw, decoder_hw) {
        (true, true) => crate::i18n::t("session.network.codec_hw_hw"),
        (true, false) => crate::i18n::t("session.network.codec_hw_sw"),
        (false, true) => crate::i18n::t("session.network.codec_sw_hw"),
        (false, false) => crate::i18n::t("session.network.codec_sw_sw"),
    }
}

/// 格式化编码模式与色彩深度摘要（如 `H.265 (HEVC) · 4:4:4`、`H.265 (HEVC) · HDR10`、`H.264`、`AV1`）。
pub fn format_codec_mode_label(
    telemetry: &TelemetrySnapshot,
    negotiated: Option<&StreamNegotiation>,
) -> String {
    let base = match telemetry
        .codec
        .or_else(|| negotiated.map(|n| n.selected_codec))
    {
        Some(VideoCodecKind::Hevc) => "H.265 (HEVC)",
        Some(VideoCodecKind::H264) => "H.264",
        Some(VideoCodecKind::Av1) => "AV1",
        None => crate::i18n::t("session.network.codec_auto"),
    };
    let actual_codec = telemetry
        .codec
        .or_else(|| negotiated.map(|n| n.selected_codec));
    let chroma = telemetry.chroma.or_else(|| {
        negotiated.map(|n| {
            if Some(n.selected_codec) == actual_codec {
                n.chroma
            } else {
                ChromaSubsampling::Yuv420
            }
        })
    });
    let is_hdr10 = telemetry.color_depth.map_or_else(
        || {
            negotiated.is_some_and(|n| {
                n.color_depth == ColorDepth::Bit10 && Some(n.selected_codec) == actual_codec
            })
        },
        |depth| depth == ColorDepth::Bit10,
    );
    match (chroma == Some(ChromaSubsampling::Yuv444), is_hdr10) {
        (true, true) => format!("{base} · 4:4:4 · HDR10"),
        (true, false) => format!("{base} · 4:4:4"),
        (false, true) => format!("{base} · HDR10"),
        (false, false) => base.to_owned(),
    }
}

/// 按被控端平台返回默认采集管线简称（旧版对端未上报 `PeerCapabilitiesExt.capture_backend` 时的兼容回退）。
pub const fn format_capture_method_label(remote_os: Option<DeviceOs>) -> &'static str {
    match remote_os {
        Some(DeviceOs::Windows) => "DXGI",
        Some(DeviceOs::MacOs) => "SCK",
        Some(DeviceOs::Linux) => "PipeWire / X11",
        Some(DeviceOs::Unknown) | None => "--",
    }
}

/// 优先读取被控端 `PeerCapabilitiesExt` 上报的真实采集后端（如 `DXGI` / `WGC` / `SCK` / `PipeWire` / `X11`），
/// 未上报或为空串时回退平台默认采集标签。
pub fn resolve_capture_method_label(
    telemetry: &TelemetrySnapshot,
    remote_os: Option<DeviceOs>,
) -> String {
    telemetry
        .capture_backend
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format_capture_method_label(remote_os).to_owned())
}

/// 格式化本机（控制端）操作系统与架构标签（纯编译期架构常量组合，零不安全 FFI 与平台耦合）。
pub fn format_local_os_label_for(os: DeviceOs, arch: &str) -> String {
    let arch_suffix = match (os, arch) {
        (DeviceOs::MacOs, "x86_64") => "Intel",
        (DeviceOs::MacOs, "aarch64") => "Apple Silicon",
        (_, "x86_64") => "64-bit",
        (_, "aarch64") => "ARM64",
        (_, "x86") => "32-bit",
        (_, other) => other,
    };
    let os_name = match os {
        DeviceOs::Windows => "Windows",
        DeviceOs::MacOs => "macOS",
        DeviceOs::Linux => "Linux",
        DeviceOs::Unknown => "Desktop",
    };
    format!("{os_name} {arch_suffix}")
}

/// 格式化被控端系统可读标签。
pub const fn format_remote_os_label(remote_os: Option<DeviceOs>) -> &'static str {
    match remote_os {
        Some(DeviceOs::Windows) => "Windows",
        Some(DeviceOs::MacOs) => "macOS",
        Some(DeviceOs::Linux) => "Linux",
        Some(DeviceOs::Unknown) | None => "--",
    }
}

/// 构造顶栏信号格悬停精炼提示文本（弹层收起时显示）。
pub fn build_signal_trigger_tooltip(telemetry: &TelemetrySnapshot) -> String {
    let channel = format_encrypted_channel_label(telemetry.path_kind);
    if telemetry.path_kind == TransportPathKind::Connecting {
        crate::i18n::tf(
            "session.network.signal_tooltip_connecting",
            &[("channel", channel)],
        )
    } else {
        let rtt = telemetry.rtt_ms.to_string();
        let loss = format!("{:.1}", telemetry.packet_loss_pct.max(0.0));
        crate::i18n::tf(
            "session.network.signal_tooltip_active",
            &[("channel", channel), ("rtt", &rtt), ("loss", &loss)],
        )
    }
}

/// 手动直连入口的状态与操作文案由同一阶段派生，避免探测期间重复发起。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct P2pUpgradeActionModel {
    pub status_text: &'static str,
    pub button_label: &'static str,
    pub button_disabled: bool,
    /// 由最近一轮脱敏遥测诊断提炼的单短语，避免向界面透传地址或冗长底层错误。
    pub diagnostic: &'static str,
}

/// 将遥测末尾的脱敏诊断压缩为稳定短语（兼容中英文）；无法归类时保持空，不伪造失败原因。
fn concise_p2p_diagnostic(raw: &str) -> &'static str {
    let tail = raw.rsplit(" · ").next().unwrap_or(raw).trim();
    let lower = tail.to_ascii_lowercase();
    if tail.is_empty()
        || tail == "原生路径"
        || tail == "P2P 升级路径"
        || lower == "native path"
        || lower == "p2p upgrade path"
    {
        return "";
    }
    if tail.contains("撤销")
        || tail.contains("强制中继")
        || lower.contains("revoked")
        || lower.contains("force relay")
    {
        crate::i18n::t("session.network.diag_policy_revoked")
    } else if tail.contains("超时") || lower.contains("timeout") || lower.contains("timed out") {
        crate::i18n::t("session.network.diag_probe_timeout")
    } else if tail.contains("信令")
        || tail.contains("无效")
        || lower.contains("signaling")
        || lower.contains("invalid candidate")
    {
        crate::i18n::t("session.network.diag_invalid_candidate")
    } else if tail.contains("维护")
        || tail.contains("继续")
        || lower.contains("background")
        || lower.contains("maintenance")
        || lower.contains("recheck")
    {
        crate::i18n::t("session.network.diag_background_recheck")
    } else if tail.contains("传输") || lower.contains("transport") {
        crate::i18n::t("session.network.diag_transport_verify_failed")
    } else if tail.contains("取消") || lower.contains("cancelled") || lower.contains("canceled") {
        crate::i18n::t("session.network.diag_round_cancelled")
    } else if tail.contains("探测")
        || tail.contains("握手")
        || lower.contains("probing")
        || lower.contains("handshake")
    {
        crate::i18n::t("session.network.diag_probing_peer")
    } else {
        ""
    }
}

impl P2pUpgradeActionModel {
    /// 只为允许升级的中继提供操作；阶段可能滞后于真实路径，因此先检查路径和用户设置。
    pub fn for_path(
        telemetry: &TelemetrySnapshot,
        force_relay: bool,
        optimistic_probing: bool,
    ) -> Option<Self> {
        if force_relay || telemetry.path_kind != TransportPathKind::Relay {
            return None;
        }
        let (status_text, button_label, button_disabled) = match telemetry.p2p_upgrade_phase {
            P2pUpgradePhase::Unavailable => return None,
            _ if optimistic_probing => (
                crate::i18n::t("session.network.p2p_status_probing"),
                crate::i18n::t("session.network.p2p_btn_probing"),
                true,
            ),
            P2pUpgradePhase::Probing => (
                crate::i18n::t("session.network.p2p_status_probing"),
                crate::i18n::t("session.network.p2p_btn_probing"),
                true,
            ),
            P2pUpgradePhase::Cooldown => (
                crate::i18n::t("session.network.p2p_status_cooldown"),
                crate::i18n::t("session.network.p2p_btn_try_switch"),
                false,
            ),
            P2pUpgradePhase::Idle | P2pUpgradePhase::UpgradedDirect => (
                crate::i18n::t("session.network.p2p_status_not_direct"),
                crate::i18n::t("session.network.p2p_btn_try_switch"),
                false,
            ),
        };
        Some(Self {
            status_text,
            button_label,
            button_disabled,
            diagnostic: concise_p2p_diagnostic(&telemetry.p2p_diagnostics),
        })
    }
}
