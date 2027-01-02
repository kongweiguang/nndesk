//! 桌面内嵌被控端普通采集路径运行器启动辅助（拆离自 `host_service_media.rs`）。
//!
//! @author kongweiguang

use nndesk_media::{
    CaptureFactory, FrameBufferPool, HostMediaConfig, HostMediaRunner, SelectedEncoder,
};
use nndesk_session_core::AppError;

use super::media_bootstrap::StartedHostMedia;
use crate::host_net_diag::{capture_backend_short_label, default_platform_capture_backend_label};

/// 启动普通采集路径，保留运行器跨屏复用的协商上限。
pub(super) fn spawn_standard_runner(
    selected: SelectedEncoder,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
    capturer_builder: super::CapturerBuilder,
    use_paired: bool,
    use_default_capture_factory: bool,
    effective_hw_allowed: bool,
) -> Result<StartedHostMedia, AppError> {
    let effective = selected.effective;
    let encoder_config = selected.config;
    let hw_encode = effective.hw_accelerated;
    let encoder = selected.encoder;
    if use_paired && !cfg!(windows) {
        let paired = CaptureFactory::create_host_capture_and_input_with_cursor_mode(
            Some(media_config.initial_display_id),
            pool.clone(),
            media_config.cursor_capture_mode,
        )?;
        let capture_backend = capture_backend_short_label(paired.backend);
        let runner =
            HostMediaRunner::spawn_validated(paired.capturer, encoder, media_config, Some(pool))?;
        Ok(StartedHostMedia {
            runner,
            paired_injector: Some(paired.injector),
            effective,
            encoder_config,
            hw_encode,
            effective_hw_allowed,
            capture_backend,
        })
    } else {
        let display_id = media_config.initial_display_id;
        let requested_cursor_mode = media_config.cursor_capture_mode;
        let runner = if use_default_capture_factory {
            let (_, capturer) = CaptureFactory::create_with_cursor_mode(
                Some(display_id),
                pool.clone(),
                requested_cursor_mode,
            )?;
            HostMediaRunner::spawn_validated(capturer, encoder, media_config, Some(pool))?
        } else {
            let pool_for_cap = pool.clone();
            HostMediaRunner::spawn_validated_with_capturer_builder(
                move || {
                    let mut capturer = (capturer_builder)(display_id, pool_for_cap)?;
                    capturer.set_cursor_capture_mode(requested_cursor_mode)?;
                    Ok(capturer)
                },
                encoder,
                media_config,
                Some(pool),
            )?
        };
        let capture_backend = runner
            .capture_backend_label()
            .unwrap_or_else(default_platform_capture_backend_label);
        Ok(StartedHostMedia {
            runner,
            paired_injector: None,
            effective,
            encoder_config,
            hw_encode,
            effective_hw_allowed,
            capture_backend,
        })
    }
}
