#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#include "rdp_locale.h"
#include "macos_mesh_errors.h"

static NSString *mac_mesh_size(uint64_t n) {
    if (n < 1024) return [NSString stringWithFormat:@"%llu B", (unsigned long long)n];
    if (n < 1048576) return [NSString stringWithFormat:@"%.1f KiB", n / 1024.0];
    if (n < 1073741824) return [NSString stringWithFormat:@"%.1f MiB", n / 1048576.0];
    return [NSString stringWithFormat:@"%.1f GiB", n / 1073741824.0];
}

typedef void (*calabi_paste_cancel_fn)(void);

@interface CalabiMeshReceive : NSObject
@property(copy) NSArray<NSString *> *names;
@property(copy) NSArray<NSNumber *> *sizes;
@property(strong) NSMutableArray<NSNumber *> *received;
@property(strong) NSMutableIndexSet *touched;
@property uint64_t total;
@property NSUInteger currentIndex;
@property BOOL finished;
@property BOOL cancelled;
@property(strong) NSError *failure;
@property(strong) NSPanel *panel;
@property(nonatomic) calabi_paste_cancel_fn onCancel;
- (void)hideProgress;
- (void)cancelReceive:(id)sender;
@end

#include "macos_mesh_progress.h"

@implementation CalabiMeshReceive
- (void)hideProgress {
    [self.panel orderOut:nil];
}
- (void)cancelReceive:(id)sender {
    (void)sender;
    if (self.onCancel) {
        self.onCancel();
    }
}
@end

static CalabiMeshReceive *gPasteBatch = nil;
static CalabiMeshProgressView *gPasteView = nil;

static NSError *paste_failure_error(NSString *code) {
    if (![code isKindOfClass:NSString.class] || !code.length) return nil;
    if ([code isEqualToString:@"timeout"]) return [NSError errorWithDomain:macMeshErrorDomain code:MacMeshReadTimeout userInfo:nil];
    if ([code isEqualToString:@"session"]) return [NSError errorWithDomain:macMeshErrorDomain code:MacMeshSessionEnded userInfo:nil];
    if ([code isEqualToString:@"offer"]) return [NSError errorWithDomain:macMeshErrorDomain code:MacMeshOfferExpired userInfo:nil];
    if ([code isEqualToString:@"source"]) return [NSError errorWithDomain:macMeshErrorDomain code:MacMeshSourceChanged userInfo:nil];
    if ([code isEqualToString:@"target"]) return [NSError errorWithDomain:macMeshErrorDomain code:MacMeshDestinationUnavailable userInfo:nil];
    return [NSError errorWithDomain:macMeshErrorDomain code:MacMeshReadFailed userInfo:nil];
}

static void apply_snapshot(CalabiMeshReceive *batch, NSDictionary *snap) {
    NSArray *names = [snap[@"names"] isKindOfClass:NSArray.class] ? snap[@"names"] : @[];
    NSArray *sizes = [snap[@"sizes"] isKindOfClass:NSArray.class] ? snap[@"sizes"] : @[];
    NSArray *received = [snap[@"received"] isKindOfClass:NSArray.class] ? snap[@"received"] : @[];
    NSArray *touched = [snap[@"touched"] isKindOfClass:NSArray.class] ? snap[@"touched"] : @[];

    batch.names = names;
    batch.sizes = sizes;
    batch.received = [received mutableCopy];
    while (batch.received.count < batch.sizes.count) {
        [batch.received addObject:@0];
    }
    NSMutableIndexSet *set = [NSMutableIndexSet indexSet];
    for (id idx in touched) {
        if ([idx isKindOfClass:NSNumber.class]) {
            [set addIndex:((NSNumber *)idx).unsignedIntegerValue];
        }
    }
    batch.touched = set;
    uint64_t total = 0;
    for (id sz in sizes) {
        if ([sz isKindOfClass:NSNumber.class]) {
            total += ((NSNumber *)sz).unsignedLongLongValue;
        }
    }
    batch.total = total;
    batch.currentIndex = [snap[@"current"] isKindOfClass:NSNumber.class] ? ((NSNumber *)snap[@"current"]).unsignedIntegerValue : 0;
    batch.finished = [snap[@"finished"] isKindOfClass:NSNumber.class] && ((NSNumber *)snap[@"finished"]).boolValue;
    batch.cancelled = [snap[@"cancelled"] isKindOfClass:NSNumber.class] && ((NSNumber *)snap[@"cancelled"]).boolValue;
    batch.failure = paste_failure_error(snap[@"failure"]);
}

static void place_panel(NSPanel *panel, uint32_t display_id) {
    NSScreen *target = nil;
    if (display_id != 0) {
        for (NSScreen *screen in NSScreen.screens) {
            NSNumber *num = screen.deviceDescription[@"NSScreenNumber"];
            if (num && num.unsignedIntValue == display_id) {
                target = screen;
                break;
            }
        }
    }
    if (!target) target = NSScreen.mainScreen ?: NSScreen.screens.firstObject;
    if (!target) return;
    NSRect area = target.visibleFrame;
    NSSize size = panel.frame.size;
    CGFloat x = MAX(NSMinX(area), NSMaxX(area) - size.width - 80);
    CGFloat y = MAX(NSMinY(area), MIN(NSMinY(area) + 24, NSMaxY(area) - size.height));
    [panel setFrameOrigin:NSMakePoint(x, y)];
}

static void ensure_panel_on_main(void) {
    if (!gPasteBatch) {
        gPasteBatch = [CalabiMeshReceive new];
    }
    if (!gPasteView) {
        gPasteView = [[CalabiMeshProgressView alloc] initWithFrame:NSMakeRect(0, 0, 420, 310 * 0.875)];
        gPasteView.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
        gPasteView.batch = gPasteBatch;
        gPasteView.drawnLocale = RdpLocaleInvalid;
    }
    if (!gPasteBatch.panel) {
        NSPanel *p = [[NSPanel alloc] initWithContentRect:gPasteView.frame
                                                styleMask:NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel
                                                  backing:NSBackingStoreBuffered
                                                    defer:NO];
        p.releasedWhenClosed = NO;
        p.level = NSFloatingWindowLevel;
        p.hidesOnDeactivate = NO;
        p.hasShadow = YES;
        p.movableByWindowBackground = YES;
        p.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces | NSWindowCollectionBehaviorFullScreenAuxiliary;
        p.contentView = gPasteView;
        gPasteBatch.panel = p;
    }
}

void calabi_macos_paste_progress_show(uint32_t display_id, const char *json_utf8, calabi_paste_cancel_fn on_cancel) {
    if (!json_utf8) return;
    NSData *data = [NSData dataWithBytes:json_utf8 length:strlen(json_utf8)];
    dispatch_async(dispatch_get_main_queue(), ^{
        id obj = [NSJSONSerialization JSONObjectWithData:data options:0 error:NULL];
        if (![obj isKindOfClass:NSDictionary.class]) return;
        ensure_panel_on_main();
        gPasteBatch.onCancel = on_cancel;
        apply_snapshot(gPasteBatch, (NSDictionary *)obj);
        gPasteView.expanded = NO;
        gPasteView.page = 0;
        gPasteView.drawnLocale = RdpLocaleInvalid;
        [gPasteBatch.panel setContentSize:NSMakeSize(420, 310 * 0.875)];
        place_panel(gPasteBatch.panel, display_id);
        gPasteView.needsDisplay = YES;
        [gPasteBatch.panel orderFrontRegardless];
    });
}

void calabi_macos_paste_progress_update(const char *json_utf8) {
    if (!json_utf8) return;
    NSData *data = [NSData dataWithBytes:json_utf8 length:strlen(json_utf8)];
    dispatch_async(dispatch_get_main_queue(), ^{
        if (!gPasteBatch || !gPasteView) return;
        id obj = [NSJSONSerialization JSONObjectWithData:data options:0 error:NULL];
        if (![obj isKindOfClass:NSDictionary.class]) return;
        apply_snapshot(gPasteBatch, (NSDictionary *)obj);
        gPasteView.needsDisplay = YES;
    });
}

void calabi_macos_paste_progress_hide(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        [gPasteBatch.panel orderOut:nil];
    });
}
