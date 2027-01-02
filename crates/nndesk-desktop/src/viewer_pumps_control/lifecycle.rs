//! 主控端控制泵生命周期收尾、提权回执判定与串行麦克风拉起辅助子模块。
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};

use nndesk_media::ViewerMediaRunner;
use nndesk_session_core::{ShutdownDeadline, ViewerSessionSnapshot};
use tokio_util::sync::CancellationToken;

use crate::viewer_session::LiveViewerSession;

/// 将麦克风硬件打开与推流启动下沉到独立串行异步任务（由 `voice_op_lock` 保序并受会话 `cancel` 约束），
/// 彻底避免 WASAPI/CoreAudio 设备初始化阻塞 Plane 0 控制接收主循环。
pub(super) fn spawn_serialized_voice_capture_start(
    session: Arc<LiveViewerSession>,
    action: nndesk_session_core::SystemControlKind,
    detail: Option<String>,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        let _guard = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            guard = session.voice_op_lock.lock() => guard,
        };
        if cancel.is_cancelled() {
            return;
        }
        session
            .confirm_and_start_voice_capture(action, detail, cancel)
            .await;
    });
}

/// 判定一条被拒绝的 `InputElevationRequired` 回执是否代表真实键鼠 `SendInput / UIPI` 注入拦截。
/// 主动提权与服务托管切换已由结构化 `SystemControlKind::{EnableHostService, HostServiceTakeover}` 表达，
/// 此处不再匹配中文业务文案子串。
pub fn should_activate_uac_warning_for_rejection(detail: Option<&str>) -> bool {
    match detail.map(str::trim).filter(|s| !s.is_empty()) {
        None => true,
        Some(text) => text.contains("UIPI") || text.contains("SendInput"),
    }
}

/// 统一收尾已中断的主控端媒体会话：取消全部管线任务、停止主/副屏解码线程、
/// 清空语音状态并在代次仍匹配时关闭编排器，返回关闭后的会话快照供上层决定失败展示或服务托管重连。
///
/// 设计取舍：视频接收循环与控制流接收循环共用同一幂等收尾入口，避免任一通道先断时重复回收
/// 解码线程或遗漏 `remote_failure` 提示；调用前由调用方判断是否为用户主动取消。
pub(in crate::viewer_pumps) async fn teardown_viewer_pipelines(
    session: &Arc<LiveViewerSession>,
    generation: nndesk_proto::SessionGeneration,
    reason: &str,
    runner_arc: &Arc<Mutex<Option<ViewerMediaRunner>>>,
    secondary_decoders: &Arc<Mutex<HashMap<u16, ViewerMediaRunner>>>,
    cancel: &CancellationToken,
) -> Option<ViewerSessionSnapshot> {
    cancel.cancel();
    session.reset_voice_state();
    let cleanup_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
    let mut runners: Vec<ViewerMediaRunner> = secondary_decoders
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .drain()
        .map(|(_, runner)| runner)
        .collect();
    if let Some(primary) = runner_arc.lock().unwrap_or_else(|p| p.into_inner()).take() {
        runners.push(primary);
    }
    for mut runner in runners {
        let remaining = cleanup_deadline.remaining();
        let stop_task = tokio::task::spawn_blocking(move || {
            let _ = runner.shutdown(cleanup_deadline);
        });
        if !remaining.is_zero() {
            let _ = tokio::time::timeout(remaining, stop_task).await;
        }
    }
    if session.orchestrator.snapshot().generation == generation
        && let Ok(closed_snap) = session
            .orchestrator
            .disconnect(reason, cleanup_deadline)
            .await
    {
        session.uac_warning.store(false, Ordering::Relaxed);
        return Some(closed_snap);
    }
    None
}
