//! 控制器批量断开错误收集与乐观标记清理单元测试（外置）。
//!
//! @author kongweiguang

use super::*;

/// 验证首个断开失败不会短路后续会话，并且所有乐观断开标记都会清除。
#[tokio::test]
async fn disconnect_all_continues_after_error_and_clears_pending_ids() {
    let first = SessionId::new();
    let second = SessionId::new();
    let disconnecting_ids = std::sync::Mutex::new(HashSet::new());
    let disconnected = std::sync::Mutex::new(Vec::new());

    let (count, errors) =
        run_disconnect_all_sessions(vec![first, second], &disconnecting_ids, |session_id| {
            let result = if session_id == first {
                Err(AppError::Internal("first disconnect failed".to_owned()))
            } else {
                disconnected
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(session_id);
                Ok(true)
            };
            std::future::ready(result)
        })
        .await;

    assert_eq!(count, 1);
    assert_eq!(errors, ["内部错误：first disconnect failed"]);
    assert_eq!(
        *disconnected
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
        [second]
    );
    assert!(
        disconnecting_ids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty()
    );
}
