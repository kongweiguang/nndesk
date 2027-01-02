/**
 * @file crates/infrastructure/src/platform/mac_pasteboard_promise.m
 * @brief macOS `NSPasteboardItemDataProvider` 延迟虚拟文件承诺与 `changeCount` 自回环防护 Objective-C (ARC) 桥接层。
 *
 * 根因设计：
 * - 针对每个顶层复制项挂载 `NSPasteboardItem`，仅按需承诺 `NSPasteboardTypeFileURL` (`public.file-url`)；
 * - 同时写入 `org.nspasteboard.TransientType` 与 `com.kongweiguang.nndesk.virtual-clipboard-origin` 空标记数据：
 *   前者阻止 Paste / Maccy / Raycast 等第三方剪贴板管理器后台预读触发全量下载，后者供本机轮询零开销识别自回环；
 * - 主线程触发粘贴拉流时在后台队列调用 Rust 兑现回调，并短片泵送 RunLoop 保持 AppKit 响应不转彩球；
 * - 撤回或会话结束时仅当 `NSPasteboard.changeCount == expected_change_count` 才执行 `clearContents`，绝不误清用户新复制内容。
 *
 * @author kongweiguang
 */

#import <AppKit/AppKit.h>
#import <Foundation/Foundation.h>

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

typedef bool (*NNDeskPromiseResolveFn)(
    const void *rust_ctx,
    uint64_t offer_id,
    size_t item_index,
    char *out_utf8_path,
    size_t out_cap);

typedef void (*NNDeskPromiseReleaseCtxFn)(void *rust_ctx);

static NSPasteboardType const kNNDeskTransientType = @"org.nspasteboard.TransientType";
static NSPasteboardType const kNNDeskOriginType = @"com.kongweiguang.nndesk.virtual-clipboard-origin";

@interface NNDeskPasteboardPromiseProvider : NSObject <NSPasteboardItemDataProvider> {
  uint64_t _offerId;
  NSArray<NSPasteboardItem *> *_items;
  void *_rustCtx;
  NNDeskPromiseResolveFn _resolveFn;
  NNDeskPromiseReleaseCtxFn _releaseCtxFn;
  NSLock *_lock;
  BOOL _withdrawn;
}

@property(nonatomic, readonly) NSArray<NSPasteboardItem *> *items;

- (instancetype)initWithOfferId:(uint64_t)offerId
                      itemCount:(size_t)itemCount
                        rustCtx:(void *)rustCtx
                      resolveFn:(NNDeskPromiseResolveFn)resolveFn
                   releaseCtxFn:(NNDeskPromiseReleaseCtxFn)releaseCtxFn;
- (void)withdraw;
@end

@implementation NNDeskPasteboardPromiseProvider

/// 在 `_lock` 下返回挂载至 `NSPasteboard` 的延迟承诺条目快照（撤回后为 `nil`）。
- (NSArray<NSPasteboardItem *> *)items {
  [_lock lock];
  NSArray<NSPasteboardItem *> *snapshot = _items;
  [_lock unlock];
  return snapshot;
}

/// 初始化指定 `offerId` 与顶层条目数量的延迟数据提供者，为每项打上 `TransientType` 与来源标记。
- (instancetype)initWithOfferId:(uint64_t)offerId
                      itemCount:(size_t)itemCount
                        rustCtx:(void *)rustCtx
                      resolveFn:(NNDeskPromiseResolveFn)resolveFn
                   releaseCtxFn:(NNDeskPromiseReleaseCtxFn)releaseCtxFn {
  self = [super init];
  if (self) {
    _offerId = offerId;
    _rustCtx = rustCtx;
    _resolveFn = resolveFn;
    _releaseCtxFn = releaseCtxFn;
    _lock = [[NSLock alloc] init];
    _withdrawn = NO;

    NSMutableArray<NSPasteboardItem *> *arr =
        [NSMutableArray arrayWithCapacity:(NSUInteger)itemCount];
    NSData *emptyMarker = [NSData data];
    for (size_t i = 0; i < itemCount; i++) {
      NSPasteboardItem *item = [[NSPasteboardItem alloc] init];
      [item setDataProvider:self forTypes:@[ NSPasteboardTypeFileURL ]];
      [item setData:emptyMarker forType:kNNDeskTransientType];
      [item setData:emptyMarker forType:kNNDeskOriginType];
      [arr addObject:item];
    }
    _items = [arr copy];
  }
  return self;
}

/// 标记当前提供者已撤回，阻止后续粘贴拉流继续兑现；同时置空 `_items`，
/// 打断 `self -> _items -> NSPasteboardItem -> dataProvider(self)` 强引用环，保证 `-dealloc` 必定执行并释放 Rust `Arc`。
- (void)withdraw {
  [_lock lock];
  _withdrawn = YES;
  _items = nil;
  [_lock unlock];
}

/// 线程安全查询当前承诺批次是否已被撤回。
- (BOOL)isWithdrawn {
  [_lock lock];
  BOOL w = _withdrawn;
  [_lock unlock];
  return w;
}

/// AppKit 在访达粘贴触发时回调兑现第 `idx` 项的 `public.file-url`，后台拉流期间短片驱动主线程 RunLoop 防卡死。
- (void)pasteboard:(nullable NSPasteboard *)pasteboard
                  item:(NSPasteboardItem *)item
    provideDataForType:(NSPasteboardType)type {
  (void)pasteboard;
  if (![type isEqualToString:NSPasteboardTypeFileURL] || _resolveFn == NULL ||
      _rustCtx == NULL) {
    return;
  }
  NSUInteger idx = NSNotFound;
  [_lock lock];
  if (!_withdrawn && _items != nil) {
    idx = [_items indexOfObjectIdenticalTo:item];
  }
  [_lock unlock];
  if (idx == NSNotFound) {
    return;
  }

  __block BOOL finished = NO;
  __block BOOL ok = NO;
  __block NSString *resolvedPath = nil;
  NSLock *doneLock = [[NSLock alloc] init];
  // 后台闭包显式强持有 provider：拉流返回前绝不进入 `-dealloc`，`_rustCtx` 背后的 Rust `Arc` 始终有效，杜绝 UAF。
  NNDeskPasteboardPromiseProvider *strongSelf = self;

  dispatch_async(
      dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
        char pathBuf[4096];
        memset(pathBuf, 0, sizeof(pathBuf));
        BOOL res = strongSelf->_resolveFn(strongSelf->_rustCtx, strongSelf->_offerId,
                                          (size_t)idx, pathBuf, sizeof(pathBuf));
        NSString *str = nil;
        if (res && pathBuf[0] != '\0') {
          str = [NSString stringWithUTF8String:pathBuf];
        }
        [doneLock lock];
        ok = (str != nil);
        resolvedPath = str;
        finished = YES;
        [doneLock unlock];
      });

  while (true) {
    if ([self isWithdrawn]) {
      return;
    }
    [doneLock lock];
    BOOL isDone = finished;
    [doneLock unlock];
    if (isDone) {
      break;
    }
    if ([NSThread isMainThread]) {
      if (![[NSRunLoop currentRunLoop]
              runMode:NSDefaultRunLoopMode
           beforeDate:[NSDate dateWithTimeIntervalSinceNow:0.02]]) {
        [NSThread sleepForTimeInterval:0.015];
      }
    } else {
      [NSThread sleepForTimeInterval:0.015];
    }
  }

  if (ok && resolvedPath != nil && ![self isWithdrawn]) {
    NSURL *fileUrl = [NSURL fileURLWithPath:resolvedPath];
    if (fileUrl != nil && fileUrl.absoluteString != nil) {
      [item setString:fileUrl.absoluteString forType:NSPasteboardTypeFileURL];
    }
  }
}

/// `NSPasteboard` 通知数据提供生命周期结束时的可选回调。
- (void)pasteboardFinishedWithDataProvider:(NSPasteboard *)pasteboard {
  (void)pasteboard;
}

/// ARC 销毁提供者时唯一回调 Rust 侧释放 `Arc<PasteboardPromiseStageCache>` 上下文。
- (void)dealloc {
  if (_releaseCtxFn != NULL && _rustCtx != NULL) {
    void *ctx = _rustCtx;
    _rustCtx = NULL;
    _releaseCtxFn(ctx);
  }
}

@end

/// GUI 交给主线程。无 AppKit 主循环时不能同步派发到主队列，也不能让多个工作线程
/// 同时修改 AppKit 的类型表和所有者表。锁只覆盖本桥的同步操作，不跨主队列等待。
static void nndesk_mac_pb_run_on_main(dispatch_block_t block) {
  if (NSApp == nil) {
    @synchronized([NNDeskPasteboardPromiseProvider class]) {
      @autoreleasepool {
        block();
      }
    }
  } else if ([NSThread isMainThread]) {
    @autoreleasepool {
      block();
    }
  } else {
    dispatch_sync(dispatch_get_main_queue(), ^{
      @autoreleasepool {
        block();
      }
    });
  }
}

/// 仅集成测试进程在会话启动前指定专用粘贴板，按与挂载相同的串行规则访问。
static NSPasteboard *privatePasteboard;

/// 返回当前进程的目标，正常运行时仍使用系统粘贴板。
static NSPasteboard *nndesk_mac_pb_target(void) {
  return privatePasteboard ?: [NSPasteboard generalPasteboard];
}

/// 整个测试进程共用一块临时粘贴板，创建失败由调用端终止测试，不能回退到真实剪贴板。
bool nndesk_mac_pb_use_private_for_tests(void) {
  __block bool installed = false;
  nndesk_mac_pb_run_on_main(^{
    if (privatePasteboard == nil) {
      privatePasteboard = [NSPasteboard pasteboardWithUniqueName];
      if (privatePasteboard != nil) {
        atexit_b(^{
          @autoreleasepool {
            [privatePasteboard releaseGlobally];
          }
        });
      }
    }
    installed = privatePasteboard != nil;
  });
  return installed;
}

/// 挂载一批延迟虚拟文件承诺，返回持有引用的 provider 指针与新 `changeCount`。
void *nndesk_mac_pb_promise_mount(
    uint64_t offer_id,
    size_t top_item_count,
    void *rust_ctx,
    bool (*is_active_fn)(const void *rust_ctx),
    NNDeskPromiseResolveFn resolve_fn,
    NNDeskPromiseReleaseCtxFn release_ctx_fn,
    int64_t *out_change_count) {
  if (top_item_count == 0 || rust_ctx == NULL || is_active_fn == NULL || resolve_fn == NULL) {
    if (release_ctx_fn != NULL && rust_ctx != NULL) {
      release_ctx_fn(rust_ctx);
    }
    return NULL;
  }

  __block void *retainedHandle = NULL;
  __block int64_t newChangeCount = -1;
  nndesk_mac_pb_run_on_main(^{
    // 排队期间可能被另一会话取代。旧请求不能清空已更新的剪贴板。
    if (!is_active_fn(rust_ctx)) {
      if (release_ctx_fn != NULL) release_ctx_fn(rust_ctx);
      return;
    }
    NNDeskPasteboardPromiseProvider *provider =
        [[NNDeskPasteboardPromiseProvider alloc] initWithOfferId:offer_id
                                                       itemCount:top_item_count
                                                         rustCtx:rust_ctx
                                                       resolveFn:resolve_fn
                                                    releaseCtxFn:release_ctx_fn];
    NSPasteboard *pb = nndesk_mac_pb_target();
    [pb clearContents];
    BOOL ok = [pb writeObjects:provider.items];
    if (ok) {
      newChangeCount = (int64_t)[pb changeCount];
      retainedHandle = (__bridge_retained void *)provider;
    } else {
      // 挂载失败同样打断强引用环，确保离开作用域即 `-dealloc` 释放 Rust 上下文。
      [provider withdraw];
    }
  });

  if (out_change_count != NULL) {
    *out_change_count = newChangeCount;
  }
  return retainedHandle;
}

/// 撤回并释放先前挂载的 `NNDeskPasteboardPromiseProvider`；仅当粘贴板仍处于 `expected_change_count` 时清空并返回新 `changeCount`。
int64_t nndesk_mac_pb_promise_withdraw(
    void *provider_handle,
    int64_t expected_change_count) {
  if (provider_handle == NULL) {
    return -1;
  }
  __block int64_t afterClearCount = -1;
  nndesk_mac_pb_run_on_main(^{
    NNDeskPasteboardPromiseProvider *provider =
        (__bridge_transfer NNDeskPasteboardPromiseProvider *)provider_handle;
    [provider withdraw];
    if (expected_change_count >= 0) {
      NSPasteboard *pb = nndesk_mac_pb_target();
      if ((int64_t)[pb changeCount] == expected_change_count) {
        [pb clearContents];
        afterClearCount = (int64_t)[pb changeCount];
      }
    }
  });
  return afterClearCount;
}

/// 读取粘贴板中的本地文件列表（以 `\n` 分隔的 UTF-8 路径）；
/// 若命中 `skip_own_change_count`、来源标记或 `TransientType` 则返回 `0`（绝不提前触发数据提供者）。
size_t nndesk_mac_pb_read_local_file_paths(
    int64_t skip_own_change_count,
    char *out_buf,
    size_t out_cap) {
  if (out_buf == NULL || out_cap == 0) {
    return 0;
  }
  __block size_t written = 0;
  nndesk_mac_pb_run_on_main(^{
    NSPasteboard *pb = nndesk_mac_pb_target();
    int64_t cc = (int64_t)[pb changeCount];
    if (skip_own_change_count >= 0 && cc == skip_own_change_count) {
      return;
    }
    NSPasteboardType marker = [pb availableTypeFromArray:@[
      kNNDeskOriginType,
      kNNDeskTransientType,
      @"org.nspasteboard.ConcealedType",
      @"org.nspasteboard.AutoGeneratedType"
    ]];
    if (marker != nil) {
      return;
    }
    NSDictionary *opts = @{NSPasteboardURLReadingFileURLsOnlyKey : @YES};
    NSArray<NSURL *> *urls =
        [pb readObjectsForClasses:@[ [NSURL class] ] options:opts];
    if (urls == nil || urls.count == 0) {
      return;
    }
    NSMutableString *joined = [NSMutableString string];
    for (NSURL *u in urls) {
      NSString *p = u.path;
      if (p != nil && p.length > 0) {
        if (joined.length > 0) {
          [joined appendString:@"\n"];
        }
        [joined appendString:p];
      }
    }
    const char *utf8 = [joined UTF8String];
    if (utf8 != NULL) {
      size_t len = strlen(utf8);
      if (len + 1 <= out_cap) {
        memcpy(out_buf, utf8, len + 1);
        written = len;
      }
    }
  });
  return written;
}
