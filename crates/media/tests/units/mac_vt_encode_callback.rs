//! 模拟系统回调，不依赖能否触发特定机型的低延迟限速。
//! @author kongweiguang

use super::*;

/// 仅对成功且明确标记为丢弃的帧返回空输出，用户的关键帧请求须一直保留。
#[test]
fn only_explicit_successful_drops_are_soft_skips() {
    let dropped = K_VT_ENCODE_INFO_FRAME_DROPPED;
    for (status, flags, failed) in [
        (0, dropped, false),
        (0, dropped | 1, false),
        (0, 0, true),
        (-12903, dropped, true),
        (-12900, 0, true),
    ] {
        let mut state = EncodeCallbackState::new();
        let inner = state.mutex.get_mut().unwrap();
        let seq = inner.seq_gate.begin_frame();
        inner.need_idr = true;
        inner.annexb.push(42);
        inner.last_format_ptr = 123;
        // SAFETY: 同步调用，指向存活的独占状态。空样本不允许被解引用。
        unsafe {
            vt_encode_output_callback(
                (&raw mut state).cast(),
                seq as *mut c_void,
                status,
                flags,
                ptr::null_mut(),
            );
        }
        let inner = state.mutex.get_mut().unwrap();
        assert!(inner.ready && !inner.idr_out && inner.need_idr);
        assert!(inner.annexb.is_empty());
        assert_eq!(inner.last_format_ptr, 123);
        assert_eq!(inner.failed, failed);
        assert_eq!(inner.error_detail.is_some(), failed);
    }
}
