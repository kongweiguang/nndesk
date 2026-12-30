//! 零拷贝编码回调的降档边界。所有回调均以空样本同步触发，不需要真实硬件。
//! @author kongweiguang

use super::*;

/// 两帧同时在途时，降档前提交的帧和未知令牌均不能令新窗口收紧，驱动错误仍须上报。
#[test]
fn only_current_budget_drops_trigger_recovery() {
    let dropped = K_VT_ENCODE_INFO_FRAME_DROPPED;
    for (status, flags, recover) in [
        (0, dropped, true),
        (0, 0, false),
        (VT_INVALID_SESSION_ERR, dropped, false),
    ] {
        let mut state = AsyncZeroCopyInner::new();
        let frame = InFlightFrameRecord {
            token: 1,
            session_epoch: state.session_epoch,
            display_id: 0,
            capture_timestamp_us: 0,
            is_keepalive: false,
            submit_mono_us: 0,
            req_key_gen: 1,
            requested_key: false,
            before_rate_cut: false,
        };
        state.jit.on_submitted(0);
        state.in_flight_records.push_back(frame);
        state.frame_dropped = true;
        state.begin_rate_cut();
        assert!(!state.frame_dropped);
        state.jit.on_submitted(1);
        state
            .in_flight_records
            .push_back(InFlightFrameRecord { token: 2, ..frame });
        let mut shared = AsyncZeroCopyShared {
            clock_origin: Instant::now(),
            mutex: Mutex::new(state),
            waker: None,
        };
        for (token, code, info) in [(9usize, 0, dropped), (1, 0, dropped), (2, status, flags)] {
            // SAFETY: 同步调用持有 shared，令牌仅用于查找记录，空样本不会解引用。
            unsafe {
                vt_zero_copy_output_callback(
                    (&raw mut shared).cast(),
                    token as *mut c_void,
                    code,
                    info,
                    std::ptr::null_mut(),
                );
            }
            let state = shared.mutex.get_mut().unwrap();
            assert_eq!(state.frame_dropped, token == 2 && recover);
            assert_eq!(
                state.invalid_session_flagged,
                code == VT_INVALID_SESSION_ERR
            );
        }
        let state = shared.mutex.get_mut().unwrap();
        assert_eq!(state.jit.in_flight(), 0);
        assert!(state.in_flight_records.is_empty());
        if status == 0 {
            assert!(state.completed_outputs.is_empty());
        } else {
            assert_eq!(
                state.completed_outputs.pop_front().unwrap().err(),
                Some(status)
            );
        }
    }
}
