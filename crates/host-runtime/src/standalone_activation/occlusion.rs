//! 多点遮挡采样几何求交与归属瞬态浮层分类（`standalone_activation` 子模块）。
//!
//! @author kongweiguang

/// 屏幕物理像素矩形，专门服务遮挡采样的安全交集运算。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SampleRect {
    pub(super) left: i32,
    pub(super) top: i32,
    pub(super) width: i32,
    pub(super) height: i32,
}

/// 将窗口 DWM 外框与虚拟桌面求交，极端坐标用宽整数避免溢出翻转。
pub(super) fn intersect_sample_rect(window: SampleRect, desktop: SampleRect) -> Option<SampleRect> {
    let left = i64::from(window.left).max(i64::from(desktop.left));
    let top = i64::from(window.top).max(i64::from(desktop.top));
    let right = (i64::from(window.left) + i64::from(window.width))
        .min(i64::from(desktop.left) + i64::from(desktop.width));
    let bottom = (i64::from(window.top) + i64::from(window.height))
        .min(i64::from(desktop.top) + i64::from(desktop.height));
    if right <= left || bottom <= top {
        return None;
    }
    Some(SampleRect {
        left: left as i32,
        top: top as i32,
        width: (right - left) as i32,
        height: (bottom - top) as i32,
    })
}

/// 生成中心与四个内缩象限中心点，用多点命中降低单点被临时浮层误判的概率。
pub(super) fn occlusion_sample_points(rect: SampleRect) -> [(i32, i32); 5] {
    let x0 = i64::from(rect.left) + i64::from(rect.width) / 4;
    let x1 = i64::from(rect.left) + (i64::from(rect.width) * 3) / 4;
    let y0 = i64::from(rect.top) + i64::from(rect.height) / 4;
    let y1 = i64::from(rect.top) + (i64::from(rect.height) * 3) / 4;
    let cx = i64::from(rect.left) + i64::from(rect.width) / 2;
    let cy = i64::from(rect.top) + i64::from(rect.height) / 2;
    [
        (cx as i32, cy as i32),
        (x0 as i32, y0 as i32),
        (x1 as i32, y0 as i32),
        (x0 as i32, y1 as i32),
        (x1 as i32, y1 as i32),
    ]
}

/// 单点遮挡分类：目标自身/归属瞬态浮层不构成遮挡，其它窗口为外部覆盖，缺失命中按歧义处理。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OcclusionHit {
    TargetOrOwned,
    Foreign,
    Ambiguous,
}

/// 只有全部有效采样点均被外部窗口覆盖才判定遮挡；部分可见、无交叠或查询歧义回退失焦。
pub(super) fn is_occluded_from_hits(hits: &[OcclusionHit]) -> bool {
    !hits.is_empty() && hits.iter().all(|hit| *hit == OcclusionHit::Foreign)
}

/// 激活遮挡采样与发现/输入共用同一关系分类器；Owner 被禁用的模态不得误判为瞬态浮层。
pub(super) fn is_verified_owned_transient(
    class_name: &str,
    owner_disabled: bool,
    popup_style: bool,
    tool_or_no_activate: bool,
) -> bool {
    nndesk_session_core::classify_window_relation(nndesk_session_core::WindowRelationFacts {
        class_name,
        has_owner: true,
        owner_disabled,
        popup_style,
        tool_or_no_activate,
        visual_overlay_hint: false,
    }) == nndesk_session_core::WindowRelationRole::VerifiedTransient
}
