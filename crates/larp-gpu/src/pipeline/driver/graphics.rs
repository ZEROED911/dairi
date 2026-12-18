//! Pointer-free graphics PSO wire format. Both sides rebuild the native
//! descriptor from explicit fields, keeping the root, shaders and semantic names alive.

use std::ffi::{CStr, CString};
use std::io::{self, Read};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{BOOL, PCSTR};

const MAX_ELEMENTS: usize = 32;
const MAX_NAME: usize = 256;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid graphics PSO")
}

trait Wire: Sized {
    fn put(&self, out: &mut Vec<u8>);
    fn get(input: &mut &[u8]) -> io::Result<Self>;
}

impl Wire for u32 {
    fn put(&self, out: &mut Vec<u8>) { out.extend_from_slice(&self.to_le_bytes()); }
    fn get(input: &mut &[u8]) -> io::Result<Self> {
        let mut bytes = [0; 4];
        input.read_exact(&mut bytes)?;
        Ok(Self::from_le_bytes(bytes))
    }
}

impl Wire for i32 {
    fn put(&self, out: &mut Vec<u8>) { (*self as u32).put(out); }
    fn get(input: &mut &[u8]) -> io::Result<Self> { Ok(u32::get(input)? as i32) }
}

impl Wire for u8 {
    fn put(&self, out: &mut Vec<u8>) { out.push(*self); }
    fn get(input: &mut &[u8]) -> io::Result<Self> {
        let mut byte = [0];
        input.read_exact(&mut byte)?;
        Ok(byte[0])
    }
}

impl Wire for f32 {
    fn put(&self, out: &mut Vec<u8>) { self.to_bits().put(out); }
    fn get(input: &mut &[u8]) -> io::Result<Self> { Ok(Self::from_bits(u32::get(input)?)) }
}

impl<T: Wire + Copy + Default, const N: usize> Wire for [T; N] {
    fn put(&self, out: &mut Vec<u8>) {
        for value in self { value.put(out); }
    }
    fn get(input: &mut &[u8]) -> io::Result<Self> {
        let mut values = [T::default(); N];
        for value in &mut values { *value = T::get(input)?; }
        Ok(values)
    }
}

macro_rules! wrappers {
    ($($ty:ident),* $(,)?) => {$(
        impl Wire for $ty {
            fn put(&self, out: &mut Vec<u8>) { self.0.put(out); }
            fn get(input: &mut &[u8]) -> io::Result<Self> { Ok(Self(i32::get(input)?)) }
        }
    )*};
}
wrappers!(BOOL, D3D12_BLEND, D3D12_BLEND_OP, D3D12_LOGIC_OP, D3D12_FILL_MODE,
    D3D12_CULL_MODE, D3D12_CONSERVATIVE_RASTERIZATION_MODE, D3D12_DEPTH_WRITE_MASK,
    D3D12_COMPARISON_FUNC, D3D12_STENCIL_OP, D3D12_INDEX_BUFFER_STRIP_CUT_VALUE,
    D3D12_PRIMITIVE_TOPOLOGY_TYPE, DXGI_FORMAT, D3D12_INPUT_CLASSIFICATION,
    D3D12_PIPELINE_STATE_FLAGS);

macro_rules! fields {
    ($ty:ident { $($field:ident),* $(,)? }) => {
        impl Wire for $ty {
            fn put(&self, out: &mut Vec<u8>) { $(self.$field.put(out);)* }
            fn get(input: &mut &[u8]) -> io::Result<Self> {
                Ok(Self { $($field: Wire::get(input)?,)* })
            }
        }
    };
}

fields!(D3D12_RENDER_TARGET_BLEND_DESC { BlendEnable, LogicOpEnable, SrcBlend,
    DestBlend, BlendOp, SrcBlendAlpha, DestBlendAlpha, BlendOpAlpha, LogicOp,
    RenderTargetWriteMask });
fields!(D3D12_BLEND_DESC { AlphaToCoverageEnable, IndependentBlendEnable, RenderTarget });
fields!(D3D12_RASTERIZER_DESC { FillMode, CullMode, FrontCounterClockwise, DepthBias,
    DepthBiasClamp, SlopeScaledDepthBias, DepthClipEnable, MultisampleEnable,
    AntialiasedLineEnable, ForcedSampleCount, ConservativeRaster });
fields!(D3D12_DEPTH_STENCILOP_DESC { StencilFailOp, StencilDepthFailOp, StencilPassOp, StencilFunc });
fields!(D3D12_DEPTH_STENCIL_DESC { DepthEnable, DepthWriteMask, DepthFunc,
    StencilEnable, StencilReadMask, StencilWriteMask, FrontFace, BackFace });
fields!(DXGI_SAMPLE_DESC { Count, Quality });

fn put_bytes(bytes: &[u8], out: &mut Vec<u8>) -> Option<()> {
    if out.len().checked_add(4 + bytes.len())? > super::MAX_INPUT { return None; }
    (bytes.len() as u32).put(out);
    out.extend_from_slice(bytes);
    Some(())
}

fn get_bytes<'a>(input: &mut &'a [u8]) -> io::Result<&'a [u8]> {
    let size = u32::get(input)? as usize;
    let (bytes, rest) = input.split_at_checked(size).ok_or_else(invalid)?;
    *input = rest;
    Ok(bytes)
}

/// SAFETY: all description pointers and semantic strings must be valid for
/// the duration of this call, just as for CreateGraphicsPipelineState.
pub(super) unsafe fn encode(desc: &D3D12_GRAPHICS_PIPELINE_STATE_DESC) -> Option<Vec<u8>> {
    if desc.StreamOutput.NumEntries != 0 || desc.StreamOutput.NumStrides != 0
        || desc.InputLayout.NumElements as usize > MAX_ELEMENTS
        || desc.NumRenderTargets > 8 || desc.NodeMask != 0
    {
        return None;
    }
    let mut out = Vec::new();
    for shader in [desc.VS, desc.PS, desc.DS, desc.HS, desc.GS] {
        let bytes = if shader.BytecodeLength == 0 { &[] } else {
            if shader.pShaderBytecode.is_null() || shader.BytecodeLength > super::MAX_INPUT { return None; }
            unsafe { std::slice::from_raw_parts(shader.pShaderBytecode.cast::<u8>(), shader.BytecodeLength) }
        };
        put_bytes(bytes, &mut out)?;
    }
    desc.BlendState.put(&mut out);
    desc.SampleMask.put(&mut out);
    desc.RasterizerState.put(&mut out);
    desc.DepthStencilState.put(&mut out);
    desc.IBStripCutValue.put(&mut out);
    desc.PrimitiveTopologyType.put(&mut out);
    desc.NumRenderTargets.put(&mut out);
    desc.RTVFormats.put(&mut out);
    desc.DSVFormat.put(&mut out);
    desc.SampleDesc.put(&mut out);
    desc.Flags.put(&mut out);
    desc.StreamOutput.RasterizedStream.put(&mut out);
    desc.InputLayout.NumElements.put(&mut out);
    if desc.InputLayout.NumElements != 0 {
        if desc.InputLayout.pInputElementDescs.is_null() { return None; }
        for element in unsafe { std::slice::from_raw_parts(desc.InputLayout.pInputElementDescs, desc.InputLayout.NumElements as usize) } {
            if element.SemanticName.is_null() { return None; }
            let name = unsafe { CStr::from_ptr(element.SemanticName.0.cast()) }.to_bytes_with_nul();
            if name.len() > MAX_NAME { return None; }
            put_bytes(name, &mut out)?;
            element.SemanticIndex.put(&mut out);
            element.Format.put(&mut out);
            element.InputSlot.put(&mut out);
            element.AlignedByteOffset.put(&mut out);
            element.InputSlotClass.put(&mut out);
            element.InstanceDataStepRate.put(&mut out);
        }
    }
    Some(out)
}

fn shader(input: &mut &[u8]) -> io::Result<D3D12_SHADER_BYTECODE> {
    let bytes = get_bytes(input)?;
    Ok(D3D12_SHADER_BYTECODE {
        pShaderBytecode: if bytes.is_empty() { std::ptr::null() } else { bytes.as_ptr().cast() },
        BytecodeLength: bytes.len(),
    })
}

fn with_desc<T>(root: &ID3D12RootSignature, mut input: &[u8],
    create: impl FnOnce(&D3D12_GRAPHICS_PIPELINE_STATE_DESC) -> T) -> io::Result<T> {
    let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
        pRootSignature: unsafe { std::mem::transmute_copy(root) },
        VS: shader(&mut input)?,
        PS: shader(&mut input)?,
        DS: shader(&mut input)?,
        HS: shader(&mut input)?,
        GS: shader(&mut input)?,
        BlendState: Wire::get(&mut input)?,
        SampleMask: Wire::get(&mut input)?,
        RasterizerState: Wire::get(&mut input)?,
        DepthStencilState: Wire::get(&mut input)?,
        IBStripCutValue: Wire::get(&mut input)?,
        PrimitiveTopologyType: Wire::get(&mut input)?,
        NumRenderTargets: Wire::get(&mut input)?,
        RTVFormats: Wire::get(&mut input)?,
        DSVFormat: Wire::get(&mut input)?,
        SampleDesc: Wire::get(&mut input)?,
        Flags: Wire::get(&mut input)?,
        ..Default::default()
    };
    desc.StreamOutput.RasterizedStream = Wire::get(&mut input)?;
    let count = u32::get(&mut input)? as usize;
    if count > MAX_ELEMENTS || desc.NumRenderTargets > 8 { return Err(invalid()); }
    let mut names = Vec::with_capacity(count);
    let mut elements = Vec::with_capacity(count);
    for _ in 0..count {
        let name = get_bytes(&mut input)?;
        if name.len() > MAX_NAME { return Err(invalid()); }
        names.push(CString::from_vec_with_nul(name.to_vec()).map_err(|_| invalid())?);
        elements.push(D3D12_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR(names.last().unwrap().as_ptr().cast()),
            SemanticIndex: Wire::get(&mut input)?,
            Format: Wire::get(&mut input)?,
            InputSlot: Wire::get(&mut input)?,
            AlignedByteOffset: Wire::get(&mut input)?,
            InputSlotClass: Wire::get(&mut input)?,
            InstanceDataStepRate: Wire::get(&mut input)?,
        });
    }
    if !input.is_empty() { return Err(invalid()); }
    if count != 0 {
        desc.InputLayout = D3D12_INPUT_LAYOUT_DESC { pInputElementDescs: elements.as_ptr(), NumElements: count as u32 };
    }
    Ok(create(&desc))
}

pub(super) fn compile(device: &ID3D12Device, root: &ID3D12RootSignature, input: &[u8]) -> Option<ID3D12PipelineState> {
    // SAFETY: with_desc keeps every allocation referenced by the description alive.
    with_desc(root, input, |desc| unsafe { device.CreateGraphicsPipelineState(desc) }).ok()?.ok()
}
