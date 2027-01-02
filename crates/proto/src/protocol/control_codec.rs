//! ControlMessage 特性位门控、载荷上限校验与长度前缀 postcard 编解码。
//!
//! @author kongweiguang

use crate::protocol::{
    control::{
        ControlMessage, LENGTH_PREFIX_BYTES, MAX_CONTROL_FRAME_BYTES,
        MAX_CONTROL_MESSAGE_DISCRIMINANT,
    },
    control_ext::{
        AppWindowInputEvent, FEAT_APP_ICONS, FEAT_APPS_CATALOG_V2, FEAT_BIDIR_VIRTUAL_FILE_TREE,
        FEAT_CURSOR_PRESENTATION, FEAT_DIAG_PROBE, FEAT_MOBILE_VIEWPORT_FIT, FEAT_OOB_P2P_UPGRADE,
        FEAT_REMOTE_FILE_OFFER, FEAT_SAME_ACCOUNT_TAKEOVER, FEAT_STANDALONE_APP,
        FEAT_STANDALONE_APP_CATALOG, FEAT_STANDALONE_INPUT_EPOCH, FEAT_SYSTEM_CONTROL_TRACKED_ACK,
        FEAT_TRAVERSAL_V2, FEAT_TRAVERSAL_V3, FEAT_WEBRTC_SIGNAL, MAX_APP_ICON_BYTES,
        MAX_APP_ICONS, MAX_APP_PATH_BYTES, MAX_DIAG_PROBE_PAYLOAD_BYTES,
        MAX_P2P_UPGRADE_CANDIDATES, MAX_P2P_UPGRADE_REASON_BYTES, MAX_TAKEOVER_NAME_BYTES,
        MAX_TAKEOVER_REASON_BYTES, MAX_VIRTUAL_FILE_TREE_ENTRIES, P2pUpgradeMessage,
        validate_wire_virtual_relative_path,
    },
    error::ProtocolError,
};

impl ControlMessage {
    /// 返回该消息依赖的扩展特性位（基础消息返回 `0`），供发送方按对端 `feature_bits` 门控，
    /// 避免向未声明支持的旧版对端发送其无法解码的扩展变体。
    pub fn required_feature_bit(&self) -> u64 {
        match self {
            Self::DiagProbeRequest { .. } | Self::DiagProbeResponse { .. } => FEAT_DIAG_PROBE,
            Self::RemoteFilesOffered { .. } => FEAT_REMOTE_FILE_OFFER,
            Self::MobileViewportFitRequest { .. } | Self::MobileViewportFitAck { .. } => {
                FEAT_MOBILE_VIEWPORT_FIT
            }
            Self::ListAppsCatalogV2 | Self::AppsCatalogV2 { .. } => FEAT_APPS_CATALOG_V2,
            Self::WebRtcSignal { .. } => FEAT_WEBRTC_SIGNAL,
            Self::ClipboardVirtualFilesOffer { .. } => FEAT_BIDIR_VIRTUAL_FILE_TREE,
            Self::P2pUpgradeSignal(
                P2pUpgradeMessage::TraversalV3Offer { .. }
                | P2pUpgradeMessage::TraversalV3Answer { .. }
                | P2pUpgradeMessage::TraversalV3Plan { .. }
                | P2pUpgradeMessage::TraversalV3Ready { .. },
            ) => FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V3,
            Self::P2pUpgradeSignal(
                P2pUpgradeMessage::TraversalV2Offer { .. }
                | P2pUpgradeMessage::TraversalV2Answer { .. }
                | P2pUpgradeMessage::TraversalV2Plan { .. }
                | P2pUpgradeMessage::TraversalV2Ready { .. },
            ) => FEAT_OOB_P2P_UPGRADE | FEAT_TRAVERSAL_V2,
            Self::P2pUpgradeSignal(_) => FEAT_OOB_P2P_UPGRADE,
            Self::GetAppIcons { .. } | Self::AppIconsResponse { .. } => FEAT_APP_ICONS,
            Self::ListStandaloneApps { .. } | Self::StandaloneApps { .. } => {
                FEAT_STANDALONE_APP_CATALOG
            }
            Self::SessionReconnectClaim { .. }
            | Self::AppLaunchOrAttach { .. }
            | Self::AppLaunchResult { .. }
            | Self::AppWindowCatalogUpdate { .. }
            | Self::AppWindowStreamBound { .. }
            | Self::AppWindowCommand { .. }
            | Self::AppWindowInput { .. }
            | Self::AppWindowPauseNotice { .. }
            | Self::AppCancelLaunch { .. }
            | Self::AppReattach { .. } => FEAT_STANDALONE_APP,
            Self::TrackedSetPrivacyMode { .. }
            | Self::TrackedLockRemoteInput { .. }
            | Self::SystemControlAckTracked { .. } => FEAT_SYSTEM_CONTROL_TRACKED_ACK,
            Self::AppWindowInputEpoch { .. } => FEAT_STANDALONE_INPUT_EPOCH,
            Self::CursorPresentationChanged(_) | Self::CursorState(_) => FEAT_CURSOR_PRESENTATION,
            Self::SessionTakeoverRequest { .. }
            | Self::SessionTakeoverConflict(_)
            | Self::SessionTakenOver { .. } => FEAT_SAME_ACCOUNT_TAKEOVER,
            _ => 0,
        }
    }

    /// 执行全位协商校验（all-bits）：多特性位联合要求（如 OOB + V3）必须全部置位才返回 `true`。
    pub fn has_required_features(&self, negotiated_bits: u64) -> bool {
        let required = self.required_feature_bit();
        required == 0 || (negotiated_bits & required) == required
    }

    /// 判断当前消息是否为 Traversal V3 扩展帧（解码时必须额外拒绝帧内尾随多余字节）。
    pub fn is_traversal_v3_signal(&self) -> bool {
        matches!(
            self,
            Self::P2pUpgradeSignal(
                P2pUpgradeMessage::TraversalV3Offer { .. }
                    | P2pUpgradeMessage::TraversalV3Answer { .. }
                    | P2pUpgradeMessage::TraversalV3Plan { .. }
                    | P2pUpgradeMessage::TraversalV3Ready { .. }
            )
        )
    }

    /// 编解码共用载荷预算，限制单图和批量大小，避免目录请求放大。
    fn validate_extension_limits(&self) -> Result<(), ProtocolError> {
        let check = |actual: usize, max: usize| {
            if actual > max {
                Err(ProtocolError::PayloadTooLarge { max, actual })
            } else {
                Ok(())
            }
        };
        match self {
            Self::GetAppIcons { paths } => {
                check(paths.len(), MAX_APP_ICONS)?;
                paths
                    .iter()
                    .try_for_each(|path| check(path.len(), MAX_APP_PATH_BYTES))
            }
            Self::AppIconsResponse { icons } => {
                check(icons.len(), MAX_APP_ICONS)?;
                for icon in icons {
                    check(icon.path.len(), MAX_APP_PATH_BYTES)?;
                    check(icon.png_bytes.len(), MAX_APP_ICON_BYTES)?;
                }
                Ok(())
            }
            Self::AppReattach {
                app_id,
                executable_path,
                ..
            } => {
                check(app_id.len(), MAX_APP_PATH_BYTES)?;
                check(executable_path.len(), MAX_APP_PATH_BYTES)
            }
            Self::AppLaunchOrAttach {
                app_id,
                executable_path,
                args,
                ..
            } => {
                check(app_id.len(), MAX_APP_PATH_BYTES)?;
                check(executable_path.len(), MAX_APP_PATH_BYTES)?;
                check(args.len(), 128)?;
                args.iter()
                    .try_for_each(|arg| check(arg.len(), MAX_APP_PATH_BYTES))
            }
            Self::AppLaunchResult { windows, .. } | Self::AppWindowCatalogUpdate { windows } => {
                check(windows.len(), 256)
            }
            Self::AppWindowInput {
                event: AppWindowInputEvent::Text { text },
                ..
            }
            | Self::AppWindowInputEpoch {
                event: AppWindowInputEvent::Text { text },
                ..
            } => check(text.len(), 64 * 1024),
            Self::DiagProbeRequest {
                echo_bytes,
                uplink_payload,
                ..
            } => {
                check(uplink_payload.len(), MAX_DIAG_PROBE_PAYLOAD_BYTES)?;
                check(*echo_bytes as usize, MAX_DIAG_PROBE_PAYLOAD_BYTES)
            }
            Self::DiagProbeResponse {
                downlink_payload, ..
            } => check(downlink_payload.len(), MAX_DIAG_PROBE_PAYLOAD_BYTES),
            Self::ClipboardVirtualFilesOffer {
                top_items, entries, ..
            } => {
                check(top_items.len(), MAX_VIRTUAL_FILE_TREE_ENTRIES)?;
                check(entries.len(), MAX_VIRTUAL_FILE_TREE_ENTRIES)?;
                for top in top_items {
                    validate_wire_virtual_relative_path(&top.name)?;
                    if top.name.contains('/') {
                        return Err(ProtocolError::InvalidPayload {
                            reason: format!("顶层虚拟剪贴板条目名称不得含斜杠：{}", top.name),
                        });
                    }
                }
                for entry in entries {
                    validate_wire_virtual_relative_path(&entry.relative_path)?;
                }
                Ok(())
            }
            Self::CursorShape(cursor) => cursor.validate(),
            Self::CursorState(cursor) => cursor
                .validate()
                .map_err(|reason| ProtocolError::InvalidPayload { reason }),
            Self::SessionTakeoverConflict(conflict) => {
                check(conflict.holder_name.len(), MAX_TAKEOVER_NAME_BYTES)?;
                check(conflict.reason.len(), MAX_TAKEOVER_REASON_BYTES)
            }
            Self::SessionTakenOver {
                by_client_name,
                reason,
            } => {
                check(by_client_name.len(), MAX_TAKEOVER_NAME_BYTES)?;
                check(reason.len(), MAX_TAKEOVER_REASON_BYTES)
            }
            Self::P2pUpgradeSignal(
                P2pUpgradeMessage::Offer {
                    direct_candidates, ..
                }
                | P2pUpgradeMessage::Answer {
                    direct_candidates, ..
                },
            ) => {
                check(direct_candidates.len(), MAX_P2P_UPGRADE_CANDIDATES)?;
                for candidate in direct_candidates {
                    if candidate.is_empty() {
                        return Err(ProtocolError::InvalidPayload {
                            reason: "直连候选地址为空".to_owned(),
                        });
                    }
                    check(
                        candidate.len(),
                        crate::protocol::control_ext::MAX_CANDIDATE_BYTES,
                    )?;
                }
                Ok(())
            }
            Self::P2pUpgradeSignal(P2pUpgradeMessage::Abort { reason, .. }) => {
                check(reason.len(), MAX_P2P_UPGRADE_REASON_BYTES)
            }
            Self::P2pUpgradeSignal(
                P2pUpgradeMessage::TraversalV2Offer {
                    profile,
                    direct_candidates,
                    ..
                }
                | P2pUpgradeMessage::TraversalV2Answer {
                    profile,
                    direct_candidates,
                    ..
                },
            ) => {
                if profile.observed_public_addrs.len() > crate::domain::MAX_OBSERVED_PUBLIC_ADDRS {
                    return Err(ProtocolError::InvalidPayload {
                        reason: "NAT 观测地址数量超出上限".to_owned(),
                    });
                }
                for addr in &profile.observed_public_addrs {
                    if addr.port() == 0
                        || addr.ip().is_unspecified()
                        || addr.ip().is_multicast()
                        || addr.ip() == std::net::IpAddr::V4(std::net::Ipv4Addr::BROADCAST)
                    {
                        return Err(ProtocolError::InvalidPayload {
                            reason: "NAT 观测地址无效".to_owned(),
                        });
                    }
                }
                check(direct_candidates.len(), MAX_P2P_UPGRADE_CANDIDATES)?;
                for candidate in direct_candidates {
                    if candidate.is_empty() {
                        return Err(ProtocolError::InvalidPayload {
                            reason: "直连候选地址为空".to_owned(),
                        });
                    }
                    check(
                        candidate.len(),
                        crate::protocol::control_ext::MAX_CANDIDATE_BYTES,
                    )?;
                }
                Ok(())
            }
            Self::P2pUpgradeSignal(P2pUpgradeMessage::TraversalV2Plan { plan, .. }) => plan
                .validate()
                .map_err(|reason| ProtocolError::InvalidPayload {
                    reason: reason.to_owned(),
                }),
            Self::P2pUpgradeSignal(
                P2pUpgradeMessage::TraversalV3Offer {
                    profile,
                    resource_limit,
                    direct_candidates,
                    ..
                }
                | P2pUpgradeMessage::TraversalV3Answer {
                    profile,
                    resource_limit,
                    direct_candidates,
                    ..
                },
            ) => {
                profile
                    .validate()
                    .map_err(|reason| ProtocolError::InvalidPayload {
                        reason: reason.to_owned(),
                    })?;
                resource_limit
                    .validate()
                    .map_err(|reason| ProtocolError::InvalidPayload {
                        reason: reason.to_owned(),
                    })?;
                check(direct_candidates.len(), MAX_P2P_UPGRADE_CANDIDATES)?;
                for candidate in direct_candidates {
                    if candidate.is_empty() {
                        return Err(ProtocolError::InvalidPayload {
                            reason: "直连候选地址为空".to_owned(),
                        });
                    }
                    check(
                        candidate.len(),
                        crate::protocol::control_ext::MAX_CANDIDATE_BYTES,
                    )?;
                }
                Ok(())
            }
            Self::P2pUpgradeSignal(P2pUpgradeMessage::TraversalV3Plan { plan, .. }) => plan
                .validate()
                .map_err(|reason| ProtocolError::InvalidPayload {
                    reason: reason.to_owned(),
                }),
            _ => Ok(()),
        }
    }
}

/// 将 `ControlMessage` 编码为带 4 字节大端长度前缀的线缆帧，并强制检查上限。
pub fn encode_control_frame(message: &ControlMessage) -> Result<Vec<u8>, ProtocolError> {
    message.validate_extension_limits()?;
    let payload =
        postcard::to_allocvec(message).map_err(|err| ProtocolError::Codec(err.to_string()))?;
    if payload.len() > MAX_CONTROL_FRAME_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: MAX_CONTROL_FRAME_BYTES,
            actual: payload.len(),
        });
    }
    let mut framed = Vec::with_capacity(LENGTH_PREFIX_BYTES + payload.len());
    framed.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    framed.extend_from_slice(&payload);
    Ok(framed)
}

/// 从完整单帧字节切片解码 `ControlMessage`，拒绝截断与尾随多余字节。
pub fn decode_control_frame(bytes: &[u8]) -> Result<ControlMessage, ProtocolError> {
    match try_decode_control_frame(bytes)? {
        Some((message, consumed)) if consumed == bytes.len() => Ok(message),
        Some((_, consumed)) => Err(ProtocolError::InvalidPayload {
            reason: format!(
                "控制帧存在多余尾随字节：已消费 {consumed}，总长 {}",
                bytes.len()
            ),
        }),
        None => Err(ProtocolError::BufferTooShort {
            expected: expected_frame_len(bytes),
            actual: bytes.len(),
        }),
    }
}

/// 面向流式缓冲区的非破坏性尝试解码：半包返回 `Ok(None)`，完整包返回 `Ok(Some((msg, consumed)))`。
pub fn try_decode_control_frame(
    bytes: &[u8],
) -> Result<Option<(ControlMessage, usize)>, ProtocolError> {
    let Some(payload_len_u32) = crate::protocol::wire_read::read_u32_be(bytes, 0) else {
        return Ok(None);
    };
    let payload_len = payload_len_u32 as usize;
    if payload_len > MAX_CONTROL_FRAME_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: MAX_CONTROL_FRAME_BYTES,
            actual: payload_len,
        });
    }
    let total =
        LENGTH_PREFIX_BYTES
            .checked_add(payload_len)
            .ok_or(ProtocolError::PayloadTooLarge {
                max: MAX_CONTROL_FRAME_BYTES,
                actual: payload_len,
            })?;
    if bytes.len() < total {
        return Ok(None);
    }
    let (message, trailing): (ControlMessage, &[u8]) =
        postcard::take_from_bytes(&bytes[LENGTH_PREFIX_BYTES..total])
            .map_err(|err| ProtocolError::Codec(err.to_string()))?;
    if message.is_traversal_v3_signal() && !trailing.is_empty() {
        return Err(ProtocolError::InvalidPayload {
            reason: format!("Traversal V3 控制帧存在多余尾随字节：{}", trailing.len()),
        });
    }
    message.validate_extension_limits()?;
    Ok(Some((message, total)))
}

/// 面向新旧版本混跑的容错流式解码：与 `try_decode_control_frame` 相同，但当完整帧内出现
/// 本端不认识的枚举标签（对端新版末尾追加的变体，`postcard` 报 `DeserializeBadEnum`）时，
/// 返回 `Ok(Some((None, consumed)))`，调用方据 `consumed` 精确跳过该帧并记录告警，绝不断开整条会话。
///
/// 约束：长度前缀超限、截断以外的其他编解码错误仍按原样返回 `Err`，防止把真正的损坏数据当作未知变体吞掉。
pub fn try_decode_control_frame_tolerant(
    bytes: &[u8],
) -> Result<Option<(Option<ControlMessage>, usize)>, ProtocolError> {
    let Some(payload_len_u32) = crate::protocol::wire_read::read_u32_be(bytes, 0) else {
        return Ok(None);
    };
    let payload_len = payload_len_u32 as usize;
    if payload_len > MAX_CONTROL_FRAME_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: MAX_CONTROL_FRAME_BYTES,
            actual: payload_len,
        });
    }
    let total =
        LENGTH_PREFIX_BYTES
            .checked_add(payload_len)
            .ok_or(ProtocolError::PayloadTooLarge {
                max: MAX_CONTROL_FRAME_BYTES,
                actual: payload_len,
            })?;
    if bytes.len() < total {
        return Ok(None);
    }
    let payload = &bytes[LENGTH_PREFIX_BYTES..total];
    match postcard::take_from_bytes::<ControlMessage>(payload) {
        Ok((message, trailing)) => {
            if message.is_traversal_v3_signal() && !trailing.is_empty() {
                return Err(ProtocolError::InvalidPayload {
                    reason: format!("Traversal V3 控制帧存在多余尾随字节：{}", trailing.len()),
                });
            }
            message.validate_extension_limits()?;
            Ok(Some((Some(message), total)))
        }
        // 注意：`serde_derive` 为 enum 生成的 `Visitor::visit_u64` 遇到超界判别子时调用
        // `de::Error::invalid_value`，在 `postcard` 1.x 中映射为 `SerdeDeCustom` 而非 `DeserializeBadEnum`；
        // 因此必须联合首部 LEB128 判别子 `> MAX_CONTROL_MESSAGE_DISCRIMINANT` 精确放行未知新变体，同时拒绝已知变体的损坏载荷。
        Err(postcard::Error::DeserializeBadEnum | postcard::Error::SerdeDeCustom)
            if peek_postcard_varint_u32(payload)
                .is_some_and(|tag| tag > MAX_CONTROL_MESSAGE_DISCRIMINANT) =>
        {
            Ok(Some((None, total)))
        }
        Err(err) => Err(ProtocolError::Codec(err.to_string())),
    }
}

/// 无分配读取 `postcard` 载荷首部的 LEB128 `u32` 枚举判别子（最多 5 字节）。
fn peek_postcard_varint_u32(payload: &[u8]) -> Option<u32> {
    let mut out = 0_u32;
    for (i, &byte) in payload.iter().take(5).enumerate() {
        let low = u32::from(byte & 0x7F);
        if i == 4 && (byte & 0xF0) != 0 {
            return None;
        }
        out |= low << (7 * i);
        if (byte & 0x80) == 0 {
            return Some(out);
        }
    }
    None
}

/// 计算长度前缀指示的完整帧长度，供报错信息给出准确期望值。
fn expected_frame_len(bytes: &[u8]) -> usize {
    crate::protocol::wire_read::read_u32_be(bytes, 0).map_or(LENGTH_PREFIX_BYTES, |len| {
        LENGTH_PREFIX_BYTES.saturating_add(len as usize)
    })
}
