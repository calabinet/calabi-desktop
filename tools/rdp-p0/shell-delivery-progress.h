#pragma once
#include <sstream>

struct DeliveryProgressSource final : RdpSource {
    std::string offer;
    explicit DeliveryProgressSource(std::string value):offer(std::move(value)){}
    HRESULT read(unsigned,ULONGLONG,void*,ULONG,ULONG *got) override {*got=0;return E_NOTIMPL;}
    void cancel() override {bridge_rpc("mesh_delivery_cancel "+offer);}
};
struct DeliveryProgressState {
    std::string offer,state;
    ULONGLONG bytes=0,size=0;
    std::wstring name;
};
static bool parse_delivery_progress(const std::string &reply,DeliveryProgressState &out){
    std::istringstream input(reply);std::string tag,encoded,extra;
    if(!(input>>tag>>out.offer>>out.state>>out.bytes>>out.size>>encoded)||tag!="delivery"||(input>>extra))return false;
    if(out.offer.size()!=64||out.offer.find_first_not_of("0123456789abcdef")!=std::string::npos||out.size>100ull*1024*1024||out.bytes>out.size)return false;
    if(out.state!="receiving"&&out.state!="completed"&&out.state!="failed"&&out.state!="cancelled")return false;
    if(out.state=="completed"&&out.bytes!=out.size)return false;
    std::vector<BYTE> raw;if(!decode_hex(encoded,raw)||raw.empty()||raw.size()>1024||std::find(raw.begin(),raw.end(),0)!=raw.end())return false;
    int n=MultiByteToWideChar(CP_UTF8,MB_ERR_INVALID_CHARS,(const char*)raw.data(),(int)raw.size(),nullptr,0);
    if(n<=0||n>=260)return false;out.name.resize(n);
    return MultiByteToWideChar(CP_UTF8,MB_ERR_INVALID_CHARS,(const char*)raw.data(),(int)raw.size(),out.name.data(),n)==n;
}
static BatchPtr deliveryProgressBatch;
static std::string deliveryProgressOffer;
static void apply_delivery_progress(const std::string &reply){
    DeliveryProgressState state;
    if(!parse_delivery_progress(reply,state)){
        if(deliveryProgressBatch&&!deliveryProgressBatch->finished){deliveryProgressBatch->result=HRESULT_FROM_WIN32(ERROR_CONNECTION_ABORTED);deliveryProgressBatch->finished=true;}
        return;
    }
    if(state.offer!=deliveryProgressOffer){
        auto b=std::make_shared<Batch>();b->total=state.size;b->size=state.size;b->delivery=true;b->descriptors.resize(1);
        auto &d=b->descriptors[0];d.dwFlags=FD_FILESIZE|FD_ATTRIBUTES;d.dwFileAttributes=FILE_ATTRIBUTE_NORMAL;
        d.nFileSizeLow=(DWORD)state.size;d.nFileSizeHigh=(DWORD)(state.size>>32);wcsncpy(d.cFileName,state.name.c_str(),259);
        b->rdpSource=std::make_shared<DeliveryProgressSource>(state.offer);b->started=true;
        deliveryProgressBatch=b;deliveryProgressOffer=state.offer;show_paste_progress(b);
    }
    auto b=deliveryProgressBatch;b->progress(0,0,(ULONG)state.bytes,state.state=="failed");
    if(state.state=="completed"){b->cancelled=false;b->interruption=S_OK;b->result=S_OK;b->finished=true;}
    else if(state.state=="cancelled"){b->result=HRESULT_FROM_WIN32(ERROR_CANCELLED);b->cancelled=true;b->finished=true;}
    else if(state.state=="failed"){b->result=STG_E_READFAULT;b->finished=true;}
}
