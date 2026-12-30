#pragma once
// Files copied on a remote Mac, pasted in Explorer. The remote Mac
// window hands the list to the agent; this side asks for it (mac_state), puts it on the clipboard
// as virtual files once per offer, and reads them through mac_read when Explorer pastes, with the
// same progress window as a mesh copy. A later copy on Windows stays: an offer already put on the
// clipboard is not put there again.
static std::atomic<bool> macPolling{false};
static std::string macOffer;
static bool mac_owns_active(){auto source=active?std::dynamic_pointer_cast<MeshCopySource>(active->rdpSource):nullptr;return source&&source->kind=="mac";}
static void mac_apply_state(HWND window,const std::string &reply){
    (void)window;
    std::istringstream input(reply);std::string tag,offer,manifest;
    bool parsed=bool(input>>tag>>offer>>manifest)&&tag=="state";
    if(!parsed){
        // An agent that could not answer keeps what is there; only "none" withdraws the offer.
        if(reply!="none" || macOffer.empty())return;
        if(mac_owns_active()){
            active->cancel(HRESULT_FROM_WIN32(ERROR_INVALID_STATE));
            if(files&&OleIsCurrentClipboard(files)==S_OK)OleSetClipboard(nullptr);
        }
        macOffer.clear();return;
    }
    if(offer==macOffer)return;
    std::vector<BYTE> raw;DWORD count=0;
    if(!decode_hex(manifest,raw)||raw.size()<4)return;
    memcpy(&count,raw.data(),4);
    if(count==0||count>32||raw.size()!=4+count*sizeof(FILEDESCRIPTORW))return;
    auto b=std::make_shared<Batch>();b->total=0;b->descriptors.resize(count);
    memcpy(b->descriptors.data(),raw.data()+4,count*sizeof(FILEDESCRIPTORW));
    for(const auto &d:b->descriptors)b->total+=((ULONGLONG)d.nFileSizeHigh<<32)|d.nFileSizeLow;
    b->rdpSource=std::make_shared<MeshCopySource>(offer,"mac");auto object=new Files(b);
    if(SUCCEEDED(OleSetClipboard(object))){
        if(active)active->cancel(HRESULT_FROM_WIN32(ERROR_INVALID_STATE));
        if(files)files->Release();files=object;active=b;macOffer=offer;
        // The mesh adapter must not take this clipboard change for a local copy.
        meshSequence=GetClipboardSequenceNumber();
        fprintf(stderr,"rdp_stream stage=mac_offer files=%lu\n",(unsigned long)count);fflush(stderr);
    } else object->Release();
}
static void poll_mac_copy(HWND window){
    if(macPolling.exchange(true))return;
    std::thread([window]{auto reply=new std::string(bridge_rpc("mac_state"));
        if(!PostMessageW(window,WM_APP+8,0,(LPARAM)reply))delete reply;
        macPolling=false;
    }).detach();
}
