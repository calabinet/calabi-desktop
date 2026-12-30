#import <AppKit/AppKit.h>
#import <objc/runtime.h>

static char kCalabiMinimizeHelperKey;

/// Coordinates macOS full-screen minimize and restore-to-full-screen using native AppKit
/// notifications (`NSWindowDidExitFullScreenNotification` and `NSWindowDidDeminiaturizeNotification`),
/// avoiding polling races and missed Tauri window events.
@interface CalabiFullscreenMinimizeHelper : NSObject
@property (nonatomic, weak) NSWindow *window;
@property (nonatomic) BOOL pendingMinimize;
@property (nonatomic) BOOL refullscreenOnRestore;
@end

@implementation CalabiFullscreenMinimizeHelper

- (instancetype)initWithWindow:(NSWindow *)window {
    self = [super init];
    if (self) {
        _window = window;
        NSNotificationCenter *nc = [NSNotificationCenter defaultCenter];
        [nc addObserver:self selector:@selector(didExitFullScreen:)
                   name:NSWindowDidExitFullScreenNotification object:window];
        [nc addObserver:self selector:@selector(didDeminiaturize:)
                   name:NSWindowDidDeminiaturizeNotification object:window];
        [nc addObserver:self selector:@selector(willClose:)
                   name:NSWindowWillCloseNotification object:window];
    }
    return self;
}

- (void)dealloc {
    [[NSNotificationCenter defaultCenter] removeObserver:self];
}

- (void)didExitFullScreen:(NSNotification *)note {
    (void)note;
    if (!self.pendingMinimize) return;
    self.pendingMinimize = NO;
    NSWindow *w = self.window;
    if (!w) return;
    self.refullscreenOnRestore = YES;
    [w miniaturize:nil];
}

- (void)didDeminiaturize:(NSNotification *)note {
    (void)note;
    if (!self.refullscreenOnRestore) return;
    self.refullscreenOnRestore = NO;
    NSWindow *w = self.window;
    if (!w) return;
    if (!(w.styleMask & NSWindowStyleMaskFullScreen)) {
        [w toggleFullScreen:nil];
    }
}

- (void)willClose:(NSNotification *)note {
    (void)note;
    self.pendingMinimize = NO;
    self.refullscreenOnRestore = NO;
    [[NSNotificationCenter defaultCenter] removeObserver:self];
}

@end

static CalabiFullscreenMinimizeHelper *calabi_minimize_helper(NSWindow *window) {
    CalabiFullscreenMinimizeHelper *helper = objc_getAssociatedObject(window, &kCalabiMinimizeHelperKey);
    if (!helper) {
        helper = [[CalabiFullscreenMinimizeHelper alloc] initWithWindow:window];
        objc_setAssociatedObject(window, &kCalabiMinimizeHelperKey, helper, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
    }
    return helper;
}

/// Must be called on the main thread with a valid `NSWindow *`.
void calabi_macos_minimize_window(void *nsWindowPtr) {
    if (!nsWindowPtr) return;
    NSWindow *window = (__bridge NSWindow *)nsWindowPtr;
    CalabiFullscreenMinimizeHelper *helper = calabi_minimize_helper(window);
    if ((window.styleMask & NSWindowStyleMaskFullScreen) != 0) {
        helper.refullscreenOnRestore = NO;
        helper.pendingMinimize = YES;
        [window toggleFullScreen:nil];
    } else {
        helper.pendingMinimize = NO;
        helper.refullscreenOnRestore = NO;
        [window miniaturize:nil];
    }
}

/// True while the window is temporarily non-fullscreen solely for the minimize/restore
/// transition, so RDP viewport sync does not send a transient non-fullscreen size to Windows.
BOOL calabi_macos_minimize_in_transition(void *nsWindowPtr) {
    if (!nsWindowPtr) return NO;
    NSWindow *window = (__bridge NSWindow *)nsWindowPtr;
    CalabiFullscreenMinimizeHelper *helper = objc_getAssociatedObject(window, &kCalabiMinimizeHelperKey);
    return helper && (helper.pendingMinimize || helper.refullscreenOnRestore);
}

/// Shows, deminiaturizes, and activates the remote workspace window on macOS, optionally entering
/// native full screen on the next main-loop turn after AppKit finishes ordering the window front.
/// Must be called on the main thread with a valid `NSWindow *`.
void calabi_macos_show_workspace(void *nsWindowPtr, BOOL enterFullscreen) {
    if (!nsWindowPtr) return;
    NSWindow *window = (__bridge NSWindow *)nsWindowPtr;
    [NSApp activateIgnoringOtherApps:YES];
    if (window.isMiniaturized) {
        [window deminiaturize:nil];
    }
    [window makeKeyAndOrderFront:nil];
    if (enterFullscreen && (window.styleMask & NSWindowStyleMaskFullScreen) == 0) {
        dispatch_async(dispatch_get_main_queue(), ^{
            if (window.isVisible && (window.styleMask & NSWindowStyleMaskFullScreen) == 0) {
                [window toggleFullScreen:nil];
            }
        });
    }
}

static NSPasteboardType const kCalabiMeshFileOfferType = @"net.calabi.mesh-file-offer";

// Return a stable pasteboard revision only for content eligible for automatic export.
int64_t calabi_macos_shareable_revision(void) {
    @autoreleasepool {
        NSPasteboard *pb = [NSPasteboard generalPasteboard];
        if (!pb) return -1;
        NSInteger revision = pb.changeCount;
        NSArray *markers = @[@"org.nspasteboard.ConcealedType", @"org.nspasteboard.TransientType",
                             @"org.nspasteboard.AutoGeneratedType", @"com.agilebits.onepassword",
                             @"de.petermaurer.TransientPasteboardType", kCalabiMeshFileOfferType];
        if ([pb availableTypeFromArray:markers]) return -1;
        for (NSPasteboardItem *item in pb.pasteboardItems) {
            if ([item availableTypeFromArray:markers]) return -1;
        }
        return revision == pb.changeCount ? revision : -1;
    }
}

/// Enumerates local file URLs currently on the macOS general pasteboard.
/// Skips pasteboards that carry our own remote-file offer marker so remote-copied
/// files are not bounced back to the remote Mac.
void calabi_macos_clipboard_files(size_t limit, void *ctx, void (*cb)(void *ctx, const char *path)) {
    if (!cb || limit == 0) return;
    @autoreleasepool {
        NSPasteboard *pb = [NSPasteboard generalPasteboard];
        if (!pb) return;
        NSString *remoteOffer = [pb stringForType:kCalabiMeshFileOfferType];
        if (remoteOffer.length > 0) return;
        NSArray *urls = [pb readObjectsForClasses:@[NSURL.class]
                                          options:@{NSPasteboardURLReadingFileURLsOnlyKey: @YES}];
        if (!urls || urls.count == 0) return;
        size_t emitted = 0;
        for (id item in urls) {
            if (emitted >= limit) break;
            if (![item isKindOfClass:NSURL.class]) continue;
            NSURL *url = (NSURL *)item;
            if (!url.isFileURL) continue;
            NSString *path = url.path;
            if (!path.length) continue;
            const char *rep = path.fileSystemRepresentation;
            if (!rep || !rep[0]) continue;
            cb(ctx, rep);
            emitted++;
        }
    }
}

/// Marks the macOS general pasteboard with our remote-file offer id so Finder's
/// CalabiRemoteFiles extension shows "Paste Files". Returns the resulting changeCount.
int64_t calabi_macos_pasteboard_mark_offer(const char *offerUtf8) {
    if (!offerUtf8 || !offerUtf8[0]) return -1;
    @autoreleasepool {
        NSString *offer = [NSString stringWithUTF8String:offerUtf8];
        if (!offer.length) return -1;
        NSPasteboard *pb = [NSPasteboard generalPasteboard];
        if (!pb) return -1;
        [pb clearContents];
        [pb declareTypes:@[kCalabiMeshFileOfferType] owner:nil];
        [pb setString:offer forType:kCalabiMeshFileOfferType];
        return (int64_t)[pb changeCount];
    }
}

/// Clears the macOS general pasteboard only if it still holds the exact changeCount
/// created by our remote-file offer, avoiding clobbering anything the user copied later.
void calabi_macos_pasteboard_clear_offer(int64_t expectedChangeCount) {
    if (expectedChangeCount < 0) return;
    @autoreleasepool {
        NSPasteboard *pb = [NSPasteboard generalPasteboard];
        if (!pb) return;
        if ((int64_t)[pb changeCount] == expectedChangeCount) {
            [pb clearContents];
        }
    }
}

/// Keeps the window's content at width:height while it is resized; zeros free it. Main thread only.
void calabi_macos_set_aspect(void *nsWindowPtr, double width, double height) {
    if (!nsWindowPtr) return;
    NSWindow *window = (__bridge NSWindow *)nsWindowPtr;
    if (width > 0 && height > 0) {
        window.contentAspectRatio = NSMakeSize(width, height);
    } else {
        // Setting the increments is how AppKit drops an aspect ratio.
        window.contentResizeIncrements = NSMakeSize(1, 1);
    }
}
