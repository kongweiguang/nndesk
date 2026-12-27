//! Windows WASAPI COM 套间归属与跨短生命周期线程音频枚举回归测试。
//!
//! @author kongweiguang

#[cfg(all(feature = "desktop", windows))]
use nndesk_media::{
    audio::{
        enumerate_audio_input_devices, enumerate_audio_output_devices, has_audio_capture_endpoint,
        has_audio_playback_endpoint,
    },
    software_only_codec_probe_report,
};

/// 跨平台静态回归：锁死常驻 owner 线程的失败兜底语义，防止回退到短生命周期线程或 Once 吞错完成。
#[test]
fn cpal_owner_never_falls_back_to_short_lived_thread_and_retries_failures() {
    let source = include_str!("../src/audio/cpal_owner.rs").replace("\r\n", "\n");
    assert!(source.contains("catch_unwind(AssertUnwindSafe"));
    assert!(source.contains("static OWNER_READY: OnceLock<()> = OnceLock::new();"));
    assert!(
        !source.contains("Once::new()"),
        "Once 闭包结束即完成，无法支持失败重试"
    );
    // cpal::default_host() 仅允许出现在受保护的 default_cpal_host 与常驻线程闭包代码中（共 2 处），
    // spawn 失败分支不得再调用它做本地回退初始化；注释行不计入调用点。
    let code_lines: Vec<&str> = source
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("//"))
        .collect();
    let host_calls = code_lines
        .iter()
        .filter(|line| line.contains("cpal::default_host()"))
        .count();
    assert_eq!(host_calls, 2);
    assert!(source.contains("ready_rx"));
    assert!(source.contains(".expect(\"WASAPI COM owner thread exited during initialization\")"));
}

/// 回归：cpal 进程级 WASAPI 枚举器必须由常驻 STA 线程持有；
/// 逐个创建并立即退出短生命周期线程反复枚举端点与查询能力报告时，
/// 不得因首个创建线程退出触发 `CoUninitialize` 而在后续线程引发 `0xC0000005`。
#[cfg(all(feature = "desktop", windows))]
#[test]
fn wasapi_enumeration_survives_short_lived_thread_exit() {
    for round in 0..6 {
        let (outputs, inputs, capture, playback, host_caps, viewer_caps) =
            std::thread::Builder::new()
                .name(format!("nndesk-wasapi-probe-{round}"))
                .spawn(|| {
                    let outputs = enumerate_audio_output_devices();
                    let inputs = enumerate_audio_input_devices();
                    let capture = has_audio_capture_endpoint();
                    let playback = has_audio_playback_endpoint();
                    let report = software_only_codec_probe_report();
                    let host_caps = report.host_capabilities();
                    let viewer_caps = report.viewer_capabilities();
                    (outputs, inputs, capture, playback, host_caps, viewer_caps)
                })
                .expect("派生短生命周期音频探测线程")
                .join()
                .expect("短生命周期线程音频枚举不得触发原生访问违例");

        assert_eq!(host_caps.supports_opus_audio, capture);
        assert_eq!(viewer_caps.supports_opus_audio, playback);
        assert!(
            outputs
                .iter()
                .all(|dev| !dev.id.is_empty() && !dev.name.is_empty())
        );
        assert!(
            inputs
                .iter()
                .all(|dev| !dev.id.is_empty() && !dev.name.is_empty())
        );
    }
}
