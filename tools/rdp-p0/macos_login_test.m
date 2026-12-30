// Offscreen AppKit forms only: no credential store, network or remote session.
#import <AppKit/AppKit.h>
#include <assert.h>
#include <stdio.h>
#include "macos_login.h"

int main(void) {
    @autoreleasepool {
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyProhibited];
        unsetenv("CALABI_UI_LOCALE_FILE");
        for (int ssh = 0; ssh < 2; ++ssh) for (int locale = 0; locale < RdpLocaleCount; ++locale) {
            @autoreleasepool {
                setenv("CALABI_UI_LOCALE", rdp_locale_codes[locale], 1);
                LoginForm *form = [[LoginForm alloc] initWithName:@"fixture-device" host:@"127.0.0.1" ssh:ssh];
                assert(form.panel && !form.panel.visible && !form.panel.opaque);
                assert([form.panel.appearance.name isEqualToString:NSAppearanceNameAqua]);
                assert([form.account.accessibilityLabel isEqualToString:RDP_NS(Account)]);
                assert([form.password.accessibilityLabel isEqualToString:RDP_NS(Password)]);
                assert(NSMinX(form.account.frame) == NSMinX(form.password.frame));
                assert(NSMaxY(form.account.frame) < NSMinY(form.password.frame));
                // Only the SSH login shows a port; remote login connects to the port it is given.
                assert((form.port.superview != nil) == (ssh != 0));
                if (ssh) {
                    assert([form.port.accessibilityLabel isEqualToString:RDP_NS(Port)]);
                    assert(NSMinX(form.account.frame) == NSMinX(form.port.frame));
                    assert(NSMaxX(form.account.frame) == NSMaxX(form.port.frame));
                    assert(NSMaxY(form.password.frame) < NSMinY(form.port.frame));
                }
                assert(form.modeButton == nil);
                assert(!form.hint.stringValue.length && form.hint.hidden);
                assert((form.files == nil) == (ssh != 0));
                assert((form.audio == nil) == (ssh != 0));
                if (form.files) {
                    assert(form.files.state == NSControlStateValueOn);
                    assert(form.audio.state == NSControlStateValueOff);
                    assert([form.audio.title isEqualToString:RDP_NS(PlayRemoteAudio)]);
                    assert(NSMinY(form.audio.frame) > NSMaxY(form.files.frame));
                    assert(NSMinY(form.remember.frame) > NSMaxY(form.audio.frame));
                }
                for (NSView *view in form.panel.contentView.subviews) {
                    if (![view isKindOfClass:NSTextField.class] || view == form.hint) continue;
                    NSTextField *label = (NSTextField *)view;
                    if (label.editable || NSMinY(label.frame) < 120) continue;
                    assert(NSMaxX(label.frame) < NSMinX(form.account.frame));
                }
                NSDictionary *font = @{NSFontAttributeName:form.connectButton.font};
                assert([RDP_NS(Connecting) sizeWithAttributes:font].width < NSWidth(form.connectButton.frame));
                assert(NSMaxX(form.cancelButton.frame) < NSMinX(form.connectButton.frame));
                assert(NSMaxY(form.connectButton.frame) < NSHeight(form.panel.contentView.bounds));
                CGFloat top = NSMaxY(form.panel.frame), height = NSHeight(form.panel.frame);
                [form setStatus:RDP_NS(VerifyFailed)];
                assert(!form.hint.hidden && NSHeight(form.panel.frame) > height);
                assert(fabs(NSMaxY(form.panel.frame)-top) < 0.01);
                assert(NSMinY(form.remember.frame) > NSMaxY(form.hint.frame));
                [form setStatus:@""];
                assert(NSHeight(form.panel.frame) == height);
                [form applyPortHint:@"65536"];
                assert([form.port.stringValue intValue] == (ssh ? 22 : PROBE_RDP_DEFAULT_PORT));
                form.port.stringValue = @"0";
                assert([form validatedPort] == 0 && !form.hint.hidden);
                form.account.stringValue = @"fixture-user";
                form.password.stringValue = @"fixture-password";
                form.port.stringValue = @"3391";
                __block unsigned submitted = 0;
                form.submit = ^(unsigned port) { submitted = port; };
                [form connect:nil];
                assert(submitted == 3391 && form.connecting);
                assert(!form.account.enabled && !form.password.enabled && !form.port.enabled);
                [form failed:RDP_NS(LoginFailed)];
                assert(!form.connecting && form.account.enabled && form.password.enabled && form.port.enabled);
                assert([form.account.stringValue isEqualToString:@"fixture-user"]);
                __block BOOL dismissed = NO;
                form.dismiss = ^{ dismissed = YES; };
                [form cancel:nil]; assert(dismissed);
                [form close];
            }
        }
        // Remote login to a Windows computer that takes both ways in.
        for (int locale = 0; locale < RdpLocaleCount; ++locale) @autoreleasepool {
            setenv("CALABI_UI_LOCALE", rdp_locale_codes[locale], 1);
            LoginForm *form = [[LoginForm alloc] initWithName:@"fixture-device" host:@"127.0.0.1" ssh:NO];
            [form offerNative:NO];
            assert([form.connectButton.title isEqualToString:RDP_NS(OfficeConnect)]);
            assert([form.modeHint.stringValue isEqualToString:RDP_NS(OfficeNote)]);
            NSDictionary *font = @{NSFontAttributeName:form.connectButton.font};
            assert([RDP_NS(OfficeConnect) sizeWithAttributes:font].width < NSWidth(form.connectButton.frame));
            assert([RDP_NS(FrameConnect) sizeWithAttributes:font].width < NSWidth(form.connectButton.frame));
            assert(NSMaxX(form.cancelButton.frame) < NSMinX(form.connectButton.frame));
            assert(NSMaxX(form.connectButton.frame) < NSMinX(form.modeButton.frame));
            assert(NSMinY(form.modeHint.frame) > NSMaxY(form.remember.frame) - 1);
            assert(NSMinY(form.connectButton.frame) >= NSMaxY(form.modeHint.frame));
            assert(NSMaxY(form.modeButton.frame) < NSHeight(form.panel.contentView.bounds));
            NSMenuItem *pick = [[NSMenuItem alloc] init];
            pick.tag = 1;
            [form pickMode:pick];
            assert(form.nativeMode && [form.connectButton.title isEqualToString:RDP_NS(FrameConnect)]);
            assert([form.modeHint.stringValue isEqualToString:RDP_NS(FrameNote)]);
            form.handedOff = YES;
            [form failed:RDP_NS(LoginFailed)];
            assert(!form.modeButton.enabled && [form.connectButton.title isEqualToString:RDP_NS(FrameConnect)]);
            form.handedOff = NO;
            [form failed:RDP_NS(FrameBusy)];
            assert(form.modeButton.enabled && [form.hint.stringValue isEqualToString:RDP_NS(FrameBusy)]);
            form.audio.state = NSControlStateValueOn; [form soundChanged:nil];
            assert([form.hint.stringValue isEqualToString:RDP_NS(SoundMovesHere)]);
            form.audio.state = NSControlStateValueOff; [form soundChanged:nil];
            assert(form.hint.hidden);
            [form close];
        }
        // Remote login to a Mac: account and password only, the port is the agent's fixed one.
        for (int locale = 0; locale < RdpLocaleCount; ++locale) @autoreleasepool {
            setenv("CALABI_UI_LOCALE", rdp_locale_codes[locale], 1);
            LoginForm *form = [[LoginForm alloc] initWithName:@"fixture-mac" host:@"127.0.0.1" ssh:YES mac:YES];
            LoginForm *ssh = [[LoginForm alloc] initWithName:@"fixture-ssh" host:@"127.0.0.1" ssh:YES];
            assert(form.mac && !ssh.mac);
            assert(!form.port.superview && form.account.superview && form.password.superview);
            assert([form.port.stringValue intValue] == 17403);
            // No port row (40 points less), two rows for file copy + sound (48 more).
            assert(NSHeight(form.panel.frame) == NSHeight(ssh.panel.frame) + 8);
            assert(form.files.superview && ssh.files == nil && ssh.audio == nil && form.audio.superview);
            assert(form.files.state == NSControlStateValueOn);
            assert([form.files.title isEqualToString:RDP_NS(AllowFiles)]);
            assert(form.audio.state == NSControlStateValueOff);
            assert([form.audio.title isEqualToString:RDP_NS(PlayRemoteAudio)]);
            assert(NSMinY(form.files.frame) > NSMaxY(form.password.frame) && NSMinY(form.audio.frame) > NSMaxY(form.files.frame) && NSMinY(form.remember.frame) > NSMaxY(form.audio.frame));
            assert(form.password.nextKeyView == form.files && form.files.nextKeyView == form.audio && form.audio.nextKeyView == form.remember);
            assert(NSMinX(form.remember.frame) > 0 && NSMinY(form.remember.frame) > NSMaxY(form.password.frame));
            assert(NSMaxY(form.connectButton.frame) < NSHeight(form.panel.contentView.bounds));
            assert([form.password.placeholderString isEqualToString:RDP_NS(PasswordPlaceholder)]);
            form.account.stringValue = @"fixture-user";
            form.password.stringValue = @"fixture-password";
            __block unsigned submitted = 0;
            form.submit = ^(unsigned port) { submitted = port; };
            [form connect:nil];
            assert(submitted == 17403 && form.connecting);
            [form failed:RDP_NS(MacLoginFailed)];
            assert(!form.connecting && [form.hint.stringValue isEqualToString:RDP_NS(MacLoginFailed)]);
            [form close]; [ssh close];
        }
        puts("Mac login UI passed: 10 locales, compact columns, status resize, port validation, retry and cancel; Mac login without a port row, with the sound option.");
    }
    return 0;
}
