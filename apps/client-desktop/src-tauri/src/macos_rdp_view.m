#import <AppKit/AppKit.h>
#import <CoreVideo/CoreVideo.h>
#import <QuartzCore/QuartzCore.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>

typedef void (*CalabiRelease)(void *);
typedef void (*CalabiTick)(void *, void *);

@interface CalabiRdpView : NSView {
@public
    atomic_bool _framePending;
}
@property(nonatomic) void *context;
@property(nonatomic) CalabiTick tick;
@property(nonatomic) CalabiRelease releaseContext;
@property(nonatomic, strong) NSTimer *timer;
@property(nonatomic) CVDisplayLinkRef displayLink;
@end

static CVReturn display_link_callback(
    CVDisplayLinkRef displayLink,
    const CVTimeStamp *inNow,
    const CVTimeStamp *inOutputTime,
    CVOptionFlags flagsIn,
    CVOptionFlags *flagsOut,
    void *context
) {
    (void)displayLink; (void)inNow; (void)inOutputTime; (void)flagsIn; (void)flagsOut;
    CalabiRdpView *view = (__bridge CalabiRdpView *)context;
    if (!view || atomic_exchange(&view->_framePending, true)) {
        return kCVReturnSuccess;
    }
    __weak CalabiRdpView *weakView = view;
    dispatch_async(dispatch_get_main_queue(), ^{
        CalabiRdpView *strong = weakView;
        if (!strong) return;
        atomic_store(&strong->_framePending, false);
        if (strong.window.isVisible && !strong.window.isMiniaturized) {
            strong.tick(strong.context, (__bridge void *)strong);
        }
    });
    return kCVReturnSuccess;
}

@implementation CalabiRdpView
- (NSView *)hitTest:(NSPoint)point {
    // The web view above this layer owns keyboard, pointer and session controls.
    (void)point;
    return nil;
}

- (void)stopRefresh {
    [[NSNotificationCenter defaultCenter] removeObserver:self name:NSWindowDidChangeScreenNotification object:nil];
    if (_displayLink) {
        CVDisplayLinkStop(_displayLink);
        CVDisplayLinkRelease(_displayLink);
        _displayLink = NULL;
    }
    [self.timer invalidate];
    self.timer = nil;
    atomic_store(&_framePending, false);
}

- (void)syncDisplayLinkScreen {
    if (!_displayLink || !self.window.screen) return;
    NSNumber *screenNumber = self.window.screen.deviceDescription[@"NSScreenNumber"];
    if (screenNumber) {
        CVDisplayLinkSetCurrentCGDisplay(_displayLink, (CGDirectDisplayID)screenNumber.unsignedIntValue);
    }
}

- (void)windowDidChangeScreen:(NSNotification *)note {
    (void)note;
    [self syncDisplayLinkScreen];
}

- (void)viewDidMoveToWindow {
    [super viewDidMoveToWindow];
    [self stopRefresh];
    if (!self.window) return;
    CVDisplayLinkRef link = NULL;
    if (CVDisplayLinkCreateWithActiveCGDisplays(&link) == kCVReturnSuccess && link) {
        _displayLink = link;
        [self syncDisplayLinkScreen];
        if (CVDisplayLinkSetOutputCallback(link, display_link_callback, (__bridge void *)self) == kCVReturnSuccess
            && CVDisplayLinkStart(link) == kCVReturnSuccess) {
            [[NSNotificationCenter defaultCenter] addObserver:self
                selector:@selector(windowDidChangeScreen:)
                name:NSWindowDidChangeScreenNotification
                object:self.window];
            return;
        }
        [self stopRefresh];
    }
    __weak CalabiRdpView *weakView = self;
    self.timer = [NSTimer timerWithTimeInterval:1.0 / 60.0 repeats:YES block:^(NSTimer *timer) {
        (void)timer;
        CalabiRdpView *view = weakView;
        if (view.window.isVisible && !view.window.isMiniaturized) {
            view.tick(view.context, (__bridge void *)view);
        }
    }];
    [NSRunLoop.mainRunLoop addTimer:self.timer forMode:NSRunLoopCommonModes];
}

- (void)dealloc {
    [self stopRefresh];
    if (_releaseContext) _releaseContext(_context);
}
@end

bool calabi_rdp_view_attach(void *webviewPtr, void *context, CalabiTick tick, CalabiRelease release) {
    NSView *webview = (__bridge NSView *)webviewPtr;
    NSView *parent = webview.superview;
    if (!parent) return false;
    CalabiRdpView *view = [[CalabiRdpView alloc] initWithFrame:webview.frame];
    view.context = context;
    view.tick = tick;
    view.releaseContext = release;
    view.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
    view.wantsLayer = YES;
    view.layer.backgroundColor = [NSColor colorWithSRGBRed:8.0/255 green:12.0/255 blue:22.0/255 alpha:1].CGColor;
    view.layer.contentsGravity = kCAGravityResizeAspect;
    [parent addSubview:view positioned:NSWindowBelow relativeTo:webview];
    return true;
}

static void release_pixels(void *context, const void *data, size_t size) {
    (void)data;
    (void)size;
    extern void calabi_rdp_release_pixels(void *);
    calabi_rdp_release_pixels(context);
}

bool calabi_rdp_view_present(void *viewPtr, void *owner, const uint8_t *pixels, uint32_t width, uint32_t height) {
    CalabiRdpView *view = (__bridge CalabiRdpView *)viewPtr;
    CGImageRef image = NULL;
    if (pixels) {
        size_t stride = (size_t)width * 4;
        CGDataProviderRef data = CGDataProviderCreateWithData(owner, pixels, stride * height, release_pixels);
        if (!data) {
            release_pixels(owner, pixels, stride * height);
            return false;
        }
        CGColorSpaceRef color = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
        if (color) {
            image = CGImageCreate(width, height, 8, 32, stride, color,
                                  kCGBitmapByteOrder32Little | kCGImageAlphaNoneSkipFirst,
                                  data, NULL, true, kCGRenderingIntentDefault);
            CGColorSpaceRelease(color);
        }
        CGDataProviderRelease(data);
        if (!image) return false;
    }
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    view.layer.contents = (__bridge id)image;
    [CATransaction commit];
    if (image) CGImageRelease(image);
    return true;
}
