// Headless exact-output test. Direct producer, compute consumer, direct readback.
#include <windows.h>
#include <wrl/client.h>
#include <d3d12.h>
#include <dxgi1_6.h>
#include <d3dcompiler.h>
#include <chrono>
#include <cstring>
#include <intrin.h>
#include <cstdio>
#include <cstdlib>
#include <vector>
#include <random>
#include <stdexcept>
#include <string>
#include <fstream>
#include <iterator>
#ifdef DAIRI_AGILITY_VERSION
extern "C" {
__declspec(dllexport) extern const UINT D3D12SDKVersion = DAIRI_AGILITY_VERSION;
__declspec(dllexport) const char* D3D12SDKPath = ".\\D3D12\\";
}
#endif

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


// Execute a supplied fullscreen vertex shader and two versions of the
// translated one-channel pass. The resource table and source are synthetic.
int raster_pair(ID3D12Device* device, ID3D12InfoQueue* info, const char* const* paths) {
    auto blob=[](const char* path) {
        std::ifstream file(path,std::ios::binary);
        std::vector<char> bytes{std::istreambuf_iterator<char>(file),{}};
        if(bytes.empty()) throw std::runtime_error("missing raster shader");
        return bytes;
    };
    auto vs=blob(paths[0]);
    D3D12_ROOT_PARAMETER params[2]{};
    params[0].ParameterType=D3D12_ROOT_PARAMETER_TYPE_CBV;
    params[0].Descriptor={0,0};
    params[1].ParameterType=D3D12_ROOT_PARAMETER_TYPE_SRV;
    params[1].Descriptor={252,1};
    D3D12_STATIC_SAMPLER_DESC sampler{};
    sampler.Filter=D3D12_FILTER_MIN_MAG_MIP_POINT;
    sampler.AddressU=sampler.AddressV=sampler.AddressW=D3D12_TEXTURE_ADDRESS_MODE_CLAMP;
    sampler.MaxAnisotropy=1;
    sampler.ComparisonFunc=D3D12_COMPARISON_FUNC_NEVER;
    sampler.MaxLOD=D3D12_FLOAT32_MAX;
    D3D12_ROOT_SIGNATURE_DESC sigDesc{2,params,1,&sampler,
        D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED};
    ComPtr<ID3DBlob> sig;
    CHECK(D3D12SerializeRootSignature(&sigDesc,D3D_ROOT_SIGNATURE_VERSION_1,&sig,nullptr));
    ComPtr<ID3D12RootSignature> root;
    CHECK(device->CreateRootSignature(0,sig->GetBufferPointer(),sig->GetBufferSize(),IID_PPV_ARGS(&root)));

    auto resource=[&](const D3D12_RESOURCE_DESC& desc,D3D12_HEAP_TYPE type,D3D12_RESOURCE_STATES state,
        const D3D12_CLEAR_VALUE* clear=nullptr) {
        D3D12_HEAP_PROPERTIES heap{};
        heap.Type=type;
        Buffer buffer;
        CHECK(device->CreateCommittedResource(&heap,D3D12_HEAP_FLAG_NONE,&desc,state,clear,IID_PPV_ARGS(&buffer)));
        return buffer;
    };
    auto buffer=[&](UINT64 bytes,D3D12_HEAP_TYPE heap,D3D12_RESOURCE_STATES state) {
        D3D12_RESOURCE_DESC desc{};
        desc.Dimension=D3D12_RESOURCE_DIMENSION_BUFFER;
        desc.Width=bytes;
        desc.Height=desc.SampleDesc.Count=1;
        desc.DepthOrArraySize=desc.MipLevels=1;
        desc.Layout=D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
        return resource(desc,heap,state);
    };
    constexpr UINT width=960,height=540,side=64;
    D3D12_RESOURCE_DESC desc{};
    desc.Dimension=D3D12_RESOURCE_DIMENSION_TEXTURE2D;
    desc.Width=desc.Height=side;
    desc.DepthOrArraySize=desc.MipLevels=1;
    desc.SampleDesc.Count=1;
    desc.Format=DXGI_FORMAT_R32G32B32A32_FLOAT;
    auto texture=resource(desc,D3D12_HEAP_TYPE_DEFAULT,D3D12_RESOURCE_STATE_COPY_DEST);
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT texFoot{};
    UINT64 size=0;
    device->GetCopyableFootprints(&desc,0,1,0,&texFoot,nullptr,nullptr,&size);
    auto upload=buffer(size,D3D12_HEAP_TYPE_UPLOAD,D3D12_RESOURCE_STATE_GENERIC_READ);
    auto tables=buffer(768,D3D12_HEAP_TYPE_UPLOAD,D3D12_RESOURCE_STATE_GENERIC_READ);
    D3D12_RANGE none{};
    void* mapped=nullptr;
    CHECK(upload->Map(0,&none,&mapped));
    const UINT sampleBits[]={0x80000000,0,1,0x80000001,0xbf800000,0x7f800000,0xff800000,0x7fc00001};
    for(UINT y=0;y<side;y++) {
        auto row=reinterpret_cast<UINT*>(static_cast<char*>(mapped)+y*texFoot.Footprint.RowPitch);
        for(UINT x=0;x<side;x++) {
            row[4*x]=row[4*x+1]=row[4*x+2]=0;
            const float value=float((x*13+y*17)%123)/32.0f;
            UINT bits;
            memcpy(&bits,&value,sizeof(bits));
            row[4*x+3]=x<8?sampleBits[(x+y)%8]:bits;
        }
    }
    upload->Unmap(0,nullptr);
    CHECK(tables->Map(0,&none,&mapped));
    memset(mapped,0,768);
    auto data=static_cast<UINT*>(mapped);
    data[65]=1; // The raw view's descriptor index follows the texture index.
    const float step=1.0f/side;
    memcpy(data+142,&step,sizeof(step));
    memcpy(data+143,&step,sizeof(step));
    tables->Unmap(0,nullptr);

    D3D12_DESCRIPTOR_HEAP_DESC viewsDesc{};
    viewsDesc.Type=D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
    viewsDesc.NumDescriptors=2;
    viewsDesc.Flags=D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    ComPtr<ID3D12DescriptorHeap> views;
    CHECK(device->CreateDescriptorHeap(&viewsDesc,IID_PPV_ARGS(&views)));
    auto view=views->GetCPUDescriptorHandleForHeapStart();
    device->CreateShaderResourceView(texture.Get(),nullptr,view);
    view.ptr+=device->GetDescriptorHandleIncrementSize(viewsDesc.Type);
    D3D12_SHADER_RESOURCE_VIEW_DESC raw{};
    raw.Format=DXGI_FORMAT_R32_TYPELESS;
    raw.ViewDimension=D3D12_SRV_DIMENSION_BUFFER;
    raw.Shader4ComponentMapping=D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
    raw.Buffer={128,64,0,D3D12_BUFFER_SRV_FLAG_RAW};
    device->CreateShaderResourceView(tables.Get(),&raw,view);

    desc.Width=width;
    desc.Height=height;
    desc.Format=DXGI_FORMAT_R16_FLOAT;
    desc.Flags=D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    D3D12_CLEAR_VALUE clearColor{};
    clearColor.Format=desc.Format;
    auto target=resource(desc,D3D12_HEAP_TYPE_DEFAULT,D3D12_RESOURCE_STATE_RENDER_TARGET,&clearColor);
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT dstFoot{};
    device->GetCopyableFootprints(&desc,0,1,0,&dstFoot,nullptr,nullptr,&size);
    const UINT64 stride=(size+511)&~511ull;
    auto output=buffer(stride*2,D3D12_HEAP_TYPE_READBACK,D3D12_RESOURCE_STATE_COPY_DEST);
    D3D12_DESCRIPTOR_HEAP_DESC rtvDesc{};
    rtvDesc.Type=D3D12_DESCRIPTOR_HEAP_TYPE_RTV;
    rtvDesc.NumDescriptors=1;
    ComPtr<ID3D12DescriptorHeap> rtvs;
    CHECK(device->CreateDescriptorHeap(&rtvDesc,IID_PPV_ARGS(&rtvs)));
    const auto rtv=rtvs->GetCPUDescriptorHandleForHeapStart();
    device->CreateRenderTargetView(target.Get(),nullptr,rtv);

    Lane lane;
    lane.init(device,D3D12_COMMAND_LIST_TYPE_DIRECT);
    D3D12_TEXTURE_COPY_LOCATION dst{texture.Get(),D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX};
    D3D12_TEXTURE_COPY_LOCATION src{upload.Get(),D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT};
    src.PlacedFootprint=texFoot;
    lane.cmd->CopyTextureRegion(&dst,0,0,0,&src,nullptr);
    auto uploaded=transition(texture.Get(),D3D12_RESOURCE_STATE_COPY_DEST,D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE);
    lane.cmd->ResourceBarrier(1,&uploaded);

    const D3D12_VIEWPORT viewport{0,0,float(width),float(height),0,1};
    const D3D12_RECT rect{0,0,width,height};
    ID3D12DescriptorHeap* heaps[]={views.Get()};
    lane.cmd->SetDescriptorHeaps(1,heaps);
    lane.cmd->SetGraphicsRootSignature(root.Get());
    lane.cmd->SetGraphicsRootConstantBufferView(0,tables->GetGPUVirtualAddress());
    lane.cmd->SetGraphicsRootShaderResourceView(1,tables->GetGPUVirtualAddress()+256);
    lane.cmd->RSSetViewports(1,&viewport);
    lane.cmd->RSSetScissorRects(1,&rect);
    lane.cmd->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);

    ComPtr<ID3D12PipelineState> psos[2];
    for(UINT pass=0;pass<2;pass++) {
        auto ps=blob(paths[pass+1]);
        D3D12_GRAPHICS_PIPELINE_STATE_DESC pso{};
        pso.pRootSignature=root.Get();
        pso.VS={vs.data(),vs.size()};
        pso.PS={ps.data(),ps.size()};
        pso.BlendState.RenderTarget[0].RenderTargetWriteMask=D3D12_COLOR_WRITE_ENABLE_ALL;
        pso.SampleMask=~0u;
        pso.RasterizerState.FillMode=D3D12_FILL_MODE_SOLID;
        pso.RasterizerState.CullMode=D3D12_CULL_MODE_NONE;
        pso.RasterizerState.DepthClipEnable=TRUE;
        pso.PrimitiveTopologyType=D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
        pso.NumRenderTargets=1;
        pso.RTVFormats[0]=desc.Format;
        pso.SampleDesc.Count=1;
        CHECK(device->CreateGraphicsPipelineState(&pso,IID_PPV_ARGS(&psos[pass])));
        lane.cmd->SetPipelineState(psos[pass].Get());
        lane.cmd->OMSetRenderTargets(1,&rtv,FALSE,nullptr);
        const float clear[4]{};
        lane.cmd->ClearRenderTargetView(rtv,clear,0,nullptr);
        lane.cmd->DrawInstanced(3,1,0,0);

        auto copy=transition(target.Get(),D3D12_RESOURCE_STATE_RENDER_TARGET,D3D12_RESOURCE_STATE_COPY_SOURCE);
        lane.cmd->ResourceBarrier(1,&copy);
        src={target.Get(),D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX};
        dst={output.Get(),D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT};
        dst.PlacedFootprint=dstFoot;
        dst.PlacedFootprint.Offset=pass*stride;
        lane.cmd->CopyTextureRegion(&dst,0,0,0,&src,nullptr);
        if(!pass) {
            auto restore=transition(target.Get(),D3D12_RESOURCE_STATE_COPY_SOURCE,D3D12_RESOURCE_STATE_RENDER_TARGET);
            lane.cmd->ResourceBarrier(1,&restore);
        }
    }

    ComPtr<ID3D12Fence> fence;
    CHECK(device->CreateFence(0,D3D12_FENCE_FLAG_NONE,IID_PPV_ARGS(&fence)));
    lane.submit(fence.Get(),1);
    HANDLE event=CreateEvent(nullptr,FALSE,FALSE,nullptr);
    if(!event) throw std::runtime_error("raster fence event");
    const auto registered=fence->SetEventOnCompletion(1,event);
    const DWORD wait=SUCCEEDED(registered)?WaitForSingleObject(event,30000):WAIT_FAILED;
    CloseHandle(event);
    CHECK(registered);
    if(wait!=WAIT_OBJECT_0) throw std::runtime_error("raster fence timeout");
    CHECK(device->GetDeviceRemovedReason());

    CHECK(output->Map(0,nullptr,&mapped));
    unsigned mismatches=0,nonzero=0;
    for(UINT y=0;y<height;y++){
        auto rows=static_cast<const char*>(mapped)+y*dstFoot.Footprint.RowPitch;
        auto reference=reinterpret_cast<const UINT16*>(rows);
        auto candidate=reinterpret_cast<const UINT16*>(rows+stride);
        for(UINT x=0;x<width;x++) {
            mismatches+=candidate[x]!=reference[x];
            nonzero+=reference[x]!=0;
        }
    }
    output->Unmap(0,&none);
    UINT64 errors=0;
    if(info) for(UINT64 i=0;i<info->GetNumStoredMessages();i++){
        SIZE_T bytes=0;
        CHECK(info->GetMessage(i,nullptr,&bytes));
        std::vector<char> memory(bytes);
        auto msg=reinterpret_cast<D3D12_MESSAGE*>(memory.data());
        CHECK(info->GetMessage(i,msg,&bytes));
        if(msg->Severity<=D3D12_MESSAGE_SEVERITY_WARNING && errors++<5)
            printf("%s\n",msg->pDescription);
    }
    printf("captured shaders %ux%u differing_pixels=%u nonzero=%u warnings_or_errors=%llu\n",
        width,height,mismatches,nonzero,errors);
    return mismatches || !nonzero || errors?1:0;
}

Buffer committed_buffer(ID3D12Device* dev, size_t size, D3D12_HEAP_TYPE heap,
                        D3D12_RESOURCE_STATES state, bool uav = false) {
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
}

void replay_dxr(ID3D12Device* dev, bool required) {
    D3D12_FEATURE_DATA_D3D12_OPTIONS5 options{};
    CHECK(dev->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS5, &options, sizeof(options)));
    if (options.RaytracingTier == D3D12_RAYTRACING_TIER_NOT_SUPPORTED) {
        if (required) throw std::runtime_error("WARP DXR unavailable");
        puts("DXR replay skipped: WARP ray tracing unavailable");
        return;
    }
    ComPtr<ID3D12Device5> dxr;
    CHECK(dev->QueryInterface(IID_PPV_ARGS(&dxr)));
    Lane lane;
    lane.init(dev, D3D12_COMMAND_LIST_TYPE_DIRECT);
    ComPtr<ID3D12GraphicsCommandList4> cmd;
    CHECK(lane.cmd.As(&cmd));
    ComPtr<ID3D12Fence> fence;
    CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, IID_PPV_ARGS(&fence)));
    auto submit = [&](UINT64 value) {
        lane.submit(fence.Get(), value);
        HANDLE ready = CreateEvent(nullptr, FALSE, FALSE, nullptr);
        if (!ready) throw std::runtime_error("DXR fence event");
        const HRESULT armed = fence->SetEventOnCompletion(value, ready);
        const DWORD waited = SUCCEEDED(armed) ? WaitForSingleObject(ready, 30000) : WAIT_FAILED;
        CloseHandle(ready);
        CHECK(armed);
        CHECK(dev->GetDeviceRemovedReason());
        if (waited != WAIT_OBJECT_0 || fence->GetCompletedValue() < value)
            throw std::runtime_error("DXR fence timeout");
        CHECK(lane.alloc->Reset());
        CHECK(lane.cmd->Reset(lane.alloc.Get(), nullptr));
    };
    constexpr unsigned vertexCount = 3 * 128;
    std::vector<float> positions(vertexCount * 3 * 2);
    for (unsigned pose = 0; pose < 2; ++pose) {
        for (unsigned t = 0; t < vertexCount / 3; ++t) {
            const float x = float(t % 16) * 2.f;
            const float y = float(t / 16) * 2.f;
            const float z = float(pose);
            const float triangle[] = {x, y, z, x + 1.f, y, z, x, y + 1.f, z};
            memcpy(positions.data() + pose * vertexCount * 3 + t * 9, triangle, sizeof(triangle));
        }
    }
    auto vertices = committed_buffer(dev, positions.size() * sizeof(float), D3D12_HEAP_TYPE_UPLOAD,
                           D3D12_RESOURCE_STATE_GENERIC_READ);
    D3D12_RANGE none{};
    void* data = nullptr;
    CHECK(vertices->Map(0, &none, &data));
    memcpy(data, positions.data(), positions.size() * sizeof(float));
    vertices->Unmap(0, nullptr);

    D3D12_RAYTRACING_GEOMETRY_DESC geometry{};
    geometry.Type = D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES;
    geometry.Flags = D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE;
    geometry.Triangles.VertexFormat = DXGI_FORMAT_R32G32B32_FLOAT;
    geometry.Triangles.VertexCount = vertexCount;
    geometry.Triangles.VertexBuffer = {vertices->GetGPUVirtualAddress(), 3 * sizeof(float)};
    D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC build{};
    build.Inputs.Type = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL;
    build.Inputs.DescsLayout = D3D12_ELEMENTS_LAYOUT_ARRAY;
    build.Inputs.NumDescs = 1;
    build.Inputs.pGeometryDescs = &geometry;
    const auto flags = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE |
                       D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_COMPACTION;
    build.Inputs.Flags = flags;
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO sizes{};
    dxr->GetRaytracingAccelerationStructurePrebuildInfo(&build.Inputs, &sizes);
    printf("DXR tier=%u prebuild=%llu scratch=%llu update_scratch=%llu\n",
           unsigned(options.RaytracingTier), sizes.ResultDataMaxSizeInBytes,
           sizes.ScratchDataSizeInBytes, sizes.UpdateScratchDataSizeInBytes);
    if (!sizes.ResultDataMaxSizeInBytes)
        throw std::runtime_error("invalid DXR prebuild sizes");
    auto asBuffer = [&](UINT64 bytes) {
        return committed_buffer(dev, bytes, D3D12_HEAP_TYPE_DEFAULT,
                      D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE, true);
    };
    auto original = asBuffer(sizes.ResultDataMaxSizeInBytes);
    auto bounded = asBuffer(sizes.ResultDataMaxSizeInBytes);
    auto scratch = committed_buffer(dev, sizes.ScratchDataSizeInBytes > sizes.UpdateScratchDataSizeInBytes
                              ? sizes.ScratchDataSizeInBytes : sizes.UpdateScratchDataSizeInBytes,
                          D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_COMMON, true);
    auto post = committed_buffer(dev, 4 * sizeof(UINT64), D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_COMMON, true);
    auto readback = committed_buffer(dev, 4 * sizeof(UINT64), D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC query{
        post->GetGPUVirtualAddress(), D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_COMPACTED_SIZE
    };
    auto uav = [&](ID3D12Resource* resource) {
        D3D12_RESOURCE_BARRIER barrier{};
        barrier.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV;
        barrier.UAV.pResource = resource;
        cmd->ResourceBarrier(1, &barrier);
    };
    auto readSizes = [&](UINT64 value, UINT64 (&reportedSizes)[4]) {
        auto toRead = transition(post.Get(), D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
        cmd->ResourceBarrier(1, &toRead);
        cmd->CopyResource(readback.Get(), post.Get());
        auto toWrite = transition(post.Get(), D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        cmd->ResourceBarrier(1, &toWrite);
        submit(value);
        CHECK(readback->Map(0, nullptr, &data));
        memcpy(reportedSizes, data, sizeof(reportedSizes));
        readback->Unmap(0, &none);
    };
    D3D12_RESOURCE_BARRIER prepare[] = {
        transition(scratch.Get(), D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
        transition(post.Get(), D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)
    };
    cmd->ResourceBarrier(_countof(prepare), prepare);
    build.DestAccelerationStructureData = original->GetGPUVirtualAddress();
    build.ScratchAccelerationStructureData = scratch->GetGPUVirtualAddress();
    cmd->BuildRaytracingAccelerationStructure(&build, 1, &query);
    uav(original.Get());
    uav(scratch.Get());
    UINT64 reported[4]{};
    readSizes(1, reported);
    const UINT64 initialSize = reported[0];
    if (!initialSize || initialSize > sizes.ResultDataMaxSizeInBytes)
        throw std::runtime_error("invalid initial DXR compacted size");

    build.Inputs.Flags = flags | D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE;
    build.SourceAccelerationStructureData = build.DestAccelerationStructureData;
    geometry.Triangles.VertexBuffer.StartAddress += vertexCount * 3 * sizeof(float);
    query.DestBuffer += sizeof(UINT64);
    cmd->BuildRaytracingAccelerationStructure(&build, 1, &query);
    uav(original.Get());
    uav(scratch.Get());
    const auto originalAddress = original->GetGPUVirtualAddress();
    const auto boundedAddress = bounded->GetGPUVirtualAddress();
    // The CPU has the initial size only. The refit, its query and compaction
    // all execute on the GPU before the CPU reads the refit's size.
    const auto compact = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_COMPACT;
    cmd->CopyRaytracingAccelerationStructure(boundedAddress, originalAddress, compact);
    uav(bounded.Get());
    query.InfoType = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_CURRENT_SIZE;
    query.DestBuffer += sizeof(UINT64);
    cmd->EmitRaytracingAccelerationStructurePostbuildInfo(&query, 1, &boundedAddress);
    readSizes(2, reported);
    const UINT64 refitSize = reported[1];
    if (!refitSize || refitSize > sizes.ResultDataMaxSizeInBytes || reported[2] != refitSize)
        throw std::runtime_error("DXR compaction did not match the refit size");

    auto cloned = asBuffer(sizes.ResultDataMaxSizeInBytes);
    const auto clonedAddress = cloned->GetGPUVirtualAddress();
    build.DestAccelerationStructureData = build.SourceAccelerationStructureData = boundedAddress;
    geometry.Triangles.VertexBuffer.StartAddress = vertices->GetGPUVirtualAddress();
    cmd->BuildRaytracingAccelerationStructure(&build, 0, nullptr);
    uav(bounded.Get());
    uav(scratch.Get());
    cmd->CopyRaytracingAccelerationStructure(clonedAddress, boundedAddress,
                                            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_CLONE);
    uav(cloned.Get());
    query.DestBuffer += sizeof(UINT64);
    cmd->EmitRaytracingAccelerationStructurePostbuildInfo(&query, 1, &clonedAddress);

    // A static structure can use the exact compacted footprint.
    build.SourceAccelerationStructureData = 0;
    build.Inputs.Flags = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_COMPACTION;
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO staticSizes{};
    dxr->GetRaytracingAccelerationStructurePrebuildInfo(&build.Inputs, &staticSizes);
    if (!staticSizes.ResultDataMaxSizeInBytes || !staticSizes.ScratchDataSizeInBytes)
        throw std::runtime_error("invalid static DXR prebuild sizes");
    auto staticSource = asBuffer(staticSizes.ResultDataMaxSizeInBytes);
    auto staticScratch = committed_buffer(dev, staticSizes.ScratchDataSizeInBytes,
        D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_COMMON, true);
    auto staticScratchReady = transition(staticScratch.Get(), D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    cmd->ResourceBarrier(1, &staticScratchReady);
    const auto staticAddress = staticSource->GetGPUVirtualAddress();
    build.DestAccelerationStructureData = staticAddress;
    build.ScratchAccelerationStructureData = staticScratch->GetGPUVirtualAddress();
    query.InfoType = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_COMPACTED_SIZE;
    query.DestBuffer = post->GetGPUVirtualAddress();
    cmd->BuildRaytracingAccelerationStructure(&build, 1, &query);
    uav(staticSource.Get());
    readSizes(3, reported);
    const UINT64 staticSize = reported[0];
    const UINT64 cloneSize = reported[3];
    if (cloneSize != refitSize || !staticSize || staticSize > staticSizes.ResultDataMaxSizeInBytes)
        throw std::runtime_error("invalid refitted clone or static compacted size");
    auto exact = asBuffer(staticSize);
    const auto exactAddress = exact->GetGPUVirtualAddress();
    cmd->CopyRaytracingAccelerationStructure(exactAddress, staticAddress, compact);
    uav(exact.Get());
    query.InfoType = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_CURRENT_SIZE;
    cmd->EmitRaytracingAccelerationStructurePostbuildInfo(&query, 1, &exactAddress);
    readSizes(4, reported);
    if (reported[0] != staticSize)
        throw std::runtime_error("static DXR compaction did not match its query");
    printf("DXR build=%llu refit=%llu reserve=%llu cloned=%llu static=%llu\n",
           initialSize, refitSize, sizes.ResultDataMaxSizeInBytes, cloneSize, reported[0]);
}

UINT64 validation_warnings(ID3D12InfoQueue* info) {
    UINT64 warnings = 0;
    if (info) for (UINT64 i = 0; i < info->GetNumStoredMessages(); ++i) {
        SIZE_T bytes = 0;
        CHECK(info->GetMessage(i, nullptr, &bytes));
        std::vector<char> storage(bytes);
        auto message = reinterpret_cast<D3D12_MESSAGE*>(storage.data());
        CHECK(info->GetMessage(i, message, &bytes));
        // Query the same capability API as the shipping runtime under Agility 620.
        if (message->Severity == D3D12_MESSAGE_SEVERITY_WARNING &&
            strstr(message->pDescription, "ID3D12Device::CheckFeatureSupport is superseded by ID3D12Device16::CheckFeatureSupport1"))
            continue;
        if (message->Severity <= D3D12_MESSAGE_SEVERITY_WARNING && warnings++ < 5)
            fprintf(stderr, "%s\n", message->pDescription);
    }
    return warnings;
}

static void print_adapter(UINT index, IDXGIAdapter1* adapter) {
    DXGI_ADAPTER_DESC1 desc{};
    CHECK(adapter->GetDesc1(&desc));
    printf("adapter=%u vendor=0x%04x device=0x%04x software=%u local_mib=%llu\n",
        index, desc.VendorId, desc.DeviceId,
        unsigned((desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) != 0),
        static_cast<unsigned long long>(desc.DedicatedVideoMemory >> 20));
}

static void probe_buffer(ID3D12Device* dev, const char* label,
    D3D12_HEAP_PROPERTIES properties, bool uav, UINT64 mib = 4) {
    const size_t bytes = static_cast<size_t>(mib << 20);
    D3D12_RESOURCE_DESC desc{};
    desc.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
    desc.Width = bytes;
    desc.Height = desc.DepthOrArraySize = desc.MipLevels = 1;
    desc.SampleDesc.Count = 1;
    desc.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    Buffer buffer;
    if (uav) {
        D3D12_HEAP_DESC heapDesc{};
        heapDesc.SizeInBytes = bytes;
        heapDesc.Properties = properties;
        heapDesc.Flags = D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS;
        ComPtr<ID3D12Heap> heap;
        HRESULT allocation = dev->CreateHeap(&heapDesc, IID_PPV_ARGS(&heap));
        printf("%s heap=0x%08lx\n", label, allocation);
        if (FAILED(allocation)) return;
        desc.Flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
        allocation = dev->CreatePlacedResource(heap.Get(), 0, &desc, D3D12_RESOURCE_STATE_COMMON,
            nullptr, IID_PPV_ARGS(&buffer));
        printf("%s placed=0x%08lx\n", label, allocation);
        if (FAILED(allocation)) return;
        // Keep the placed heap alive until its resource is released.
        const D3D12_RANGE empty{};
        void* data = nullptr;
        allocation = buffer->Map(0, &empty, &data);
        printf("%s map=0x%08lx pointer=%u\n", label, allocation, unsigned(data != nullptr));
        if (SUCCEEDED(allocation)) buffer->Unmap(0, &empty);
        buffer.Reset();
        return;
    }
    const auto state = properties.Type == D3D12_HEAP_TYPE_GPU_UPLOAD ?
        D3D12_RESOURCE_STATE_COMMON : D3D12_RESOURCE_STATE_GENERIC_READ;
    HRESULT allocation = dev->CreateCommittedResource(&properties, D3D12_HEAP_FLAG_NONE, &desc,
        state, nullptr, IID_PPV_ARGS(&buffer));
    printf("%s committed=0x%08lx\n", label, allocation);
    if (FAILED(allocation)) {
        if (properties.Type == D3D12_HEAP_TYPE_UPLOAD) CHECK(allocation);
        return;
    }
    const D3D12_RANGE empty{};
    void* data = nullptr;
    allocation = buffer->Map(0, &empty, &data);
    printf("%s map=0x%08lx pointer=%u\n", label, allocation, unsigned(data != nullptr));
    if (FAILED(allocation)) {
        if (properties.Type == D3D12_HEAP_TYPE_UPLOAD) CHECK(allocation);
        return;
    }
    if (!data) throw std::runtime_error("upload mapping returned a null pointer");
    std::vector<uint32_t> source(bytes / sizeof(uint32_t));
    std::mt19937 generator(0x29);
    for (auto& word : source) word = generator();
    memcpy(data, source.data(), bytes);
    _mm_sfence();
    constexpr unsigned rounds = 32;
    const auto start = std::chrono::steady_clock::now();
    for (unsigned i = 0; i < rounds; ++i) {
        source.front() = i;
        memcpy(data, source.data(), bytes);
        _mm_sfence();
    }
    const double seconds = std::chrono::duration<double>(std::chrono::steady_clock::now() - start).count();
    const D3D12_RANGE written{0, bytes};
    buffer->Unmap(0, &written);

    D3D12_HEAP_PROPERTIES readbackProperties{};
    readbackProperties.Type = D3D12_HEAP_TYPE_READBACK;
    Buffer readback;
    CHECK(dev->CreateCommittedResource(&readbackProperties, D3D12_HEAP_FLAG_NONE, &desc,
        D3D12_RESOURCE_STATE_COPY_DEST, nullptr, IID_PPV_ARGS(&readback)));
    Lane copy;
    copy.init(dev, D3D12_COMMAND_LIST_TYPE_COPY);
    copy.cmd->CopyBufferRegion(readback.Get(), 0, buffer.Get(), 0, bytes);
    CHECK(copy.cmd->Close());
    ComPtr<ID3D12Fence> fence;
    CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, IID_PPV_ARGS(&fence)));
    ID3D12CommandList* lists[] = {copy.cmd.Get()};
    copy.queue->ExecuteCommandLists(1, lists);
    CHECK(copy.queue->Signal(fence.Get(), 1));
    HANDLE event = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    if (!event) throw std::runtime_error("upload probe event creation failed");
    const HRESULT armed = fence->SetEventOnCompletion(1, event);
    const DWORD status = SUCCEEDED(armed) ? WaitForSingleObject(event, 30000) : WAIT_FAILED;
    CloseHandle(event);
    CHECK(armed);
    if (status != WAIT_OBJECT_0) throw std::runtime_error("upload probe copy did not complete");
    CHECK(dev->GetDeviceRemovedReason());
    CHECK(readback->Map(0, &written, &data));
    const bool exact = memcmp(data, source.data(), bytes) == 0;
    readback->Unmap(0, &empty);
    printf("%s cpu_write_mib_s=%.1f readback_exact=%u\n",
        label, double((bytes * rounds) >> 20) / seconds, unsigned(exact));
    if (!exact) throw std::runtime_error("upload probe readback differs");
}

static void probe_adapter(ID3D12Device* dev, ID3D12InfoQueue* info, UINT64 uavMiB) {
    D3D12_FEATURE_DATA_ARCHITECTURE1 arch{};
    D3D12_FEATURE_DATA_D3D12_OPTIONS1 wave{};
    D3D12_FEATURE_DATA_D3D12_OPTIONS12 barriers{};
    D3D12_FEATURE_DATA_D3D12_OPTIONS16 upload{};
    const auto archResult = dev->CheckFeatureSupport(D3D12_FEATURE_ARCHITECTURE1, &arch, sizeof(arch));
    const auto waveResult = dev->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS1, &wave, sizeof(wave));
    const auto barrierResult = dev->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS12, &barriers, sizeof(barriers));
    const auto uploadResult = dev->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS16, &upload, sizeof(upload));
    printf("architecture=0x%08lx uma=%d coherent_uma=%d\n", archResult, arch.UMA, arch.CacheCoherentUMA);
    printf("wave=0x%08lx ops=%d min=%u max=%u\n", waveResult, wave.WaveOps, wave.WaveLaneCountMin, wave.WaveLaneCountMax);
    printf("options12=0x%08lx enhanced_barriers=%d\n", barrierResult, barriers.EnhancedBarriersSupported);
    printf("options16=0x%08lx gpu_upload=%d\n", uploadResult, upload.GPUUploadHeapSupported);
    D3D12_HEAP_PROPERTIES properties{};
    properties.Type = D3D12_HEAP_TYPE_UPLOAD;
    probe_buffer(dev, "system-upload", properties, false);
    const bool localUpload = SUCCEEDED(uploadResult) && upload.GPUUploadHeapSupported;
    properties.Type = D3D12_HEAP_TYPE_GPU_UPLOAD;
    if (localUpload) probe_buffer(dev, "gpu-upload", properties, false);
    if (info && validation_warnings(info)) throw std::runtime_error("upload copy triggered graphics validation");
    // A failed UAV allocation is a measured result. It may emit a validation message.
    printf("mapped_uav_mib=%llu\n", static_cast<unsigned long long>(uavMiB));
    if (localUpload) probe_buffer(dev, "gpu-upload-uav", properties, true, uavMiB);
    if (SUCCEEDED(archResult) && arch.UMA) {
        properties.Type = D3D12_HEAP_TYPE_CUSTOM;
        properties.CPUPageProperty = arch.CacheCoherentUMA ?
            D3D12_CPU_PAGE_PROPERTY_WRITE_BACK : D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE;
        properties.MemoryPoolPreference = D3D12_MEMORY_POOL_L0;
        probe_buffer(dev, "uma-uav", properties, true, uavMiB);
    }
    if (info) validation_warnings(info);
}

static int replay_closed_list(ID3D12Device* dev, ID3D12InfoQueue* info) {
    constexpr UINT rounds = 64, copies = 128, width = 64, height = 4;
    D3D12_RESOURCE_DESC desc{};
    desc.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
    desc.Width = width;
    desc.Height = height;
    desc.DepthOrArraySize = desc.MipLevels = 1;
    desc.Format = DXGI_FORMAT_R8_UNORM;
    desc.SampleDesc.Count = 1;
    auto texture = [&](D3D12_RESOURCE_STATES state) {
        D3D12_HEAP_PROPERTIES heap{};
        heap.Type = D3D12_HEAP_TYPE_DEFAULT;
        Buffer resource;
        CHECK(dev->CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, nullptr,
                                           IID_PPV_ARGS(&resource)));
        return resource;
    };
    Buffer sources[] = {texture(D3D12_RESOURCE_STATE_COPY_SOURCE), texture(D3D12_RESOURCE_STATE_COPY_SOURCE)};
    auto target = texture(D3D12_RESOURCE_STATE_COPY_DEST);
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT footprint{};
    UINT64 bytes = 0;
    dev->GetCopyableFootprints(&desc, 0, 1, 0, &footprint, nullptr, nullptr, &bytes);
    auto upload = committed_buffer(dev, bytes, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ);
    auto readback = committed_buffer(dev, bytes, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
    const D3D12_RANGE no_reads{}, read_all{0, static_cast<SIZE_T>(bytes)};
    D3D12_TEXTURE_COPY_LOCATION upload_copy{upload.Get(), D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT};
    D3D12_TEXTURE_COPY_LOCATION back_copy{readback.Get(), D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT};
    D3D12_TEXTURE_COPY_LOCATION target_copy{target.Get(), D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX};
    upload_copy.PlacedFootprint = back_copy.PlacedFootprint = footprint;
    size_t wrong_bytes = 0;

    auto run = [&](bool reuse) {
        Lane cached, staging, download, fallback;
        cached.init(dev, D3D12_COMMAND_LIST_TYPE_DIRECT);
        staging.init(dev, D3D12_COMMAND_LIST_TYPE_DIRECT);
        download.init(dev, D3D12_COMMAND_LIST_TYPE_DIRECT);
        fallback.init(dev, D3D12_COMMAND_LIST_TYPE_DIRECT);
        ComPtr<ID3D12Fence> fence, gate;
        CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, IID_PPV_ARGS(&fence)));
        CHECK(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, IID_PPV_ARGS(&gate)));
        auto execute = [&](const Lane& lane) {
            ID3D12CommandList* lists[] = {lane.cmd.Get()};
            cached.queue->ExecuteCommandLists(1, lists);
        };
        auto record = [&](const Lane& lane, ID3D12Resource* source) {
            for (UINT i = 0; i < copies; ++i) lane.cmd->CopyResource(target.Get(), source);
            CHECK(lane.cmd->Close());
        };
        auto reset = [](const Lane& lane) {
            CHECK(lane.alloc->Reset());
            CHECK(lane.cmd->Reset(lane.alloc.Get(), nullptr));
        };
        ID3D12Resource* binding = nullptr;
        UINT recordings = 0, recurrences_in_flight = 0;
        std::chrono::nanoseconds cpu{};
        for (UINT frame = 0; frame < rounds; ++frame) {
            auto* source = sources[frame >= rounds / 2].Get();
            const auto expected = [frame](UINT x, UINT y) { return static_cast<unsigned char>(x * 11 + y * 3 + frame * 7); };
            void* mapped = nullptr;
            CHECK(upload->Map(0, &no_reads, &mapped));
            for (UINT y = 0; y < height; ++y) for (UINT x = 0; x < width; ++x) {
                static_cast<unsigned char*>(mapped)[y * footprint.Footprint.RowPitch + x] = expected(x, y);
            }
            upload->Unmap(0, nullptr);
            if (frame) reset(staging);
            auto source_dest = transition(source, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST);
            auto source_read = transition(source, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
            D3D12_TEXTURE_COPY_LOCATION source_copy{source, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX};
            staging.cmd->ResourceBarrier(1, &source_dest);
            staging.cmd->CopyTextureRegion(&source_copy, 0, 0, 0, &upload_copy, nullptr);
            staging.cmd->ResourceBarrier(1, &source_read);
            CHECK(staging.cmd->Close());
            execute(staging);
            // A separate allocator/list handles the same key while its first execution is gated.
            const bool overlap = reuse && frame == 1;
            if (overlap) CHECK(cached.queue->Wait(gate.Get(), 1));
            const auto start = std::chrono::steady_clock::now();
            if (!reuse || binding != source) {
                if (binding) reset(cached);
                record(cached, source);
                binding = source;
                ++recordings;
            }
            execute(cached);
            CHECK(cached.queue->Signal(fence.Get(), frame * 2 + 1));
            cpu += std::chrono::steady_clock::now() - start;
            if (overlap) {
                if (fence->GetCompletedValue() >= frame * 2 + 1) throw std::runtime_error("closed-list gate did not hold");
                record(fallback, source);
                execute(fallback);
                ++recurrences_in_flight;
                CHECK(gate->Signal(1));
            }
            if (frame) reset(download);
            auto target_read = transition(target.Get(), D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
            auto target_dest = transition(target.Get(), D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST);
            download.cmd->ResourceBarrier(1, &target_read);
            download.cmd->CopyTextureRegion(&back_copy, 0, 0, 0, &target_copy, nullptr);
            download.cmd->ResourceBarrier(1, &target_dest);
            CHECK(download.cmd->Close());
            execute(download);
            const UINT64 finished = frame * 2 + 2;
            CHECK(cached.queue->Signal(fence.Get(), finished));
            const HANDLE done = CreateEventW(nullptr, FALSE, FALSE, nullptr);
            if (!done) throw std::runtime_error("closed list event");
            const auto armed = fence->SetEventOnCompletion(finished, done);
            const auto waited = SUCCEEDED(armed) ? WaitForSingleObject(done, 30000) : WAIT_FAILED;
            CloseHandle(done);
            CHECK(armed);
            CHECK(dev->GetDeviceRemovedReason());
            if (waited != WAIT_OBJECT_0 || fence->GetCompletedValue() < finished) throw std::runtime_error("closed list fence");
            CHECK(readback->Map(0, &read_all, &mapped));
            for (UINT y = 0; y < height; ++y) for (UINT x = 0; x < width; ++x) {
                wrong_bytes += static_cast<const unsigned char*>(mapped)[y * footprint.Footprint.RowPitch + x] != expected(x, y);
            }
            readback->Unmap(0, &no_reads);
        }
        if (recordings != (reuse ? 2 : rounds) || recurrences_in_flight != UINT(reuse)) throw std::runtime_error("closed list record count");
        printf("closed_texture_list reuse=%d recordings=%u in_flight_fallback=%u copies=%u cpu_us_per_submit=%.2f\n",
               reuse, recordings, recurrences_in_flight, copies, std::chrono::duration<double, std::micro>(cpu).count() / rounds);
    };
    run(false);
    run(true);
    const auto warnings = validation_warnings(info);
    printf("closed_texture_list differing_bytes=%zu warnings_or_errors=%llu\n", wrong_bytes, warnings);
    return wrong_bytes || warnings ? 1 : 0;
}

static unsigned long numeric_argument(const char* argument) {
    const std::string value = argument;
    if (value.empty() || value.find_first_not_of("0123456789") != std::string::npos)
        throw std::runtime_error("expected an unsigned integer argument");
    return std::stoul(value);
}

int main(int argc, char** argv) try {
    bool validate = !(argc > 1 && std::string(argv[1]) == "--no-debug");
    if (!validate) { argc--; argv++; }
    ComPtr<IDXGIFactory4> factory;
    CHECK(CreateDXGIFactory2(0, IID_PPV_ARGS(&factory)));
    if (argc == 2 && std::string(argv[1]) == "--list-adapters") {
        for (UINT i = 0;; ++i) {
            ComPtr<IDXGIAdapter1> adapter;
            const HRESULT enumerated = factory->EnumAdapters1(i, &adapter);
            if (enumerated == DXGI_ERROR_NOT_FOUND) break;
            CHECK(enumerated);
            print_adapter(i, adapter.Get());
        }
        return 0;
    }
    ComPtr<IDXGIAdapter1> adapter;
    const bool explicitAdapter = argc > 2 && std::string(argv[1]) == "--adapter";
    if (explicitAdapter) {
        const auto index = numeric_argument(argv[2]);
        CHECK(factory->EnumAdapters1(index, &adapter));
        print_adapter(index, adapter.Get());
        argc -= 2;
        argv += 2;
    } else {
        CHECK(factory->EnumWarpAdapter(IID_PPV_ARGS(&adapter)));
    }
    const bool capabilities = (argc == 2 || argc == 3) && std::string(argv[1]) == "--probe-adapter";
    const auto uavMiB = capabilities && argc == 3 ? numeric_argument(argv[2]) : 4;
    if (uavMiB < 1 || uavMiB > 1024) throw std::runtime_error("mapped heap size must be 1-1024 MiB");
    bool negative = argc==2 && std::string(argv[1])=="--negative";
    const bool dxrOnly = argc==2 && std::string(argv[1])=="--dxr";
    const bool probeWindow = argc==2 && std::string(argv[1])=="--present";
    const bool invalidHandoff = argc==2 && std::string(argv[1])=="--invalid-handoff";
    const bool closedList = argc == 2 && std::string(argv[1]) == "--closed-list";
    if (invalidHandoff && !validate) throw std::runtime_error("handoff control requires validation");
    if (!dxrOnly && !negative && !probeWindow && !invalidHandoff && !closedList && !capabilities && argc != 1 && argc != 5) throw std::runtime_error("expected reference.dxil candidate.dxil input.bin expected.bin");
    ComPtr<ID3D12Debug1> debug;
    if (validate) {
        CHECK(D3D12GetDebugInterface(IID_PPV_ARGS(&debug)));
        debug->EnableDebugLayer();
        debug->SetEnableGPUBasedValidation(TRUE);
        debug->SetEnableSynchronizedCommandQueueValidation(TRUE);
    }
    ComPtr<ID3D12Device> dev;
    CHECK(D3D12CreateDevice(adapter.Get(), explicitAdapter ? D3D_FEATURE_LEVEL_12_0 : D3D_FEATURE_LEVEL_11_0, IID_PPV_ARGS(&dev)));
    ComPtr<ID3D12InfoQueue> info;
    if (validate) CHECK(dev.As(&info));
    if (closedList) return replay_closed_list(dev.Get(), info.Get());
    if (capabilities) {
#ifdef DAIRI_AGILITY_VERSION
        printf("agility_sdk=%u\n", D3D12SDKVersion);
#else
        puts("agility_sdk=inbox");
#endif
        probe_adapter(dev.Get(), info.Get(), uavMiB);
        return 0;
    }
    if (argc==5 && std::string(argv[1])=="--raster-pair") return raster_pair(dev.Get(),info.Get(),argv+2);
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
    auto buffer = [&](size_t size, D3D12_HEAP_TYPE heap, D3D12_RESOURCE_STATES state, bool uav = false) {
        return committed_buffer(dev.Get(), size, heap, state, uav);
    };
    if (!negative && !probeWindow && !invalidHandoff && argc != 5) replay_dxr(dev.Get(), dxrOnly);
    if (dxrOnly) {
        const auto warnings = validation_warnings(info.Get());
        printf("DXR validation=%d warnings_or_errors=%llu\n", validate, warnings);
        return warnings ? 1 : 0;
    }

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
    // Explicit shader pairs in retail mode get an A/B/B/A GPU timestamp
    // comparison. Validation runs retain their original two dispatches.
    const bool timePair = argc == 5 && !validate;
    ComPtr<ID3D12QueryHeap> timestamps;
    Buffer timingReadback;
    UINT64 tickFrequency = 0;
    if (timePair) {
        D3D12_QUERY_HEAP_DESC query{};
        query.Type = D3D12_QUERY_HEAP_TYPE_TIMESTAMP;
        query.Count = 8;
        CHECK(dev->CreateQueryHeap(&query, IID_PPV_ARGS(&timestamps)));
        timingReadback = buffer(8 * sizeof(UINT64), D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
        CHECK(compute.queue->GetTimestampFrequency(&tickFrequency));
    }
    const int order[] = {0, 1, 1, 0};
    for (unsigned sample = 0; sample < (timePair ? 4u : 2u); ++sample) {
        const int i = order[sample];
        cmd->SetPipelineState(states[i].Get());
        cmd->SetComputeRootUnorderedAccessView(1,out[i]->GetGPUVirtualAddress());
        if (timePair) cmd->EndQuery(timestamps.Get(), D3D12_QUERY_TYPE_TIMESTAMP, sample * 2);
        cmd->Dispatch((words+63)/64,1,1);
        if (timePair) {
            cmd->EndQuery(timestamps.Get(), D3D12_QUERY_TYPE_TIMESTAMP, sample * 2 + 1);
            D3D12_RESOURCE_BARRIER reuse{};
            reuse.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV;
            reuse.UAV.pResource = out[i].Get();
            cmd->ResourceBarrier(1, &reuse);
        }
    }
    if (timePair) cmd->ResolveQueryData(timestamps.Get(), D3D12_QUERY_TYPE_TIMESTAMP, 0, 8, timingReadback.Get(), 0);
    D3D12_RESOURCE_BARRIER barriers[2] = {
        transition(out[0].Get(), D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON),
        transition(out[1].Get(), D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON)
    };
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
    if (timePair) {
        D3D12_RANGE range{0, 8 * sizeof(UINT64)};
        CHECK(timingReadback->Map(0, &range, &mapped));
        const auto ticks = static_cast<const UINT64*>(mapped);
        const double us = 1e6 / static_cast<double>(tickFrequency);
        const double reference = ((ticks[1] - ticks[0]) + (ticks[7] - ticks[6])) * us / 2;
        const double candidate = ((ticks[3] - ticks[2]) + (ticks[5] - ticks[4])) * us / 2;
        timingReadback->Unmap(0, &none);
        printf("shader pair GPU reference_us=%.2f candidate_us=%.2f\n", reference, candidate);
    }
    // Replay 28 generations, nine or ten lists per side. Never overwrite a
    // mapped stripe before the GPU has consumed the previous generation.
    constexpr unsigned generations=28, bytes=4096;
    auto scratch=buffer(bytes,D3D12_HEAP_TYPE_DEFAULT,D3D12_RESOURCE_STATE_COMMON);
    auto results=buffer(bytes*generations,D3D12_HEAP_TYPE_READBACK,D3D12_RESOURCE_STATE_COPY_DEST);
    D3D12_FEATURE_DATA_D3D12_OPTIONS16 uploadOptions{};
    const bool cardRing = SUCCEEDED(dev->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS16, &uploadOptions, sizeof(uploadOptions)))
        && uploadOptions.GPUUploadHeapSupported;
    auto ring = buffer(bytes * 2, cardRing ? D3D12_HEAP_TYPE_GPU_UPLOAD : D3D12_HEAP_TYPE_UPLOAD,
                       cardRing ? D3D12_RESOURCE_STATE_COMMON : D3D12_RESOURCE_STATE_GENERIC_READ);
    CHECK(ring->Map(0,&none,&mapped));
    auto wait_cpu=[&](UINT64 v){
        HANDLE h=CreateEvent(nullptr,FALSE,FALSE,nullptr);
        if(!h) throw std::runtime_error("ring event");
        CHECK(fence->SetEventOnCompletion(v,h));
        auto waitStatus=WaitForSingleObject(h,30000);
        CloseHandle(h);
        CHECK(dev->GetDeviceRemovedReason());
        if(waitStatus!=WAIT_OBJECT_0||fence->GetCompletedValue()<v) throw std::runtime_error("ring timeout");
    };
    std::vector<ComPtr<ID3D12GraphicsCommandList>> retained;
    UINT64 retire[2]{};
    unsigned calls=0;
    for(unsigned g=0;g<generations;g++){
        unsigned slot=g%2;
        if(retire[slot]) wait_cpu(retire[slot]);
        memset(static_cast<char*>(mapped)+slot*bytes,g+1,bytes);
        for(unsigned side=0;side<2;side++){
            auto& lane=side?compute:producer;
            UINT64 prior=3+g*2+side;
            CHECK(lane.queue->Wait(fence.Get(),prior));
            unsigned count=9+(g<4);
            ID3D12CommandList* group[10]{};
            for(unsigned n=0;n<count;n++){
                ComPtr<ID3D12GraphicsCommandList> list;
                CHECK(dev->CreateCommandList(0,lane.queue->GetDesc().Type,lane.alloc.Get(),nullptr,IID_PPV_ARGS(&list)));
                unsigned at=(bytes/4*n/count)*4, end=(bytes/4*(n+1)/count)*4;
                if(side) list->CopyBufferRegion(results.Get(),g*bytes+at,scratch.Get(),at,end-at);
                else list->CopyBufferRegion(scratch.Get(),at,ring.Get(),slot*bytes+at,end-at);
                CHECK(list->Close());
                group[n]=list.Get();
                retained.push_back(std::move(list));
            }
            lane.queue->ExecuteCommandLists(count,group);
            calls++;
            CHECK(lane.queue->Signal(fence.Get(),prior+1));
            // The upload source is dead immediately after its copy, independently
            // of any later work that reads the default-heap destination.
            if(!side) retire[slot]=prior+1;
        }
    }
    wait_cpu(3+2*generations);
    ring->Unmap(0,nullptr);
    CHECK(results->Map(0,nullptr,&mapped));
    unsigned ringBad=0;
    for(unsigned n=0;n<bytes*generations;n++) ringBad+=static_cast<unsigned char*>(mapped)[n]!=n/bytes+1;
    results->Unmap(0,&none);
    printf("ring gpu_upload=%d generations=%u lists=%zu executes=%u differing_bytes=%u\n",
           cardRing,generations,retained.size(),calls,ringBad);
    if(ringBad || retained.size()!=512 || calls!=56) throw std::runtime_error("ring replay failed");
    D3D12_FEATURE_DATA_D3D12_OPTIONS12 options{};
    CHECK(dev->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS12,&options,sizeof(options)));
    if(!options.EnhancedBarriersSupported) throw std::runtime_error("enhanced barriers unavailable");
    Lane textureLane, computeTextures;
    computeTextures.init(dev.Get(),D3D12_COMMAND_LIST_TYPE_COMPUTE);
    textureLane.init(dev.Get(),D3D12_COMMAND_LIST_TYPE_DIRECT);
    D3D12_HEAP_PROPERTIES heap{};
    heap.Type=D3D12_HEAP_TYPE_DEFAULT;
    D3D12_RESOURCE_DESC desc{};
    desc.Dimension=D3D12_RESOURCE_DIMENSION_TEXTURE2D;
    desc.Width=16;
    desc.Height=16;
    desc.DepthOrArraySize=desc.MipLevels=1;
    desc.Format=DXGI_FORMAT_R8_UNORM;
    desc.SampleDesc.Count=1;
    Buffer textures[2];
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT footprint{};
    UINT64 footprintBytes=0;
    dev->GetCopyableFootprints(&desc,0,1,0,&footprint,nullptr,nullptr,&footprintBytes);
    auto stride=(footprintBytes+511)&~511ull;
    auto textureInput=buffer(stride*2,D3D12_HEAP_TYPE_UPLOAD,D3D12_RESOURCE_STATE_GENERIC_READ);
    auto textureOutput=buffer(stride*2,D3D12_HEAP_TYPE_READBACK,D3D12_RESOURCE_STATE_COPY_DEST);
    for(unsigned pass=0;pass<3;pass++){
        const bool handoff=pass==2;
        if(handoff){
            CHECK(textureLane.alloc->Reset());
            CHECK(textureLane.cmd->Reset(textureLane.alloc.Get(),nullptr));
            CHECK(computeTextures.alloc->Reset());
            CHECK(computeTextures.cmd->Reset(computeTextures.alloc.Get(),nullptr));
        }
        CHECK(textureInput->Map(0,&none,&mapped));
        memset(mapped,29+pass,stride);
        memset(static_cast<char*>(mapped)+stride,137+pass,stride);
        textureInput->Unmap(0,nullptr);
        auto& lane=pass==1?computeTextures:textureLane;
        auto dest=pass==1?D3D12_BARRIER_LAYOUT_COMPUTE_QUEUE_COPY_DEST:D3D12_BARRIER_LAYOUT_COPY_DEST;
        auto source=pass==1?D3D12_BARRIER_LAYOUT_COMPUTE_QUEUE_COPY_SOURCE:D3D12_BARRIER_LAYOUT_COPY_SOURCE;
        if(handoff && invalidHandoff) dest=D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_COPY_DEST;
        ComPtr<ID3D12GraphicsCommandList7> enhanced;
        CHECK(lane.cmd.As(&enhanced));
        D3D12_TEXTURE_BARRIER transitions[2]{};
        const bool arraySlices=pass==0;
        D3D12_RESOURCE_DESC pairDesc=desc;
        pairDesc.DepthOrArraySize=arraySlices?2:1;
        for(unsigned i=0;i<2;i++){
            if(arraySlices && i) textures[i]=textures[0];
            else {
                textures[i].Reset();
                CHECK(dev->CreateCommittedResource(&heap,D3D12_HEAP_FLAG_NONE,&pairDesc,
                    D3D12_RESOURCE_STATE_COMMON,nullptr,IID_PPV_ARGS(&textures[i])));
            }
            transitions[i]={D3D12_BARRIER_SYNC_NONE,D3D12_BARRIER_SYNC_COPY,
                D3D12_BARRIER_ACCESS_NO_ACCESS,D3D12_BARRIER_ACCESS_COPY_DEST,
                D3D12_BARRIER_LAYOUT_COMMON,dest,textures[i].Get(),{0xffffffffu,0,0,0,0,0}};
            if(arraySlices) transitions[i].Subresources={0,1,i,1,0,1};
        }
        D3D12_BARRIER_GROUP group{};
        group.Type=D3D12_BARRIER_TYPE_TEXTURE;
        group.NumBarriers=2;
        group.pTextureBarriers=transitions;
        enhanced->Barrier(1,&group);
        auto copy_texture=[&](Buffer& host,unsigned i,bool uploadTexture){
            D3D12_TEXTURE_COPY_LOCATION memory{};
            memory.pResource=host.Get();
            memory.Type=D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
            memory.PlacedFootprint=footprint;
            memory.PlacedFootprint.Offset=i*stride;
            D3D12_TEXTURE_COPY_LOCATION texture{};
            texture.pResource=textures[i].Get();
            texture.Type=D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
            texture.SubresourceIndex=arraySlices?i:0;
            if(uploadTexture) enhanced->CopyTextureRegion(&texture,0,0,0,&memory,nullptr);
            else enhanced->CopyTextureRegion(&memory,0,0,0,&texture,nullptr);
        };
        for(unsigned i=0;i<2;i++) copy_texture(textureInput,i,true);
        const UINT64 stage=4+2*generations+pass;
        if(handoff){
            lane.submit(fence.Get(),stage);
            CHECK(computeTextures.queue->Wait(fence.Get(),stage));
            CHECK(computeTextures.cmd.As(&enhanced));
        }
        for(auto& barrier : transitions){
            barrier.SyncBefore=handoff?D3D12_BARRIER_SYNC_NONE:D3D12_BARRIER_SYNC_COPY;
            barrier.AccessBefore=handoff?D3D12_BARRIER_ACCESS_NO_ACCESS:D3D12_BARRIER_ACCESS_COPY_DEST;
            barrier.AccessAfter=D3D12_BARRIER_ACCESS_COPY_SOURCE;
            barrier.LayoutBefore=handoff && invalidHandoff?D3D12_BARRIER_LAYOUT_COMPUTE_QUEUE_COPY_DEST:dest;
            barrier.LayoutAfter=source;
        }
        enhanced->Barrier(1,&group);
        for(unsigned i=0;i<2;i++) copy_texture(textureOutput,i,false);
        (handoff?computeTextures:lane).submit(fence.Get(),stage+(handoff?1:0));
        wait_cpu(stage+(handoff?1:0));
        if(handoff && invalidHandoff){
            unsigned layoutErrors=0;
            for(UINT64 i=0;i<info->GetNumStoredMessages();i++){
                SIZE_T size=0;
                CHECK(info->GetMessage(i,nullptr,&size));
                std::vector<char> storage(size);
                auto msg=reinterpret_cast<D3D12_MESSAGE*>(storage.data());
                CHECK(info->GetMessage(i,msg,&size));
                if(msg->Severity<=D3D12_MESSAGE_SEVERITY_ERROR
                    && strstr(msg->pDescription,"does not match expected layout")
                    && strstr(msg->pDescription,"D3D12_BARRIER_LAYOUT_COMPUTE_QUEUE_COPY_DEST")
                    && strstr(msg->pDescription,"D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_COPY_DEST")){
                    if(layoutErrors++<2) printf("%s\n",msg->pDescription);
                }
            }
            printf("old cross-queue handoff layout errors=%u\n",layoutErrors);
            return layoutErrors==2?0:1;
        }
        CHECK(textureOutput->Map(0,nullptr,&mapped));
        unsigned texBad=0;
        for(unsigned i=0;i<2;i++) for(unsigned row=0;row<16;row++) for(unsigned col=0;col<16;col++){
            auto offset=i*stride+row*footprint.Footprint.RowPitch+col;
            texBad+=static_cast<unsigned char*>(mapped)[offset]!=(i?137:29)+pass;
        }
        textureOutput->Unmap(0,&none);
        printf("enhanced %s textures=2 calls=2 barriers=4 differing_bytes=%u\n",handoff?"direct-to-compute":(pass?"compute":"direct-array-slices"),texBad);
        if(texBad) throw std::runtime_error("enhanced barrier replay failed");
    }
    // Exercise an actual 640x360 graphics pipeline, render target and readback.
    // The two fixture pixel programs have the same integer result for each pixel.
    // The CPU populates a placed UAV heap directly. A disjoint GPU copy
    // shares that backing, and the compute shader sees both sets of bytes.
    if (argc!=5) {
        constexpr UINT mappedWords=64, chunk=65536;
        D3D12_HEAP_DESC mappedHeapDesc{};
        mappedHeapDesc.SizeInBytes=2*chunk;
        mappedHeapDesc.Properties.Type=D3D12_HEAP_TYPE_CUSTOM;
        D3D12_FEATURE_DATA_ARCHITECTURE1 architecture{};
        CHECK(dev->CheckFeatureSupport(D3D12_FEATURE_ARCHITECTURE1,&architecture,sizeof(architecture)));
        mappedHeapDesc.Properties.CPUPageProperty=architecture.CacheCoherentUMA
            ?D3D12_CPU_PAGE_PROPERTY_WRITE_BACK:D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE;
        mappedHeapDesc.Properties.MemoryPoolPreference=D3D12_MEMORY_POOL_L0;
        if (explicitAdapter && cardRing) {
            mappedHeapDesc.Properties.Type = D3D12_HEAP_TYPE_GPU_UPLOAD;
            mappedHeapDesc.Properties.CPUPageProperty = D3D12_CPU_PAGE_PROPERTY_UNKNOWN;
            mappedHeapDesc.Properties.MemoryPoolPreference = D3D12_MEMORY_POOL_UNKNOWN;
        }
        mappedHeapDesc.Flags=D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS;
        ComPtr<ID3D12Heap> mappedHeap;
        CHECK(dev->CreateHeap(&mappedHeapDesc,IID_PPV_ARGS(&mappedHeap)));
        D3D12_RESOURCE_DESC mappedDesc{};
        mappedDesc.Dimension=D3D12_RESOURCE_DIMENSION_BUFFER;
        mappedDesc.Width=chunk;
        mappedDesc.Height=mappedDesc.DepthOrArraySize=mappedDesc.MipLevels=1;
        mappedDesc.SampleDesc.Count=1;
        mappedDesc.Layout=D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
        mappedDesc.Flags=D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
        Buffer mappedInput,mappedOutput;
        CHECK(dev->CreatePlacedResource(mappedHeap.Get(),0,&mappedDesc,D3D12_RESOURCE_STATE_COMMON,
            nullptr,IID_PPV_ARGS(&mappedInput)));
        CHECK(dev->CreatePlacedResource(mappedHeap.Get(),chunk,&mappedDesc,D3D12_RESOURCE_STATE_COMMON,
            nullptr,IID_PPV_ARGS(&mappedOutput)));
        void* cpu=nullptr;
        CHECK(mappedInput->Map(0,&none,&cpu));
        auto mappedResult=buffer(mappedWords*sizeof(UINT),D3D12_HEAP_TYPE_READBACK,D3D12_RESOURCE_STATE_COPY_DEST);
        Lane mappedLane;
        mappedLane.init(dev.Get(),D3D12_COMMAND_LIST_TYPE_COMPUTE);
        unsigned mappedBad=0;
        for (unsigned gen=0;gen<2;gen++) {
            if (gen) {
                CHECK(mappedLane.alloc->Reset());
                CHECK(mappedLane.cmd->Reset(mappedLane.alloc.Get(),nullptr));
            }
            std::vector<UINT> wanted(mappedWords);
            for (UINT i=0;i<mappedWords;i++) wanted[i]=0x54140306u+i+gen;
            memcpy(cpu,wanted.data(),(mappedWords-1)*sizeof(UINT));
            memcpy(&wanted.back(),input.data(),sizeof(UINT));
            MemoryBarrier();

            auto mappedCmd=mappedLane.cmd.Get();
            mappedCmd->CopyBufferRegion(mappedInput.Get(),(mappedWords-1)*sizeof(UINT),upload.Get(),0,sizeof(UINT));
            auto ready=transition(mappedInput.Get(),D3D12_RESOURCE_STATE_COPY_DEST,D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
            mappedCmd->ResourceBarrier(1,&ready);
            mappedCmd->SetComputeRootSignature(root.Get());
            mappedCmd->SetPipelineState(states[0].Get());
            mappedCmd->SetComputeRootShaderResourceView(0,mappedInput->GetGPUVirtualAddress());
            mappedCmd->SetComputeRootUnorderedAccessView(1,mappedOutput->GetGPUVirtualAddress());
            mappedCmd->SetComputeRoot32BitConstant(2,mappedWords,0);
            mappedCmd->Dispatch(1,1,1);
            auto done=transition(mappedOutput.Get(),D3D12_RESOURCE_STATE_UNORDERED_ACCESS,D3D12_RESOURCE_STATE_COPY_SOURCE);
            mappedCmd->ResourceBarrier(1,&done);
            mappedCmd->CopyBufferRegion(mappedResult.Get(),0,mappedOutput.Get(),0,mappedWords*sizeof(UINT));
            const UINT64 ticket=8+2*generations+gen;
            mappedLane.submit(fence.Get(),ticket);
            wait_cpu(ticket);
            CHECK(mappedResult->Map(0,nullptr,&mapped));
            for (UINT i=0;i<mappedWords;i++) mappedBad+=static_cast<UINT*>(mapped)[i]!=wanted[i];
            mappedResult->Unmap(0,&none);
        }
        mappedInput->Unmap(0,nullptr);
        printf("mapped UAV heap kind=%d generations=2 mixed_cpu_gpu_writes=2 differing_words=%u\n", mappedHeapDesc.Properties.Type, mappedBad);
        if (mappedBad) throw std::runtime_error("mapped UAV replay failed");
    }
    Lane graphics;
    graphics.init(dev.Get(),D3D12_COMMAND_LIST_TYPE_DIRECT);
    UINT64 graphicsFence=10+2*generations;
    auto compile=[](const char* code,const char* profile) {
        ComPtr<ID3DBlob> binary;
        CHECK(D3DCompile(code,strlen(code),nullptr,nullptr,nullptr,"main",profile,0,0,&binary,nullptr));
        return binary;
    };
    auto vs=compile("float4 main(uint id:SV_VertexID):SV_Position {"
        "return float4(id==1?3:-1,id==2?3:-1,0,1);}","vs_5_1");
    auto reference=compile("uint main(float4 p:SV_Position):SV_Target {"
        "uint v=(uint(p.x)+640u*uint(p.y))*2654435761u;"
        "return (v&65535u)|((v>>16)<<16);}","ps_5_1");
    auto candidate=compile("uint main(float4 p:SV_Position):SV_Target {"
        "return (uint(p.x)+640u*uint(p.y))*2654435761u;}","ps_5_1");
    D3D12_ROOT_SIGNATURE_DESC empty{};
    empty.Flags=D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT;
    CHECK(D3D12SerializeRootSignature(&empty,D3D_ROOT_SIGNATURE_VERSION_1,&sig,nullptr));
    ComPtr<ID3D12RootSignature> rasterRoot;
    CHECK(dev->CreateRootSignature(0,sig->GetBufferPointer(),sig->GetBufferSize(),IID_PPV_ARGS(&rasterRoot)));
    D3D12_GRAPHICS_PIPELINE_STATE_DESC raster{};
    raster.pRootSignature=rasterRoot.Get();
    raster.VS={vs->GetBufferPointer(),vs->GetBufferSize()};
    raster.BlendState.RenderTarget[0].RenderTargetWriteMask=D3D12_COLOR_WRITE_ENABLE_ALL;
    raster.SampleMask=UINT_MAX;
    raster.RasterizerState.FillMode=D3D12_FILL_MODE_SOLID;
    raster.RasterizerState.CullMode=D3D12_CULL_MODE_NONE;
    raster.RasterizerState.DepthClipEnable=TRUE;
    raster.PrimitiveTopologyType=D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
    raster.NumRenderTargets=1;
    raster.RTVFormats[0]=DXGI_FORMAT_R32_UINT;
    raster.SampleDesc.Count=1;
    constexpr UINT rasterWidth=640,rasterHeight=360;
    D3D12_RESOURCE_DESC renderDesc=desc;
    renderDesc.Width=rasterWidth;
    renderDesc.Height=rasterHeight;
    renderDesc.Format=DXGI_FORMAT_R32_UINT;
    renderDesc.Flags=D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT rasterFootprint{};
    UINT64 rasterBytes=0;
    dev->GetCopyableFootprints(&renderDesc,0,1,0,&rasterFootprint,nullptr,nullptr,&rasterBytes);
    auto rasterStride=(rasterBytes+511)&~511ull;
    auto rasterBack=buffer(rasterStride*2,D3D12_HEAP_TYPE_READBACK,D3D12_RESOURCE_STATE_COPY_DEST);
    D3D12_DESCRIPTOR_HEAP_DESC descriptors{};
    descriptors.Type=D3D12_DESCRIPTOR_HEAP_TYPE_RTV;
    descriptors.NumDescriptors=2;
    ComPtr<ID3D12DescriptorHeap> views;
    CHECK(dev->CreateDescriptorHeap(&descriptors,IID_PPV_ARGS(&views)));
    auto rtv=views->GetCPUDescriptorHandleForHeapStart();
    auto step=dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
    D3D12_VIEWPORT viewport{0,0,float(rasterWidth),float(rasterHeight),0,1};
    D3D12_RECT scissor{0,0,rasterWidth,rasterHeight};
    graphics.cmd->SetGraphicsRootSignature(rasterRoot.Get());
    graphics.cmd->RSSetViewports(1,&viewport);
    graphics.cmd->RSSetScissorRects(1,&scissor);
    graphics.cmd->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    Buffer render[2];
    ComPtr<ID3D12PipelineState> pipelines[2];
    for(unsigned i=0;i<2;i++){
        auto& ps=i?candidate:reference;
        raster.PS={ps->GetBufferPointer(),ps->GetBufferSize()};
        CHECK(dev->CreateGraphicsPipelineState(&raster,IID_PPV_ARGS(&pipelines[i])));
        CHECK(dev->CreateCommittedResource(&heap,D3D12_HEAP_FLAG_NONE,&renderDesc,D3D12_RESOURCE_STATE_RENDER_TARGET,nullptr,IID_PPV_ARGS(&render[i])));
        dev->CreateRenderTargetView(render[i].Get(),nullptr,rtv);
        graphics.cmd->OMSetRenderTargets(1,&rtv,FALSE,nullptr);
        graphics.cmd->SetPipelineState(pipelines[i].Get());
        graphics.cmd->DrawInstanced(3,1,0,0);
        auto b=transition(render[i].Get(),D3D12_RESOURCE_STATE_RENDER_TARGET,D3D12_RESOURCE_STATE_COPY_SOURCE);
        graphics.cmd->ResourceBarrier(1,&b);
        D3D12_TEXTURE_COPY_LOCATION target{};
        target.pResource=render[i].Get();
        target.Type=D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
        D3D12_TEXTURE_COPY_LOCATION dest{};
        dest.pResource=rasterBack.Get();
        dest.Type=D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
        dest.PlacedFootprint=rasterFootprint;
        dest.PlacedFootprint.Offset=i*rasterStride;
        graphics.cmd->CopyTextureRegion(&dest,0,0,0,&target,nullptr);
        rtv.ptr+=step;
    }
    graphics.submit(fence.Get(),graphicsFence);
    wait_cpu(graphicsFence);
    CHECK(rasterBack->Map(0,nullptr,&mapped));
    unsigned rasterBad=0;
    for(UINT i=0;i<2;i++) for(UINT y=0;y<rasterHeight;y++) for(UINT x=0;x<rasterWidth;x++) {
        UINT actual=0;
        const auto offset=i*rasterStride+y*rasterFootprint.Footprint.RowPitch+x*sizeof(UINT);
        memcpy(&actual,static_cast<char*>(mapped)+offset,sizeof(actual));
        rasterBad+=actual!=(x+y*rasterWidth)*2654435761u;
    }
    rasterBack->Unmap(0,&none);
    printf("graphics %ux%u variants=2 differing_pixels=%u\n",rasterWidth,rasterHeight,rasterBad);
    if(rasterBad) throw std::runtime_error("graphics comparison failed");
    // Hold later GPU work on a separate gate while checking that the first
    // completed copy's fence is independently observable on the CPU.
    Lane prefix,later;
    prefix.init(dev.Get(),D3D12_COMMAND_LIST_TYPE_DIRECT);
    later.init(dev.Get(),D3D12_COMMAND_LIST_TYPE_COMPUTE);
    ComPtr<ID3D12Fence> gate;
    CHECK(dev->CreateFence(0,D3D12_FENCE_FLAG_NONE,IID_PPV_ARGS(&gate)));
    auto gateReadback=buffer(8,D3D12_HEAP_TYPE_READBACK,D3D12_RESOURCE_STATE_COPY_DEST);
    prefix.cmd->CopyBufferRegion(gateReadback.Get(),0,textureInput.Get(),0,4);
    prefix.submit(fence.Get(),graphicsFence+1);
    CHECK(later.queue->Wait(fence.Get(),graphicsFence+1));
    CHECK(later.queue->Wait(gate.Get(),1));
    later.cmd->CopyBufferRegion(gateReadback.Get(),4,textureInput.Get(),4,4);
    later.submit(fence.Get(),graphicsFence+2);
    wait_cpu(graphicsFence+1);
    const bool independent=fence->GetCompletedValue()==graphicsFence+1;
    const D3D12_RANGE prefixBytes{0, 4};
    CHECK(gateReadback->Map(0, &prefixBytes, &mapped));
    const unsigned char expectedPrefix[] = {31, 31, 31, 31};
    const bool prefixVisible = memcmp(mapped, expectedPrefix, sizeof(expectedPrefix)) == 0;
    gateReadback->Unmap(0, &none);
    CHECK(gate->Signal(1));
    wait_cpu(graphicsFence+2);
    if (!independent || !prefixVisible) throw std::runtime_error("early fence or prefix readback failed");
    printf("early prefix fence observed while unrelated GPU work was blocked\n");
    if(probeWindow) {
    HWND window=CreateWindowExW(0,L"STATIC",L"",WS_POPUP,0,0,16,16,nullptr,nullptr,nullptr,nullptr);
    if(!window) throw std::runtime_error("test window creation failed");
    DXGI_SWAP_CHAIN_DESC1 swapDesc{};
    swapDesc.Width=swapDesc.Height=16;
    swapDesc.Format=DXGI_FORMAT_R8G8B8A8_UNORM;
    swapDesc.SampleDesc.Count=1;
    swapDesc.BufferUsage=DXGI_USAGE_RENDER_TARGET_OUTPUT;
    swapDesc.BufferCount=2;
    swapDesc.SwapEffect=DXGI_SWAP_EFFECT_FLIP_DISCARD;
    swapDesc.Flags=DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;
    ComPtr<IDXGISwapChain1> chain;
    CHECK(factory->CreateSwapChainForHwnd(textureLane.queue.Get(),window,&swapDesc,nullptr,nullptr,&chain));
    ComPtr<IDXGISwapChain2> waitable;
    CHECK(chain.As(&waitable));
    CHECK(waitable->SetMaximumFrameLatency(1));
    HANDLE latency=waitable->GetFrameLatencyWaitableObject();
    if(!latency) throw std::runtime_error("missing frame latency handle");
    DWORD ready=WaitForSingleObject(latency,3000);
    if(ready!=WAIT_OBJECT_0) throw std::runtime_error("first frame latency wait failed");
    // DXGI presentation may require a compositor in an interactive session.
    CHECK(chain->Present(1,DXGI_PRESENT_TEST));
    CloseHandle(latency);
    waitable.Reset();
    chain.Reset();
    DestroyWindow(window);
    printf("waitable flip chain first frame ready; interval 1 present accepted\n");
    }
    const auto errors = validation_warnings(info.Get());
    CHECK(back->Map(0,nullptr,&mapped));
    size_t bad=0;
    for(size_t i=0;i<2*expected.size();i++) {
        if(static_cast<char*>(mapped)[i]!=expected[i%expected.size()]) bad++;
    }
    back->Unmap(0,&none);
    printf("%s validation=%d words=%u async_queues=3 signals=%llu differing_bytes=%zu warnings_or_errors=%llu\n",
        explicitAdapter ? "D3D12 native" : "WARP", validate,words,graphicsFence+2,bad,errors);
    if (negative) return (bad==words && !errors)?0:1;
    return (bad||errors)?1:0;
} catch(const std::exception& e) { fprintf(stderr,"%s\n",e.what()); return 2; }
