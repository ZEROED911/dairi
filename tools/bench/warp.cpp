// Headless exact-output test. Direct producer, compute consumer, direct readback.
#include <windows.h>
#include <wrl/client.h>
#include <d3d12.h>
#include <dxgi1_6.h>
#include <d3dcompiler.h>
#include <cstdio>
#include <cstdlib>
#include <vector>
#include <random>
#include <stdexcept>
#include <fstream>
#include <iterator>
using Microsoft::WRL::ComPtr;
#define CHECK(call) do { HRESULT result = (call); if (FAILED(result)) { \
    fprintf(stderr, "%s failed at line %d (0x%08lx)\n", #call, __LINE__, result); \
    throw std::runtime_error("graphics failure"); } } while (false)

using Buffer = ComPtr<ID3D12Resource>;
struct Lane {
    ComPtr<ID3D12CommandQueue> queue;
    ComPtr<ID3D12CommandAllocator> alloc;
    ComPtr<ID3D12GraphicsCommandList> cmd;
    void init(ID3D12Device* dev, D3D12_COMMAND_LIST_TYPE type) {
        D3D12_COMMAND_QUEUE_DESC desc{};
        desc.Type = type;
        CHECK(dev->CreateCommandQueue(&desc, IID_PPV_ARGS(&queue)));
        CHECK(dev->CreateCommandAllocator(type, IID_PPV_ARGS(&alloc)));
        CHECK(dev->CreateCommandList(0, type, alloc.Get(), nullptr, IID_PPV_ARGS(&cmd)));
    }
    void submit(ID3D12Fence* fence, UINT64 value) {
        CHECK(cmd->Close());
        ID3D12CommandList* lists[] = {cmd.Get()};
        queue->ExecuteCommandLists(1, lists);
        CHECK(queue->Signal(fence, value));
    }
};

D3D12_RESOURCE_BARRIER transition(ID3D12Resource* resource, D3D12_RESOURCE_STATES before,
                                  D3D12_RESOURCE_STATES after) {
    D3D12_RESOURCE_BARRIER b{};
    b.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
    b.Transition = {resource, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, before, after};
    return b;
}

int main(int argc, char** argv) try {
    bool validate = !(argc > 1 && std::string(argv[1]) == "--no-debug");
    if (!validate) { argc--; argv++; }
    bool negative = argc==2 && std::string(argv[1])=="--negative";
    if (!negative && argc != 1 && argc != 5) throw std::runtime_error("expected reference.dxil candidate.dxil input.bin expected.bin");
    ComPtr<ID3D12Debug1> debug;
    if (validate) {
        CHECK(D3D12GetDebugInterface(IID_PPV_ARGS(&debug)));
        debug->EnableDebugLayer();
        debug->SetEnableGPUBasedValidation(TRUE);
        debug->SetEnableSynchronizedCommandQueueValidation(TRUE);
    }
    ComPtr<IDXGIFactory4> factory;
    CHECK(CreateDXGIFactory2(0, IID_PPV_ARGS(&factory)));
    ComPtr<IDXGIAdapter> warp;
    CHECK(factory->EnumWarpAdapter(IID_PPV_ARGS(&warp)));
    ComPtr<ID3D12Device> dev;
    CHECK(D3D12CreateDevice(warp.Get(), D3D_FEATURE_LEVEL_11_0, IID_PPV_ARGS(&dev)));
    ComPtr<ID3D12InfoQueue> info;
    if (validate) CHECK(dev.As(&info));
    auto load = [](const char* name) {
        std::ifstream file(name, std::ios::binary);
        if (!file) throw std::runtime_error("fixture missing");
        std::vector<char> data{std::istreambuf_iterator<char>(file), {}};
        if (data.empty() || data.size() % 4) throw std::runtime_error("fixture must contain whole words");
        return data;
    };
    std::vector<char> input, expected, binaries[2];
    if (argc == 5) {
        for (int i=0; i<2; i++) binaries[i]=load(argv[i+1]);
        input=load(argv[3]);
        expected=load(argv[4]);
    } else {
        std::mt19937 rng(0x27);
        UINT edge[] = {0,1,0xffffffff,0x7fc00001,0x80000000,0x7f800000,0xff800000};
        for (unsigned i=0; i<65539; ++i) {
            UINT w=i<_countof(edge)?edge[i]:rng();
            const char* p=reinterpret_cast<const char*>(&w);
            input.insert(input.end(),p,p+4);
        }
        expected=input;
        for (int i=0; i<2; i++) {
            const char* src = "ByteAddressBuffer a:register(t0); RWByteAddressBuffer b:register(u0);"
                "cbuffer C:register(b0){uint n;} [numthreads(64,1,1)] void main(uint t:SV_DispatchThreadID){"
                "if(t<n){uint v=a.Load(t*4);b.Store(t*4,VALUE);}}";
            D3D_SHADER_MACRO defs[]={{"VALUE",i?(negative?"(v^1u)":"v"):"((v & 65535u) | ((v >> 16) << 16))"},{nullptr,nullptr}};
            ComPtr<ID3DBlob> code, errors;
            CHECK(D3DCompile(src,strlen(src),nullptr,defs,nullptr,"main","cs_5_1",0,0,&code,&errors));
            auto data=static_cast<char*>(code->GetBufferPointer());
            binaries[i].assign(data,data+code->GetBufferSize());
        }
    }
    if (expected.size()>65535ull*64*4) throw std::runtime_error("single dispatch exceeded");
    auto buffer = [&](size_t size, D3D12_HEAP_TYPE heap, D3D12_RESOURCE_STATES state, bool uav=false) {
        D3D12_HEAP_PROPERTIES props{};
        props.Type=heap;
        D3D12_RESOURCE_DESC desc{};
        desc.Dimension=D3D12_RESOURCE_DIMENSION_BUFFER;
        desc.Width=size;
        desc.Height=desc.SampleDesc.Count=1;
        desc.DepthOrArraySize=desc.MipLevels=1;
        desc.Layout=D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
        if (uav) desc.Flags=D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
        Buffer resultBuffer;
        CHECK(dev->CreateCommittedResource(&props,D3D12_HEAP_FLAG_NONE,&desc,state,nullptr,IID_PPV_ARGS(&resultBuffer)));
        return resultBuffer;
    };
    auto upload=buffer(input.size(),D3D12_HEAP_TYPE_UPLOAD,D3D12_RESOURCE_STATE_GENERIC_READ);
    auto data=buffer(input.size(),D3D12_HEAP_TYPE_DEFAULT,D3D12_RESOURCE_STATE_COMMON);
    auto back=buffer(expected.size()*2,D3D12_HEAP_TYPE_READBACK,D3D12_RESOURCE_STATE_COPY_DEST);
    Buffer out[2];
    void* mapped;
    D3D12_RANGE none{};
    CHECK(upload->Map(0,&none,&mapped));
    memcpy(mapped,input.data(),input.size());
    upload->Unmap(0,nullptr);
    D3D12_ROOT_PARAMETER params[3]{};
    params[0].ParameterType=D3D12_ROOT_PARAMETER_TYPE_SRV;
    params[1].ParameterType=D3D12_ROOT_PARAMETER_TYPE_UAV;
    params[2].ParameterType=D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    params[2].Constants={0,0,1};
    D3D12_ROOT_SIGNATURE_DESC layout{3,params};
    ComPtr<ID3DBlob> sig;
    CHECK(D3D12SerializeRootSignature(&layout,D3D_ROOT_SIGNATURE_VERSION_1,&sig,nullptr));
    ComPtr<ID3D12RootSignature> root;
    CHECK(dev->CreateRootSignature(0,sig->GetBufferPointer(),sig->GetBufferSize(),IID_PPV_ARGS(&root)));
    ComPtr<ID3D12PipelineState> states[2];
    for(int i=0;i<2;i++) {
        out[i]=buffer(expected.size(),D3D12_HEAP_TYPE_DEFAULT,D3D12_RESOURCE_STATE_COMMON,true);
        D3D12_COMPUTE_PIPELINE_STATE_DESC d{};
        d.pRootSignature=root.Get();
        d.CS={binaries[i].data(),binaries[i].size()};
        CHECK(dev->CreateComputePipelineState(&d,IID_PPV_ARGS(&states[i])));
    }
    Lane producer, compute, reader;
    producer.init(dev.Get(),D3D12_COMMAND_LIST_TYPE_DIRECT);
    compute.init(dev.Get(),D3D12_COMMAND_LIST_TYPE_COMPUTE);
    reader.init(dev.Get(),D3D12_COMMAND_LIST_TYPE_DIRECT);
    ComPtr<ID3D12Fence> fence;
    CHECK(dev->CreateFence(0,D3D12_FENCE_FLAG_NONE,IID_PPV_ARGS(&fence)));
    producer.cmd->CopyResource(data.Get(),upload.Get());
    producer.submit(fence.Get(),1);
    CHECK(compute.queue->Wait(fence.Get(),1));
    auto cmd=compute.cmd.Get();
    cmd->SetComputeRootSignature(root.Get());
    cmd->SetComputeRootShaderResourceView(0,data->GetGPUVirtualAddress());
    auto words=UINT(expected.size()/4);
    cmd->SetComputeRoot32BitConstant(2,words,0);
    D3D12_RESOURCE_BARRIER barriers[2];
    for(int i=0;i<2;i++){
        cmd->SetPipelineState(states[i].Get());
        cmd->SetComputeRootUnorderedAccessView(1,out[i]->GetGPUVirtualAddress());
        cmd->Dispatch((words+63)/64,1,1);
        barriers[i]=transition(out[i].Get(),D3D12_RESOURCE_STATE_UNORDERED_ACCESS,D3D12_RESOURCE_STATE_COMMON);
    }
    cmd->ResourceBarrier(2,barriers);
    compute.submit(fence.Get(),2);
    CHECK(reader.queue->Wait(fence.Get(),2));
    for(int i=0;i<2;i++) reader.cmd->CopyBufferRegion(back.Get(),expected.size()*i,out[i].Get(),0,expected.size());
    reader.submit(fence.Get(),3);
    HANDLE event=CreateEvent(nullptr,FALSE,FALSE,nullptr);
    if(!event) throw std::runtime_error("event");
    CHECK(fence->SetEventOnCompletion(3,event));
    DWORD status=WaitForSingleObject(event,30000);
    CloseHandle(event);
    CHECK(dev->GetDeviceRemovedReason());
    if(status!=WAIT_OBJECT_0 || fence->GetCompletedValue()!=3) throw std::runtime_error("fence");
    UINT64 errors=0;
    if(info) for(UINT64 i=0;i<info->GetNumStoredMessages();i++) {
        SIZE_T size=0;
        CHECK(info->GetMessage(i,nullptr,&size));
        std::vector<char> storage(size);
        auto msg=reinterpret_cast<D3D12_MESSAGE*>(storage.data());
        CHECK(info->GetMessage(i,msg,&size));
        if(msg->Severity<=D3D12_MESSAGE_SEVERITY_WARNING){
            if(errors++<5) fprintf(stderr,"%s\n",msg->pDescription);
        }
    }
    CHECK(back->Map(0,nullptr,&mapped));
    size_t bad=0;
    for(size_t i=0;i<2*expected.size();i++) {
        if(static_cast<char*>(mapped)[i]!=expected[i%expected.size()]) bad++;
    }
    back->Unmap(0,&none);
    printf("WARP validation=%d words=%u queues=3 fences=3 differing_bytes=%zu warnings_or_errors=%llu\n",
        validate,words,bad,errors);
    if (negative) return (bad==words && !errors)?0:1;
    return (bad||errors)?1:0;
} catch(const std::exception& e) { fprintf(stderr,"%s\n",e.what()); return 2; }
