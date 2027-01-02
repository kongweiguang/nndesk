//! Windows 登录用户令牌查询、提升类型验证、`TokenUIAccess` 清除与交互上下文解析。
//!
//! 设计约束：
//! - 拆分管理员提升令牌（`Full`）必须存在同用户同会话的受限关联令牌；
//! - 清除继承的 `TokenUIAccess` 写入或回读任一失败均 fail-closed 拒绝启动。
//!
//! @author kongweiguang

use super::super::*;
use super::build_environment_block;
use windows::Win32::{
    Foundation::{HANDLE, HLOCAL, LocalFree},
    Security::{
        Authorization::ConvertSidToStringSidW, DuplicateTokenEx, GetTokenInformation,
        SecurityIdentification, SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY,
        TOKEN_DUPLICATE, TOKEN_ELEVATION_TYPE, TOKEN_QUERY, TOKEN_USER, TokenElevationType,
        TokenLinkedToken, TokenPrimary, TokenSessionId, TokenUIAccess, TokenUser,
    },
    System::{
        RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId, WTSQueryUserToken},
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};
use windows::core::PWSTR;

/// 清除继承的 `TokenUIAccess` 并回读确认。
///
/// 设计理由：`TokenUIAccess` 会赋予用户应用跨 UIPI 自动化注入权限，属于敏感令牌属性；
/// 写入或回读任一环节失败都必须 fail-closed，绝不能在“无法证明 UIAccess 已关闭”的情况下继续启动。
fn disable_token_ui_access(token: HANDLE) -> Result<(), UserLaunchError> {
    let disabled = 0u32;
    // SAFETY: 对主令牌写入 4 字节 `TokenUIAccess=0`。
    unsafe {
        SetTokenInformation(
            token,
            TokenUIAccess,
            (&disabled as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    }
    .map_err(|err| {
        UserLaunchError::new(
            UserLaunchErrorKind::UserTokenUnavailable,
            format!("清除交互用户令牌 TokenUIAccess 失败：{err}"),
        )
    })?;
    let mut current = u32::MAX;
    let mut returned = 0u32;
    // SAFETY: 回读 4 字节 `TokenUIAccess` 到有效输出缓冲区。
    unsafe {
        GetTokenInformation(
            token,
            TokenUIAccess,
            Some((&mut current as *mut u32).cast()),
            std::mem::size_of::<u32>() as u32,
            &mut returned,
        )
    }
    .map_err(|err| {
        UserLaunchError::new(
            UserLaunchErrorKind::UserTokenUnavailable,
            format!("回读交互用户令牌 TokenUIAccess 失败：{err}"),
        )
    })?;
    if current != 0 {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::UserTokenUnavailable,
            "交互用户令牌仍携带 TokenUIAccess，拒绝以可跨 UIPI 注入的身份启动应用",
        ));
    }
    Ok(())
}

pub(in crate::platform::service_ipc::win_user_process) fn token_sid_string(
    token: HANDLE,
) -> Option<String> {
    let mut needed = 0u32;
    // SAFETY: 首次空缓冲查询 `TokenUser` 所需字节数，失败信息可忽略后统一按 needed 判断。
    let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
    if needed == 0 || needed > 4096 {
        return None;
    }
    let words = (needed as usize).div_ceil(std::mem::size_of::<usize>());
    let mut buf = vec![0usize; words];
    // SAFETY: `buf` 按指针对齐且容量不小于 `needed` 字节。
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
    }
    .ok()?;
    // SAFETY: `GetTokenInformation(TokenUser)` 成功后缓冲区起始为有效 `TOKEN_USER`。
    let token_user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    let mut sid_wide = PWSTR::null();
    // SAFETY: `token_user.User.Sid` 为 API 返回的有效 SID，转换字符串由 `LocalFree` 释放。
    unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut sid_wide) }.ok()?;
    let result = unsafe { sid_wide.to_string() }.ok();
    if !sid_wide.0.is_null() {
        // SAFETY: 释放 `ConvertSidToStringSidW` 分配的本地内存。
        unsafe {
            let _ = LocalFree(Some(HLOCAL(sid_wide.0.cast())));
        }
    }
    result
}

pub(super) fn token_session_id(token: HANDLE) -> Option<u32> {
    let mut sid = 0u32;
    let mut returned = 0u32;
    // SAFETY: `sid` 为 4 字节 DWORD，输出长度固定。
    unsafe {
        GetTokenInformation(
            token,
            TokenSessionId,
            Some((&mut sid as *mut u32).cast()),
            std::mem::size_of::<u32>() as u32,
            &mut returned,
        )
    }
    .ok()?;
    Some(sid)
}

pub(super) fn token_elevation_type(token: HANDLE) -> UserElevationType {
    let mut raw = TOKEN_ELEVATION_TYPE(0);
    let mut returned = 0u32;
    // SAFETY: `raw` 为 4 字节提升类型输出缓冲。
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevationType,
            Some((&mut raw as *mut TOKEN_ELEVATION_TYPE).cast()),
            std::mem::size_of::<TOKEN_ELEVATION_TYPE>() as u32,
            &mut returned,
        )
    };
    if ok.is_err() {
        return UserElevationType::Unknown;
    }
    if raw == windows::Win32::Security::TokenElevationTypeFull {
        UserElevationType::Full
    } else if raw == windows::Win32::Security::TokenElevationTypeLimited {
        UserElevationType::Limited
    } else if raw == windows::Win32::Security::TokenElevationTypeDefault {
        UserElevationType::Default
    } else {
        UserElevationType::Unknown
    }
}

fn token_linked_token(token: HANDLE) -> Option<OwnedRawHandle> {
    let mut out = HANDLE::default();
    let mut returned = 0u32;
    // SAFETY: `TokenLinkedToken` 输出单个 HANDLE，成功后由 `OwnedRawHandle` 托管关闭。
    unsafe {
        GetTokenInformation(
            token,
            TokenLinkedToken,
            Some((&mut out as *mut HANDLE).cast()),
            std::mem::size_of::<HANDLE>() as u32,
            &mut returned,
        )
    }
    .ok()?;
    (!out.is_invalid()).then_some(OwnedRawHandle(out))
}

pub(super) fn current_process_token() -> Result<OwnedRawHandle, UserLaunchError> {
    let mut raw = HANDLE::default();
    // SAFETY: 打开当前进程查询令牌，成功后由 `OwnedRawHandle` 关闭。
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY,
            &mut raw,
        )
    }
    .map_err(|err| {
        UserLaunchError::new(
            UserLaunchErrorKind::UserTokenUnavailable,
            format!("打开当前进程令牌失败：{err}"),
        )
    })?;
    Ok(OwnedRawHandle(raw))
}

pub(super) fn current_process_session_id() -> Option<u32> {
    let mut session_id = 0u32;
    // SAFETY: 查询当前进程绑定会话 ID 为只读 API。
    unsafe { ProcessIdToSessionId(std::process::id(), &mut session_id) }.ok()?;
    Some(session_id)
}

fn active_console_session() -> Result<u32, UserLaunchError> {
    // SAFETY: `WTSGetActiveConsoleSessionId` 无参数只读查询。
    let id = unsafe { WTSGetActiveConsoleSessionId() };
    if id == u32::MAX {
        Err(UserLaunchError::new(
            UserLaunchErrorKind::NoInteractiveUser,
            "当前没有活动 Windows 控制台会话",
        ))
    } else {
        Ok(id)
    }
}

fn query_wts_user_token(session_id: u32) -> Result<OwnedRawHandle, UserLaunchError> {
    let mut raw = HANDLE::default();
    // SAFETY: 仅向 WTS 查询指定会话的登录用户令牌，成功后由 RAII 关闭。
    unsafe { WTSQueryUserToken(session_id, &mut raw) }.map_err(|err| {
        UserLaunchError::new(
            UserLaunchErrorKind::NoInteractiveUser,
            format!("会话 {session_id} 无已登录交互用户令牌：{err}"),
        )
    })?;
    if raw.is_invalid() {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::UserTokenUnavailable,
            format!("会话 {session_id} 返回空用户令牌"),
        ));
    }
    Ok(OwnedRawHandle(raw))
}

/// `CreateProcessAsUserW` / `CreateProcessWithTokenW` 所需的最小令牌访问权限：
/// 复制主令牌、指定会话主令牌、回读校验，并允许清除 `TokenUIAccess`（需要 `TOKEN_ADJUST_DEFAULT`）。
///
/// 设计取舍：不再申请 `TOKEN_ALL_ACCESS`。普通用户非 SYSTEM 启动路径上多余的高权限申请
/// 会被受限令牌 DACL 或加固桌面拒绝，反而在离 `CreateProcessW` 最近的一步失败。
fn primary_token_access() -> windows::Win32::Security::TOKEN_ACCESS_MASK {
    TOKEN_ASSIGN_PRIMARY | TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ADJUST_DEFAULT
}

fn duplicate_primary_token(token: HANDLE) -> Result<OwnedRawHandle, UserLaunchError> {
    let mut raw = HANDLE::default();
    // SAFETY: 复制用户令牌为主令牌，供 `CreateProcessAsUserW` 使用。
    unsafe {
        DuplicateTokenEx(
            token,
            primary_token_access(),
            None,
            SecurityIdentification,
            TokenPrimary,
            &mut raw,
        )
    }
    .map_err(|err| {
        UserLaunchError::new(
            UserLaunchErrorKind::UserTokenUnavailable,
            format!("复制交互用户主令牌失败：{err}"),
        )
    })?;
    let guard = OwnedRawHandle(raw);
    // 显式清除继承的 `TokenUIAccess` 并回读确认，确保用户应用不具备跨 UIPI 自动化注入权限。
    disable_token_ui_access(guard.raw())?;
    Ok(guard)
}

pub(in crate::platform::service_ipc::win_user_process) fn resolve_context(
    session_id: Option<u32>,
    expected_user_sid: Option<&str>,
) -> Result<InteractiveUserContext, UserLaunchError> {
    let desired_session = session_id;
    let own_token = current_process_token()?;
    let own_sid = token_sid_string(own_token.raw()).ok_or_else(|| {
        UserLaunchError::new(
            UserLaunchErrorKind::UserTokenUnavailable,
            "无法读取当前进程令牌用户 SID",
        )
    })?;
    let own_session = token_session_id(own_token.raw())
        .or_else(current_process_session_id)
        .ok_or_else(|| {
            UserLaunchError::new(
                UserLaunchErrorKind::UserTokenUnavailable,
                "无法读取当前进程令牌会话 ID，身份一致性不可验证",
            )
        })?;

    // 普通桌面用户进程无需 `SE_TCB_NAME`；直接复用当前普通用户上下文派生，避免 `WTSQueryUserToken` 权限失败。
    if is_interactive_user_sid(&own_sid)
        && desired_session.is_none_or(|target| target == own_session)
    {
        let elevation = token_elevation_type(own_token.raw());
        let primary_token = select_and_duplicate_service_token(
            own_token.raw(),
            &own_sid,
            own_session,
            elevation,
            expected_user_sid,
        )?;
        let (environment_block, environment) = build_environment_block(primary_token.raw())?;
        return Ok(InteractiveUserContext {
            primary_token,
            user_sid: own_sid,
            session_id: own_session,
            environment,
            environment_block,
        });
    }

    // 服务/SYSTEM 分支：解析并确认活动控制台会话与解锁态，再取得该会话真实登录用户令牌。
    let target_session = match desired_session {
        Some(id) => id,
        None => active_console_session()?,
    };
    if let Some(active) = active_console_session().ok()
        && let Some(desired) = desired_session
        && active != desired
    {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::SessionChanged,
            format!("目标会话 {desired} 与当前活动控制台会话 {active} 不一致"),
        ));
    }
    ensure_session_unlocked_for_launch(query_session_lock_state(target_session))?;

    let user_token = query_wts_user_token(target_session)?;
    let token_sid = token_sid_string(user_token.raw()).ok_or_else(|| {
        UserLaunchError::new(
            UserLaunchErrorKind::UserTokenUnavailable,
            format!("会话 {target_session} 的用户令牌缺少有效 SID"),
        )
    })?;
    // 令牌会话 ID 必须可读：默认成目标会话会把“无法验证”伪装成“身份一致”。
    let token_session = token_session_id(user_token.raw()).ok_or_else(|| {
        UserLaunchError::new(
            UserLaunchErrorKind::UserTokenUnavailable,
            format!("无法读取会话 {target_session} 用户令牌的会话 ID，身份一致性不可验证"),
        )
    })?;
    if token_session != target_session {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::IdentityMismatch,
            format!("用户令牌会话 {token_session} 与目标会话 {target_session} 不一致"),
        ));
    }
    let elevation = token_elevation_type(user_token.raw());
    let primary_token = select_and_duplicate_service_token(
        user_token.raw(),
        &token_sid,
        target_session,
        elevation,
        expected_user_sid,
    )?;
    // 复核会话状态与活动会话身份，防止在解析与创建之间发生锁屏或会话切换。
    ensure_session_unlocked_for_launch(query_session_lock_state(target_session))?;
    if let Ok(active) = active_console_session()
        && desired_session.is_none()
        && active != target_session
    {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::SessionChanged,
            format!("活动控制台会话已从 {target_session} 切换为 {active}"),
        ));
    }
    let (environment_block, environment) = build_environment_block(primary_token.raw())?;
    Ok(InteractiveUserContext {
        primary_token,
        user_sid: token_sid,
        session_id: target_session,
        environment,
        environment_block,
    })
}

fn select_and_duplicate_service_token(
    token: HANDLE,
    token_sid: &str,
    session_id: u32,
    elevation: UserElevationType,
    expected_sid: Option<&str>,
) -> Result<OwnedRawHandle, UserLaunchError> {
    let linked = token_linked_token(token);
    let linked_sid = linked
        .as_ref()
        .and_then(|handle| token_sid_string(handle.raw()));
    let linked_session = linked
        .as_ref()
        .and_then(|handle| token_session_id(handle.raw()));
    let choice = choose_interactive_user_token(
        elevation,
        token_sid,
        linked_sid.as_deref(),
        linked_session,
        session_id,
        expected_sid,
    )?;
    match choice {
        InteractiveTokenChoice::UseDirect => duplicate_primary_token(token),
        InteractiveTokenChoice::UseLinkedLimited => {
            let linked = linked.ok_or_else(|| {
                UserLaunchError::new(
                    UserLaunchErrorKind::ElevationRequired,
                    "提升令牌缺少同用户同会话的受限关联令牌",
                )
            })?;
            duplicate_primary_token(linked.raw())
        }
    }
}
