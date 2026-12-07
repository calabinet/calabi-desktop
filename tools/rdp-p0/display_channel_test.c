#include <assert.h>
#include <freerdp/freerdp.h>
#include <freerdp/settings.h>
#include <freerdp/gdi/gdi.h>
#include <winpr/synch.h>
#include "audio_channel.h"
#include "display_layout.h"
static struct probe_display desired;
static uint64_t age=1000;
int probe_display_snapshot(struct probe_display *d,uint64_t *elapsed){*d=desired;*elapsed=age;return desired.width!=0;}
#include "display_channel.h"
static unsigned sends;
static DISPLAY_CONTROL_MONITOR_LAYOUT sent;
static UINT send_layout(DispClientContext *context,UINT32 count,DISPLAY_CONTROL_MONITOR_LAYOUT *layout){
    (void)context;assert(count==1);sent=*layout;sends++;return CHANNEL_RC_OK;
}
static void assert_audio_channel(void) {
#ifdef _WIN32
    const char *backend = "winmm";
#else
    const char *backend = "mac";
#endif
    freerdp *rdp = freerdp_new();
    assert(rdp && freerdp_context_new(rdp));
    rdpSettings *settings = rdp->context->settings;
    assert(configure_audio_playback(settings, FALSE) && load_audio_playback(rdp));
    assert(!freerdp_settings_get_bool(settings, FreeRDP_AudioPlayback));
    assert(freerdp_settings_get_uint32(settings, FreeRDP_ChannelCount) == 0);

    assert(configure_audio_playback(settings, TRUE) && load_audio_playback(rdp));
    assert(freerdp_settings_get_bool(settings, FreeRDP_AudioPlayback));
    assert(!freerdp_settings_get_bool(settings, FreeRDP_AudioCapture));
    assert(!freerdp_settings_get_bool(settings, FreeRDP_RemoteConsoleAudio));
    assert(freerdp_settings_get_uint32(settings, FreeRDP_ChannelCount) == 2);
    assert(freerdp_settings_get_uint32(settings, FreeRDP_DeviceCount) == 0);
    assert(freerdp_load_channel_addin_entry("rdpsnd", backend, NULL,
        FREERDP_ADDIN_CHANNEL_STATIC | FREERDP_ADDIN_CHANNEL_ENTRYEX));
    freerdp_context_free(rdp);
    freerdp_free(rdp);
    puts("RDP audio channel passed: opt-in, native playback backend and no local devices.");
}
int main(int argc,char **argv){
    BOOL callbacksOnly=argc==2 && !strcmp(argv[1],"--callbacks-only");
    freerdp *rdp=freerdp_new();assert(rdp && freerdp_context_new(rdp));
#ifdef _WIN32
    assert(display_initialize(rdp->context->settings));
    assert(freerdp_settings_get_uint32(rdp->context->settings,FreeRDP_DesktopWidth)==1920);
    assert(freerdp_settings_get_uint32(rdp->context->settings,FreeRDP_DesktopHeight)==1080);
    display_stop();
#endif
    assert(probe_display_make(1280,800,2,&desired));
    assert(display_initialize(rdp->context->settings));assert(display_start(rdp));
    // Display loading is independent of clipboard; exercise the real static/DVC addin entries.
    if(!callbacksOnly){
        if(!display_load(rdp)){fputs("Installed FreeRDP could not load drdynvc; dynamic resolution requires client channel support.\n",stderr);return 1;}
        if(!freerdp_load_channel_addin_entry("disp",NULL,NULL,FREERDP_ADDIN_CHANNEL_DYNAMIC)){
            fputs("Installed FreeRDP has no disp client addin; dynamic resolution cannot be packaged.\n",stderr);return 1;
        }
    }
    assert(freerdp_settings_get_uint32(rdp->context->settings,FreeRDP_DesktopScaleFactor)==200);
    DispClientContext channel={0};channel.SendMonitorLayout=send_layout;
    ChannelConnectedEventArgs event={0};EventArgsInit(&event,"display-test");event.name=DISP_DVC_CHANNEL_NAME;event.pInterface=&channel;
    assert(PubSub_OnChannelConnected(rdp->context->pubSub,rdp->context,&event)>=0);assert(channel.DisplayControlCaps);
    display_poll_at(GetTickCount64()+2000);assert(!sends); // An endpoint without display caps keeps the initial size.
    assert(channel.DisplayControlCaps(&channel,1,8192,8192)==CHANNEL_RC_OK);
    ULONGLONG start=display.capsAt;
    display_poll_at(start+499);assert(!sends);age=0;display_poll_at(start+1000);assert(!sends);
    age=1000;display_poll_at(start+1000);assert(sends==1 && sent.Width==2560 && sent.Height==1600 && sent.DesktopScaleFactor==200);
    display_poll_at(start+2000);assert(sends==1); // unchanged layout is not resent
    // The windowed resize retains Retina DPI, then a fullscreen transition
    // produces a short-lived size at the target display's DPI.
    assert(probe_display_make(1440,870,2,&desired));
    display_poll_at(start+2000);
    assert(sends==2 && sent.Width==2880 && sent.Height==1740 && sent.DesktopScaleFactor==200);
    assert(probe_display_make(1440,870,1,&desired));
    age=599;display_poll_at(start+3000);assert(sends==2);
    assert(probe_display_make(1920,1080,1,&desired));
    age=600;display_poll_at(start+3500);
    assert(sends==3 && sent.Width==1920 && sent.Height==1080 && sent.DesktopScaleFactor==100 && sent.DeviceScaleFactor==100);
    display_poll_at(start+4000);assert(sends==3);
    assert(probe_display_make(1440,900,2,&desired));
    age=600;display_poll_at(start+5000);
    assert(sends==4 && sent.Width==2880 && sent.Height==1800 && sent.DesktopScaleFactor==200);
    ChannelDisconnectedEventArgs end={0};EventArgsInit(&end,"display-test");end.name=DISP_DVC_CHANNEL_NAME;end.pInterface=&channel;
    assert(PubSub_OnChannelDisconnected(rdp->context->pubSub,rdp->context,&end)>=0);
    display_poll_at(start+6000);assert(sends==4);
    assert(PubSub_OnChannelConnected(rdp->context->pubSub,rdp->context,&event)>=0);
    assert(channel.DisplayControlCaps(&channel,1,1200,800)==CHANNEL_RC_OK);
    display_poll_at(GetTickCount64()+2000);
    assert(sends==5 && (uint64_t)sent.Width*sent.Height<=1200ull*800 && sent.DesktopScaleFactor==200);
    assert(probe_display_make_pixels(3840,2160,150,&desired));
    assert(channel.DisplayControlCaps(&channel,1,4096,4096)==CHANNEL_RC_OK);
    display_poll_at(display.lastSend+2000);
    assert(sends==6 && sent.Width==3840 && sent.Height==2160 && sent.DesktopScaleFactor==150);
    // If Windows ignored the initial layout during logon/session setup and keeps
    // painting a mismatched frame size, retry at bounded intervals until it matches.
    display.frameWidth=1920;display.frameHeight=1080;
    ULONGLONG retryAt=display.lastSend;
    display_poll_at(retryAt+1499);assert(sends==6);
    display_poll_at(retryAt+1500);assert(sends==7 && sent.Width==3840 && sent.Height==2160);
    // Once the remote frame resizes to the requested size, retries stop immediately.
    display.frameWidth=3840;display.frameHeight=2160;
    display_poll_at(display.lastSend+2000);assert(sends==7);
    // Persistent mismatch is bounded to 5 retries so a refusing server cannot be spammed.
    display.frameWidth=1280;display.frameHeight=720;
    for(unsigned i=0;i<8;i++) display_poll_at(display.lastSend+2000);
    assert(sends==11);
    // When the initial handshake already matches the received desktop frame and DPI,
    // skip the redundant initial SendMonitorLayout to avoid a desktop re-layout stutter.
    display.sent=FALSE;display.retries=0;
    assert(probe_display_make_pixels(2560,1440,125,&desired));
    display.requestedScale=125;display.frameWidth=2560;display.frameHeight=1440;
    display_poll_at(display.lastSend+2000);
    assert(sends==11 && display.sent);
    // A subsequent resize still dispatches immediately.
    assert(probe_display_make_pixels(1920,1080,125,&desired));
    display_poll_at(display.lastSend+2000);
    assert(sends==12 && sent.Width==1920 && sent.Height==1080 && sent.DesktopScaleFactor==125);
    freerdp_context_free(rdp);freerdp_free(rdp);display_stop();
    assert(!display.initialized && !display.channel);
    if (argc == 2 && !strcmp(argv[1], "--require-audio")) assert_audio_channel();
    puts(callbacksOnly?"Display callback tests passed (addin loading excluded).":"Display channel tests passed including real addin loading.");
    return 0;
}
