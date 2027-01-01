/**
 * @file crates/infrastructure/src/platform/mac_cursor.m
 * @brief macOS 1×1 全透明 `NSCursor` 单例压制与 `arrowCursor` / cursor-rects 恢复 Objective-C (ARC) 桥接层。
 *
 * 设计原因（Issue #98）：
 * - `gpui 0.3.0` 不提供 `CursorStyle::None`，且在每次绘制与鼠标事件分发后重置 cursor-rects 为 `arrowCursor`；
 * - 拖拽会话期间 WindowServer 可能在不改变 `CGDisplayHideCursor` 隐藏深度的前提下重显软件层箭头；
 * - 仅当 Rust 层确认 `CGDisplayHideCursor(0) == 0` 成功后才调用本桥接幂等重申 1×1 全透明 `NSCursor`，
 *   不修改隐藏深度计数、不压栈，避免影响退出/失焦/移上顶栏时的精确配对恢复；
 * - 恢复时先还原 `arrowCursor` 再对可见窗口 `contentView` 调用 `invalidateCursorRectsForView:` 立即交还 GPUI。
 *
 * @author kongweiguang
 */

#import <AppKit/AppKit.h>
#import <Foundation/Foundation.h>

#include <stddef.h>
#include <stdint.h>
#include <string.h>

/// 仅在已启动 AppKit (`NSApp != nil`) 时于主线程执行轻量光标操作；后台线程异步投递避免死锁。
static void nndesk_mac_cursor_run_on_main(dispatch_block_t block) {
  if (NSApp == nil) {
    return;
  }
  if ([NSThread isMainThread]) {
    @autoreleasepool {
      block();
    }
  } else {
    dispatch_async(dispatch_get_main_queue(), ^{
      @autoreleasepool {
        block();
      }
    });
  }
}

/// 在主线程构建并永久缓存 1×1 全透明 RGBA `NSCursor` 单例（零已弃用 `lockFocus` 调用）。
static NSCursor *nndesk_mac_transparent_nscursor(void) {
  static NSCursor *s_transparent_cursor = nil;
  static dispatch_once_t once_token;
  dispatch_once(&once_token, ^{
    // 传入 `NULL` 让 AppKit 自行分配并托管像素缓冲，避免引用栈内存导致返回后悬空指针 UB。
    NSBitmapImageRep *rep =
        [[NSBitmapImageRep alloc] initWithBitmapDataPlanes:NULL
                                                pixelsWide:1
                                                pixelsHigh:1
                                             bitsPerSample:8
                                           samplesPerPixel:4
                                                  hasAlpha:YES
                                                  isPlanar:NO
                                            colorSpaceName:NSCalibratedRGBColorSpace
                                               bytesPerRow:4
                                              bitsPerPixel:32];
    if (rep == nil || rep.bitmapData == NULL) {
      return;
    }
    memset(rep.bitmapData, 0, (size_t)rep.bytesPerRow);
    NSImage *image = [[NSImage alloc] initWithSize:NSMakeSize(1.0, 1.0)];
    [image addRepresentation:rep];
    s_transparent_cursor =
        [[NSCursor alloc] initWithImage:image hotSpot:NSZeroPoint];
  });
  return s_transparent_cursor;
}

/// 幂等设置当前进程光标为 1×1 全透明 `NSCursor`（不压栈、不改动 `CGDisplayHideCursor` 深度计数）。
void nndesk_mac_apply_transparent_nscursor(void) {
  nndesk_mac_cursor_run_on_main(^{
    NSCursor *transparent = nndesk_mac_transparent_nscursor();
    if (transparent != nil) {
      [transparent set];
    }
  });
}

/// 恢复 `arrowCursor` 并刷新可见窗口的 cursor-rects，使 GPUI 原生光标样式（箭头/手型/文本等）立即生效。
void nndesk_mac_restore_arrow_and_invalidate_cursor_rects(void) {
  nndesk_mac_cursor_run_on_main(^{
    [[NSCursor arrowCursor] set];
    NSArray<NSWindow *> *windows = [NSApp windows];
    for (NSWindow *window in windows) {
      if (window.isVisible && window.contentView != nil) {
        [window invalidateCursorRectsForView:window.contentView];
      }
    }
  });
}
