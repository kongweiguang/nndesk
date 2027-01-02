//! 远程桌面画布缩放几何与坐标映射集成测试：验证 Fit / 1:1 原始尺寸、黑边拒收、滚动钳制与帧池回收。
//!
//! @author kongweiguang

use nndesk_session_core::ports::media::{DecodedFrame, PixelFormat};
use nndesk_ui::session::video_canvas::{
    compute_cursor_overlay_bounds_at, snap_origin_to_physical_pixel,
};
use nndesk_ui::{ScaleMode, VideoFrameStore, ViewportGeometry};

#[test]
fn fit_mode_centers_letterboxed_and_pillarboxed_frames() {
    // 16:9 远端画面放入较窄容器（上下留黑边 letterbox）
    let letterbox =
        ViewportGeometry::new_with_scale_factor(1000.0, 1000.0, 1920, 1080, ScaleMode::Fit, 1.0);
    let (ox, oy, w, h) = letterbox.image_bounds();
    assert!((ox - 0.0).abs() < 0.01);
    assert!((w - 1000.0).abs() < 0.01);
    assert_eq!(h, 562.0);
    assert_eq!(oy, 219.0);
    // 落在顶部黑边区域必须返回 None
    assert_eq!(letterbox.map_to_remote_pixel(500.0, 100.0), None);
    assert_eq!(letterbox.map_to_normalized(500.0, 100.0), None);

    // 16:9 远端画面放入超宽容器（左右留黑边 pillarbox）
    let pillarbox =
        ViewportGeometry::new_with_scale_factor(2560.0, 1080.0, 1920, 1080, ScaleMode::Fit, 1.0);
    let (pox, poy, pw, ph) = pillarbox.image_bounds();
    assert!((pox - 320.0).abs() < 0.01);
    assert!((poy - 0.0).abs() < 0.01);
    assert!((pw - 1920.0).abs() < 0.01);
    assert!((ph - 1080.0).abs() < 0.01);
    // 左黑边与右黑边外拒收
    assert_eq!(pillarbox.map_to_remote_pixel(319.9, 540.0), None);
    assert_eq!(pillarbox.map_to_remote_pixel(2240.0, 540.0), None);
    // 左上与右下真实有效像素精确映射
    assert_eq!(pillarbox.map_to_remote_pixel(320.0, 0.0), Some((0, 0)));
    assert_eq!(
        pillarbox.map_to_remote_pixel(2239.9, 1079.9),
        Some((1919, 1079))
    );
}

#[test]
fn native_one_to_one_clamps_scroll_and_maps_scrolled_coordinates() {
    let clamped = ViewportGeometry::clamp_native_scroll_with_scale(
        1000.0,
        600.0,
        1920,
        1080,
        1.0,
        (9999.0, -50.0),
    );
    assert_eq!(clamped, (920.0, 0.0));

    let nan_clamped = ViewportGeometry::clamp_native_scroll_with_scale(
        1000.0,
        600.0,
        1920,
        1080,
        1.0,
        (f32::NAN, f32::INFINITY),
    );
    assert_eq!(nan_clamped, (0.0, 0.0));

    let scrolled = ViewportGeometry::new_with_scale_factor(
        1000.0,
        600.0,
        1920,
        1080,
        ScaleMode::NativeOneToOne,
        1.0,
    )
    .with_native_scroll((500.0, 200.0));
    assert_eq!(scrolled.map_to_remote_pixel(10.0, 20.0), Some((510, 220)));

    let norm = scrolled.map_to_normalized(10.0, 20.0);
    assert!(norm.is_some());
    if let Some(coord) = norm {
        let (rx, ry) = coord.to_pixel(1920, 1080);
        assert!(rx.abs_diff(510) <= 1);
        assert!(ry.abs_diff(220) <= 1);
    }
}

#[test]
fn invalid_dimensions_and_nan_pointers_are_safely_rejected() {
    let zero_container =
        ViewportGeometry::new_with_scale_factor(0.0, 800.0, 1920, 1080, ScaleMode::Fit, 1.0);
    assert_eq!(zero_container.image_bounds(), (0.0, 0.0, 0.0, 0.0));
    assert_eq!(zero_container.map_to_remote_pixel(10.0, 10.0), None);

    let valid =
        ViewportGeometry::new_with_scale_factor(1920.0, 1080.0, 1920, 1080, ScaleMode::Fit, 1.0);
    assert_eq!(valid.map_to_remote_pixel(f32::NAN, 10.0), None);
    assert_eq!(valid.map_to_remote_pixel(-1.0, 10.0), None);
    assert_eq!(valid.map_to_remote_pixel(1920.0, 10.0), None);
}

#[test]
fn video_frame_store_validates_bgra_stride_and_retires_previous_frames() {
    let mut store = VideoFrameStore::default();

    // 拒绝非 BGRA8 格式
    let invalid_format = DecodedFrame {
        frame_seq: 1,
        capture_timestamp_us: 100,
        decode_time_us: 10,
        width: 4,
        height: 4,
        stride: 16,
        pixel_format: PixelFormat::Nv12,
        data: vec![0u8; 64],
    };
    assert!(store.push_decoded_frame(&invalid_format).is_err());

    // 支持带行填充步幅（stride > width * 4）的 BGRA8 帧
    let frame1 = DecodedFrame {
        frame_seq: 1,
        capture_timestamp_us: 100,
        decode_time_us: 10,
        width: 4,
        height: 2,
        stride: 24,
        pixel_format: PixelFormat::Bgra8,
        data: vec![0xFF; 48],
    };
    // 推入第 1 帧并模拟 GPU 绘制上传后，再推入第 2 帧，仅已绘制过的第 1 帧进入退休回收队列
    assert!(store.push_decoded_frame(&frame1).is_ok());
    assert_eq!(store.resolution(), (4, 2));
    assert_eq!(store.last_frame_seq(), 1);
    assert_eq!(store.retired_count(), 0);
    store.mark_current_painted();

    let frame2 = DecodedFrame {
        frame_seq: 2,
        capture_timestamp_us: 200,
        decode_time_us: 12,
        width: 8,
        height: 4,
        stride: 32,
        pixel_format: PixelFormat::Bgra8,
        data: vec![0x7F; 128],
    };
    assert!(store.push_decoded_frame(&frame2).is_ok());
    assert_eq!(store.resolution(), (8, 4));
    assert_eq!(store.last_frame_seq(), 2);
    assert_eq!(store.retired_count(), 1);
    store.mark_current_painted();

    let all = store.drain_all();
    assert_eq!(all.len(), 2);
    assert!(store.current_image().is_none());
}

#[test]
fn unrendered_background_frames_never_accumulate_in_retired_queue() {
    let mut store = VideoFrameStore::default();
    for seq in 1..=120u64 {
        let frame = DecodedFrame {
            frame_seq: seq,
            capture_timestamp_us: seq * 7_000,
            decode_time_us: 1_200,
            width: 16,
            height: 8,
            stride: 64,
            pixel_format: PixelFormat::Bgra8,
            data: vec![(seq & 0xFF) as u8; 512],
        };
        assert!(store.push_decoded_frame(&frame).is_ok());
        // 未调用 mark_current_painted()，代表窗口最小化或被遮挡未上传 GPU 图集
        assert_eq!(store.retired_count(), 0);
    }
    assert_eq!(store.last_frame_seq(), 120);
    // 未上传过 GPU 图集的活帧在 drain_all 时无需交给 window.drop_image
    assert!(store.drain_all().is_empty());
    assert!(store.current_image().is_none());
}

#[test]
fn fit_mode_snaps_near_integer_multiples_to_exact_physical_pixels() {
    // 1× 容器略大于源分辨率 <= 1px 时吸附到精确 1920 × 1080；略小时严禁向上越界，保障右/底边缘 100% 命中。
    let one_x_larger =
        ViewportGeometry::new_with_scale_factor(1920.6, 1080.4, 1920, 1080, ScaleMode::Fit, 1.0);
    assert_eq!(one_x_larger.image_bounds(), (0.0, 0.0, 1920.0, 1080.0));

    let one_x_smaller =
        ViewportGeometry::new_with_scale_factor(1919.4, 1079.6, 1920, 1080, ScaleMode::Fit, 1.0);
    let (_, _, sw, sh) = one_x_smaller.image_bounds();
    assert!(
        sw <= 1919.4 && sh <= 1079.6,
        "不得向上吸附越出容器边界: ({sw}, {sh})"
    );
    assert_eq!(
        one_x_smaller.map_to_remote_pixel(sw - 0.1, sh - 0.1),
        Some((1919, 1079))
    );

    // 2× Retina/200% DPI 容器略大于 2× 物理像素 <= 1px 时精确吸附到 3840 × 2160 物理像素。
    let two_x_larger =
        ViewportGeometry::new_with_scale_factor(1920.3, 1080.2, 1920, 1080, ScaleMode::Fit, 2.0);
    assert_eq!(two_x_larger.image_bounds(), (0.0, 0.0, 1920.0, 1080.0));

    let two_x_smaller =
        ViewportGeometry::new_with_scale_factor(1919.7, 1079.8, 1920, 1080, ScaleMode::Fit, 2.0);
    let (_, _, tw, th) = two_x_smaller.image_bounds();
    assert!(
        tw <= 1919.7 && th <= 1079.8,
        "2× 下同样不得越界: ({tw}, {th})"
    );

    // 150% DPI 恰好对应 1920 × 1080 物理像素（1280 × 720 逻辑）应零偏移满铺。
    let dpi_150 =
        ViewportGeometry::new_with_scale_factor(1280.0, 720.0, 1920, 1080, ScaleMode::Fit, 1.5);
    assert_eq!(dpi_150.image_bounds(), (0.0, 0.0, 1280.0, 720.0));

    // 非整数倍缩放：起点与宽高乘以 scale_factor 后均为精确整数物理像素。
    let arbitrary =
        ViewportGeometry::new_with_scale_factor(1000.3, 700.7, 1920, 1080, ScaleMode::Fit, 1.5);
    let (ox, oy, w, h) = arbitrary.image_bounds();
    for val in [ox, oy, w, h] {
        let phys = val * 1.5;
        assert!(
            (phys - phys.round()).abs() < 1e-3,
            "值 {val} 在 1.5× DPI 下必须对齐物理像素整数格点 (phys={phys})"
        );
    }
}

#[test]
fn origin_native_scroll_and_cursor_overlay_align_to_physical_pixels() {
    let sf = 2.0_f32;
    let (ox, oy) = snap_origin_to_physical_pixel(10.2, 36.3, sf);
    assert_eq!((ox, oy), (10.0, 36.5));

    // 1:1 模式滚动偏移对齐到物理像素整数格点（2× 下为 0.5 逻辑像素步长）。
    let scrolled = ViewportGeometry::new_with_scale_factor(
        600.0,
        400.0,
        1920,
        1080,
        ScaleMode::NativeOneToOne,
        sf,
    )
    .with_native_scroll((100.3, 50.2));
    let (ix, iy, iw, ih) = scrolled.image_bounds();
    assert_eq!((ix, iy, iw, ih), (-100.5, -50.0, 960.0, 540.0));

    // 鼠标归一化坐标反算使用同一份对齐后的矩形，原点偏移为 0。
    let norm = scrolled
        .map_to_normalized(0.0, 0.0)
        .expect("aligned viewport origin must map");
    let (rx, ry) = norm.to_pixel(1920, 1080);
    assert!(rx.abs_diff(201) <= 1);
    assert!(ry.abs_diff(100) <= 1);

    // 光标叠加矩形同样严格落在物理像素整数格点。
    let (cx, cy, cw, ch) = compute_cursor_overlay_bounds_at(&scrolled, (12.3, 24.7), 32, 32, 3, 5)
        .expect("cursor overlay bounds");
    for val in [cx, cy, cw, ch] {
        let phys = val * sf;
        assert!(
            (phys - phys.round()).abs() < 1e-3,
            "光标边界 {val} 在 {sf}× DPI 下必须对齐物理像素整数格点 (phys={phys})"
        );
    }
}
