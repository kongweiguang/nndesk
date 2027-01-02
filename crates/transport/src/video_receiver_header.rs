//! Plane 2 视频帧头分段读取与半截 Reset 归因抢救辅助模块。
//!
//! @author kongweiguang

use iroh::endpoint::{ReadError, RecvStream, VarInt};
use nndesk_protocol::{FrameFlags, VIDEO_FRAME_HEADER_SIZE, WireVideoCodec};

use crate::{
    video_incoming_queue::MAX_TRACKED_DISPLAYS,
    video_sender::STILL_REFINEMENT_RESET_ERROR_CODE,
};

/// 单条入站视频 GoP Uni-Stream 读取结束的显式分类结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoGopStreamOutcome {
    /// 对端在完整帧边界正常结束流（EOF）。
    Completed,
    /// 对端发送 `RESET_STREAM` 或在帧头/帧载荷读取中途半截断开，主控端需按需发送 `RequestIdr`。
    StreamReset {
        display_id: Option<u16>,
        partial_frame_seq: Option<u64>,
    },
    /// 收到非法帧头，本地主动拦截丢弃该子流。
    InvalidHeader,
}

/// 从首帧半截被 `RESET_STREAM` 截断的帧头前缀字节中抢救 `display_id` 与 `frame_seq` 归因：
/// - `VideoFrameHeader` 大端布局中 `[0..8]` 为 `frame_seq`、`[16..18]` 为 `display_id`、`[18]` 为 `codec`、`[19]` 为 `flags`；
/// - 已读满 `>= 20` 字节且 `codec`/`flags` 合法，或已读满 `>= 18` 字节且 `display_id < MAX_TRACKED_DISPLAYS` 时，
///   可精确还原所属屏幕，彻底消除多屏会话下新订阅副屏首帧 Reset 丢失 `display_id` 的盲区。
pub fn salvage_partial_header_attribution(header_prefix: &[u8]) -> (Option<u16>, Option<u64>) {
    if header_prefix.len() < 18 {
        return (None, None);
    }
    let seq = u64::from_be_bytes([
        header_prefix[0],
        header_prefix[1],
        header_prefix[2],
        header_prefix[3],
        header_prefix[4],
        header_prefix[5],
        header_prefix[6],
        header_prefix[7],
    ]);
    let display_id = u16::from_be_bytes([header_prefix[16], header_prefix[17]]);
    if header_prefix.len() >= 20 {
        let valid_meta = WireVideoCodec::from_byte(header_prefix[18]).is_ok()
            && FrameFlags::from_bits(header_prefix[19]).is_ok();
        if valid_meta {
            return (Some(display_id), Some(seq));
        }
        return (None, None);
    }
    if usize::from(display_id) < MAX_TRACKED_DISPLAYS {
        (Some(display_id), Some(seq))
    } else {
        (None, None)
    }
}


pub(crate) enum HeaderReadResult {
    Complete([u8; VIDEO_FRAME_HEADER_SIZE]),
    CleanEof,
    ConnectionLost,
    /// `LOSSLESS_STILL` 非参考短命子流在帧头阶段被抢占 Reset：静默丢弃不向上游报错。
    LosslessStillAborted,
    ResetOrTruncated {
        salvaged_display_id: Option<u16>,
        salvaged_seq: Option<u64>,
    },
}

/// 判断已读到的帧头前缀是否已明确标识为 `LOSSLESS_STILL` 非参考静帧子流。
fn is_lossless_still_header_prefix(header_prefix: &[u8]) -> bool {
    header_prefix.len() >= 20
        && WireVideoCodec::from_byte(header_prefix[18]).is_ok()
        && FrameFlags::from_bits(header_prefix[19]).is_ok_and(FrameFlags::is_lossless_still)
}

/// 分段读取 28 字节视频帧头：保留已到达前缀字节，使流在帧头中途被 `Reset` 时仍能抢救 `display_id` 归因。
pub(crate) async fn read_header_preserving_prefix(recv: &mut RecvStream) -> HeaderReadResult {
    let mut buf = [0u8; VIDEO_FRAME_HEADER_SIZE];
    let mut filled = 0usize;
    while filled < VIDEO_FRAME_HEADER_SIZE {
        match recv.read(&mut buf[filled..]).await {
            Ok(Some(0)) | Ok(None) => {
                if filled == 0 {
                    return HeaderReadResult::CleanEof;
                }
                if is_lossless_still_header_prefix(&buf[..filled]) {
                    return HeaderReadResult::LosslessStillAborted;
                }
                let (salvaged_display_id, salvaged_seq) =
                    salvage_partial_header_attribution(&buf[..filled]);
                return HeaderReadResult::ResetOrTruncated {
                    salvaged_display_id,
                    salvaged_seq,
                };
            }
            Ok(Some(n)) => {
                filled = filled.saturating_add(n);
            }
            Err(ReadError::ConnectionLost(_)) => return HeaderReadResult::ConnectionLost,
            Err(ReadError::Reset(code))
                if code == VarInt::from_u32(STILL_REFINEMENT_RESET_ERROR_CODE) =>
            {
                return HeaderReadResult::LosslessStillAborted;
            }
            Err(_) => {
                if is_lossless_still_header_prefix(&buf[..filled]) {
                    return HeaderReadResult::LosslessStillAborted;
                }
                let (salvaged_display_id, salvaged_seq) =
                    salvage_partial_header_attribution(&buf[..filled]);
                return HeaderReadResult::ResetOrTruncated {
                    salvaged_display_id,
                    salvaged_seq,
                };
            }
        }
    }
    HeaderReadResult::Complete(buf)
}

