// Files copied on a remote Mac: isolated Shell + fake agent. No user
// clipboard (its own window station) and no network.
#define CALABI_MESH_COPY_TEST
#define wWinMain unused_probe_main
#include "shell-paste-probe.cpp"
#undef wWinMain
static std::atomic<unsigned> macReads{0},macCancels{0},meshCancels{0};
static std::atomic<bool> stall{false};
static std::string readFailure;
static std::string mesh_test_rpc(const std::string &request){
    if(request.rfind("mac_cancel ",0)==0){macCancels++;return "ok";}
    if(request.rfind("mesh_cancel ",0)==0){meshCancels++;return "ok";}
    if(request.rfind("mesh_",0)==0)return "none";
    if(request.rfind("mac_read ",0)!=0)return "error";
    macReads++;if(stall)return "wait";
    if(!readFailure.empty())return readFailure;
    std::istringstream in(request);std::string op,offer;unsigned index,count;ULONGLONG offset;
    assert(bool(in>>op>>offer>>index>>offset>>count));assert(offer=="m1"&&index<2&&count<=65536);
    std::string out="data ";for(unsigned i=0;i<count;i++){unsigned char c=(offset+i+index)%251;out.push_back("0123456789abcdef"[c>>4]);out.push_back("0123456789abcdef"[c&15]);}return out;
}
static void pump(){MSG m;while(PeekMessageW(&m,nullptr,0,0,PM_REMOVE)){TranslateMessage(&m);DispatchMessageW(&m);}}
static std::string manifest_hex(std::initializer_list<std::pair<const wchar_t*,DWORD>> list){
    std::vector<BYTE> raw(4+list.size()*sizeof(FILEDESCRIPTORW));DWORD n=(DWORD)list.size();memcpy(raw.data(),&n,4);
    unsigned i=0;for(auto &f:list){auto d=(FILEDESCRIPTORW*)(raw.data()+4+i++*sizeof(FILEDESCRIPTORW));
        d->dwFlags=FD_FILESIZE|FD_UNICODE|FD_ATTRIBUTES;d->dwFileAttributes=FILE_ATTRIBUTE_NORMAL;d->nFileSizeLow=f.second;wcscpy(d->cFileName,f.first);}
    std::string hex;for(BYTE b:raw){hex.push_back("0123456789abcdef"[b>>4]);hex.push_back("0123456789abcdef"[b&15]);}return hex;
}
int main(){
    auto station=CreateWindowStationW(nullptr,0,WINSTA_ALL_ACCESS,nullptr);assert(station&&SetProcessWindowStation(station));
    auto desktop=CreateDesktopW(L"mac-copy-test",nullptr,nullptr,0,GENERIC_ALL,nullptr);assert(desktop&&SetThreadDesktop(desktop));
    assert(SUCCEEDED(OleInitialize(nullptr)));
    assert(start_progress_ui());
    WNDCLASSW cls={};cls.hInstance=GetModuleHandleW(nullptr);cls.lpfnWndProc=window_proc;cls.lpszClassName=L"CalabiMacCopyTest";RegisterClassW(&cls);
    HWND w=CreateWindowW(cls.lpszClassName,L"",0,0,0,0,0,HWND_MESSAGE,nullptr,cls.hInstance,nullptr);assert(w);
    auto list=manifest_hex({{L"季度报告.pdf",100000},{L"a_b.txt",10}});

    // A broken or unanswered state changes nothing.
    mac_apply_state(w,"error");mac_apply_state(w,"state m1 zz");assert(!active&&macOffer.empty());
    mac_apply_state(w,"state m1 "+list);
    assert(active&&active->total==100010&&active->descriptors.size()==2&&macOffer=="m1");
    assert(OleIsCurrentClipboard(files)==S_OK&&macReads==0);
    auto pasted=active;DWORD sequence=GetClipboardSequenceNumber();
    // The same offer is not put on the clipboard again (a later copy on Windows would be lost).
    mac_apply_state(w,"state m1 "+list);assert(GetClipboardSequenceNumber()==sequence&&active==pasted);

    // Explorer reads both files in 64 KiB pieces; the progress window shows.
    std::atomic<bool> done{false};
    std::thread reader([&]{CoInitializeEx(nullptr,COINIT_MULTITHREADED);
        Stream a(pasted,0),b(pasted,1);std::vector<BYTE> data(100000);ULONG got=0;
        assert(SUCCEEDED(a.Read(data.data(),(ULONG)data.size(),&got))&&got==data.size());for(unsigned i=0;i<got;i++)assert(data[i]==i%251);
        assert(SUCCEEDED(b.Read(data.data(),10,&got))&&got==10);for(unsigned i=0;i<10;i++)assert(data[i]==(i+1)%251);
        CoUninitialize();done=true;});
    auto deadline=GetTickCount64()+5000;while(!done&&GetTickCount64()<deadline){pump();Sleep(5);}assert(done);reader.join();pump();
    assert(macReads==3&&pasted->read==100010&&pasted->fileProgress[0].bytes==100000&&pasted->fileProgress[1].bytes==10);
    deadline=GetTickCount64()+1500;while((!pasteProgressWindow||!(GetWindowLongPtrW(pasteProgressWindow,GWL_STYLE)&WS_VISIBLE))&&GetTickCount64()<deadline){pump();Sleep(5);}
    assert(pasteProgressWindow&&(GetWindowLongPtrW(pasteProgressWindow,GWL_STYLE)&WS_VISIBLE));

    // A mesh session ending does not take the Mac's files off the clipboard.
    mesh_apply_state(w,"state s1 0 100.64.0.36 - 00000000");assert(meshSession=="s1");
    mesh_apply_state(w,"none");
    assert(OleIsCurrentClipboard(files)==S_OK&&active==pasted&&!pasted->cancelled&&meshCancels==0);

    // Cancel in the progress window while a piece is awaited: the agent hears mac_cancel.
    stall=true;done=false;HRESULT result=S_OK;
    std::thread blocked([&]{CoInitializeEx(nullptr,COINIT_MULTITHREADED);Stream s(pasted,0);BYTE data[100];ULONG got;result=s.Read(data,100,&got);CoUninitialize();done=true;});
    unsigned before=macReads;deadline=GetTickCount64()+1000;while(macReads<before+2&&GetTickCount64()<deadline){pump();Sleep(5);}assert(macReads>=before+2);
    assert(PostMessageW(pasteProgressWindow,WM_COMMAND,2,0));deadline=GetTickCount64()+1000;
    while(!done&&GetTickCount64()<deadline){pump();Sleep(5);}assert(done);blocked.join();
    assert(result==HRESULT_FROM_WIN32(ERROR_CANCELLED)&&macCancels==1);
    stall=false;

    // What the agent says when the Mac cannot give the file is Explorer's error.
    auto broken=std::make_shared<Batch>();broken->descriptors.resize(1);broken->descriptors[0].nFileSizeLow=10;broken->total=10;
    broken->rdpSource=std::make_shared<MeshCopySource>("m1","mac");
    readFailure="error source";Stream s(broken,0);BYTE sample[10];ULONG got=0;
    assert(s.Read(sample,10,&got)==HRESULT_FROM_WIN32(ERROR_FILE_INVALID)&&got==0);
    readFailure.clear();

    // A new offer replaces it; "none" withdraws it.
    mac_apply_state(w,"state m2 "+manifest_hex({{L"b.bin",5}}));assert(macOffer=="m2"&&active!=pasted&&OleIsCurrentClipboard(files)==S_OK);
    mac_apply_state(w,"none");assert(macOffer.empty()&&OleIsCurrentClipboard(files)!=S_OK);

    files->Release();files=nullptr;active.reset();pasted.reset();broken.reset();DestroyWindow(w);stop_progress_ui();OleUninitialize();
    puts("Mac clipboard adapter passed: once per offer, lazy 64 KiB reads, progress window, cancel, kept across a mesh session end, withdrawn on none.");
}
