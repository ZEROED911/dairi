//! Buffer shader resource views by byte offset.
//!
//! `ID3D12Device::CreateShaderResourceView` places a buffer view by element
//! and, on Microsoft's runtime, takes none that ends past the buffer's
//! first 4 GiB: it removes the device (DXGI_ERROR_INVALID_CALL), with or
//! without the debug layer, for raw, typed and structured views alike
//! (measured on D3D12Core 10.0.26100.9278 and on the Agility SDK's
//! 1.620.2; a raw view ending at byte
//! 0xFFFFFFC0 is taken, one ending at 0xFFFFFFF0 is not; unordered access
//! views are not held to it; vkd3d-proton takes any). A view inside a
//! host copy longer than 4 GiB needs a byte offset; the buffers of pieces
//! (`crate::pieces`) are far shorter.
//!
//! `ID3D12Device15::TryCreateShaderResourceView` with
//! `D3D12_SRV_DIMENSION_BUFFER_BYTE_OFFSET` places the view by a 64-bit
//! byte offset and size (Microsoft's `D3D12RevisedCreateViews.md`), is
//! taken anywhere in the buffer, and answers a view it refuses with an
//! error in place of the removal. It needs the Agility SDK's runtime
//! (`apps/larp` names it to the loader) and a driver that reports
//! `D3D12_OPTIONS22.CreateByteOffsetViewsSupported`. Where the device has
//! it every buffer view is made that way; where it has not (vkd3d-proton),
//! by element as before.

use std::ffi::c_void;
use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// `ID3D12Device15`.
const DEVICE15: GUID = GUID::from_u128(0x76cff76f_1e9b_4450_8cdc_34f1af788e5b);
/// `D3D12_FEATURE_D3D12_OPTIONS22`.
const OPTIONS22: D3D12_FEATURE = D3D12_FEATURE(65);
/// `D3D12_SRV_DIMENSION_BUFFER_BYTE_OFFSET`.
const BYTE_OFFSET: D3D12_SRV_DIMENSION = D3D12_SRV_DIMENSION(12);

/// `D3D12_SHADER_RESOURCE_VIEW_DESC` with its `D3D12_BUFFER_SRV_BYTE_OFFSET`.
#[repr(C)]
struct Desc {
    format: DXGI_FORMAT,
    dimension: D3D12_SRV_DIMENSION,
    mapping: u32,
    offset: u64,
    size: u64,
    stride: u32,
    flags: D3D12_BUFFER_SRV_FLAGS,
}
const _: () = assert!(size_of::<Desc>() == size_of::<D3D12_SHADER_RESOURCE_VIEW_DESC>());

type TryCreate =
    unsafe extern "system" fn(*mut c_void, *mut c_void, *const Desc, D3D12_CPU_DESCRIPTOR_HANDLE) -> HRESULT;

/// The device as `ID3D12Device15`, with its `TryCreateShaderResourceView`.
struct ByOffset {
    device: IUnknown,
    create: TryCreate,
}
// SAFETY: a D3D12 device is free-threaded.
unsafe impl Send for ByOffset {}
// SAFETY: as above.
unsafe impl Sync for ByOffset {}

/// Asked of the host device once, and said.
fn by_offset(device: &ID3D12Device) -> Option<&'static ByOffset> {
    static BY_OFFSET: OnceLock<Option<ByOffset>> = OnceLock::new();
    BY_OFFSET
        .get_or_init(|| {
            // `D3D12_FEATURE_DATA_D3D12_OPTIONS22`: BOOL ShaderExecutionReorderingActuallyReorders,
            // BOOL CreateByteOffsetViewsSupported, UINT Max1DDispatchSize, UINT Max1DDispatchMeshSize.
            let mut options = [0i32; 4];
            // SAFETY: writes `options` of the given size.
            let asked =
                unsafe { device.CheckFeatureSupport(OPTIONS22, options.as_mut_ptr().cast(), size_of_val(&options) as u32) };
            let supported = asked.is_ok() && options[1] != 0;
            let mut raw: *mut c_void = std::ptr::null_mut();
            // SAFETY: a live device; `raw` takes a reference of its own.
            let device15 = unsafe { device.query(&DEVICE15, &mut raw) }
                .ok()
                .ok()
                .filter(|()| !raw.is_null())
                // SAFETY: the reference `query` gave.
                .map(|()| unsafe { IUnknown::from_raw(raw) });
            tracing::info!(
                device15 = device15.is_some(),
                asked = ?asked.as_ref().err(),
                supported,
                "buffer views by byte offset (ID3D12Device15, D3D12_OPTIONS22): without them a view ending past a \
                 buffer's first 4 GiB is refused by Microsoft's runtime, which removes the device"
            );
            let device = device15.filter(|_| supported)?;
            // `ID3D12Device15` adds RegisterTrimNotificationCallback,
            // UnregisterTrimNotificationCallback and then
            // TryCreateShaderResourceView to `ID3D12Device14`'s methods.
            let index = size_of::<ID3D12Device14_Vtbl>() / size_of::<usize>() + 2;
            // SAFETY: a COM object's first word is its table of methods,
            // which for this interface has more than `index` entries.
            let create = unsafe { *(*device.as_raw().cast::<*const TryCreate>()).add(index) };
            Some(ByOffset { device, create })
        })
        .as_ref()
}

/// Whether `ID3D12Device15::TryCreateShaderResourceView` with
/// `D3D12_SRV_DIMENSION_BUFFER_BYTE_OFFSET` is supported on `device`.
pub(crate) fn supported(device: &ID3D12Device) -> bool {
    by_offset(device).is_some()
}

/// Minimum required byte alignment for `D3D12_BUFFER_SRV_BYTE_OFFSET::Offset`
/// per Microsoft's `D3D12RevisedCreateViews` specification:
/// - 8-byte elements (`R32G32_*`, `R16G16B16A16_*`, stride-8 structured) and
///   12-byte elements (`R32G32B32_*`) accept 4-byte component/dword alignment
///   when `ID3D12Device15::TryCreateShaderResourceView` validates the format
///   (returning an error cleanly without removing the device if unsupported).
/// - Other sizes require `min(element & -element, 16)` (`4 -> 4`, `16 -> 16`,
///   `24 -> 8`, `6 -> 2`).
pub(crate) const fn byte_offset_alignment(element: u64) -> u64 {
    match element {
        0 => 0,
        8 | 12 => 4,
        _ => {
            let lsb = element & element.wrapping_neg();
            if lsb > 16 { 16 } else { lsb }
        }
    }
}

/// Validates and clamps a byte-offset buffer SRV `(byte_offset, byte_size)`
/// against `buffer_width`, enforcing alignment and whole-element size rules.
pub(crate) fn byte_offset_view_bounds(
    byte_offset: u64,
    requested_elements: u32,
    element: u64,
    buffer_width: u64,
) -> Option<(u64, u64)> {
    let align = byte_offset_alignment(element);
    if align == 0 || !byte_offset.is_multiple_of(align) || byte_offset >= buffer_width {
        return None;
    }
    let avail_elements = (buffer_width - byte_offset) / element;
    let count = u64::from(requested_elements).min(avail_elements);
    if count == 0 {
        return None;
    }
    let byte_size = count.checked_mul(element)?;
    (byte_offset.checked_add(byte_size)? <= buffer_width).then_some((byte_offset, byte_size))
}

/// Creates a buffer SRV directly via `ID3D12Device15::TryCreateShaderResourceView`
/// at an arbitrary validated `(byte_offset, byte_size)` (e.g. a 4-byte-aligned
/// `R32G32B32` 12-byte typed view where `byte_offset % 12 != 0`). Returns `true`
/// if the runtime created the view; on error leaves the descriptor untouched
/// without removing the device.
pub(crate) fn srv_at_byte_offset(
    device: &ID3D12Device,
    buffer: &ID3D12Resource,
    desc: &D3D12_SHADER_RESOURCE_VIEW_DESC,
    byte_offset: u64,
    byte_size: u64,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
) -> bool {
    let Some(by_offset) = by_offset(device) else {
        return false;
    };
    // SAFETY: the caller's view is a buffer's.
    let view = unsafe { desc.Anonymous.Buffer };
    let by_bytes = Desc {
        format: desc.Format,
        dimension: BYTE_OFFSET,
        mapping: desc.Shader4ComponentMapping,
        offset: byte_offset,
        size: byte_size,
        stride: view.StructureByteStride,
        flags: view.Flags,
    };
    // SAFETY: the device's own TryCreateShaderResourceView method, a live buffer,
    // and a valid descriptor slot of our heap.
    let made = unsafe { (by_offset.create)(by_offset.device.as_raw(), buffer.as_raw(), &by_bytes, at) };
    if made.is_ok() {
        crate::shows::wrote(at, Some(buffer), "as a byte-offset buffer view");
        true
    } else {
        false
    }
}

/// The buffer view `desc` (dimension BUFFER) of `buffer` into the slot `at`:
/// by byte offset where the device has it, else by element. `element` is the
/// bytes of one of its elements (4 for a raw view, the stride of a
/// structured one, the format's size of a typed one). A view the runtime
/// refuses by byte offset leaves the slot as it was, said once.
pub(crate) fn srv(
    device: &ID3D12Device,
    buffer: &ID3D12Resource,
    desc: &D3D12_SHADER_RESOURCE_VIEW_DESC,
    element: u64,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    let Some(by_offset) = by_offset(device).filter(|_| element > 0) else {
        // SAFETY: a live buffer and a slot of a heap of ours.
        unsafe { device.CreateShaderResourceView(buffer, Some(desc), at) };
        crate::shows::wrote(at, Some(buffer), "as a buffer view");
        return;
    };
    // SAFETY: the caller's view is a buffer's.
    let view = unsafe { desc.Anonymous.Buffer };
    let by_bytes = Desc {
        format: desc.Format,
        dimension: BYTE_OFFSET,
        mapping: desc.Shader4ComponentMapping,
        offset: view.FirstElement * element,
        size: u64::from(view.NumElements) * element,
        stride: view.StructureByteStride,
        flags: view.Flags,
    };
    // SAFETY: the device's own method, a live buffer, a slot of a heap of ours.
    let made = unsafe { (by_offset.create)(by_offset.device.as_raw(), buffer.as_raw(), &by_bytes, at) };
    if made.is_ok() {
        crate::shows::wrote(at, Some(buffer), "as a buffer view");
        return;
    }
    // A refused view must not leave the slot as it was: it would still hold
    // the view of whatever was there before (another buffer's, or one
    // released since), which the title's shaders would then read. By element
    // where Microsoft's runtime takes that, else a null view.
    let fallback = refused_fallback(by_bytes.offset, by_bytes.size);
    REFUSED[usize::from(fallback == Refused::Null)].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| {
        tracing::warn!(
            error = %windows::core::Error::from(made),
            format = desc.Format.0,
            offset = format_args!("{:#x}", by_bytes.offset),
            size = format_args!("{:#x}", by_bytes.size),
            stride = by_bytes.stride,
            flags = by_bytes.flags.0,
            ?fallback,
            "buffer view by byte offset: refused; made by element instead, or null past the runtime's 4 GiB (said once, counted)"
        );
    });
    match fallback {
        Refused::ByElement => {
            // SAFETY: a live buffer and a slot of a heap of ours; the view
            // ends below the 4 GiB the runtime takes by element.
            unsafe { device.CreateShaderResourceView(buffer, Some(desc), at) };
            crate::shows::wrote(at, Some(buffer), "as a buffer view (by element, its byte offset refused)");
        }
        Refused::Null => {
            let mut null = *desc;
            null.Anonymous.Buffer.FirstElement = 0;
            // SAFETY: a slot of a heap of ours; a null resource with a
            // buffer view's description is a null view (every read zero).
            unsafe { device.CreateShaderResourceView(None::<&ID3D12Resource>, Some(&null), at) };
            crate::shows::wrote(at, None, "as a null buffer view (its byte offset refused)");
        }
    }
}

/// The furthest end Microsoft's runtime takes for a buffer view made by
/// element (measured, see the module's note: a view ending at 0xFFFFFFC0
/// is taken, one ending at 0xFFFFFFF0 removes the device).
const BY_ELEMENT_END_MOST: u64 = 0xFFFF_FFC0;

/// What a buffer view refused by byte offset is made as instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refused {
    /// By element, as on a device without byte-offset views.
    ByElement,
    /// A null view: by element it would end past what the runtime takes.
    Null,
}

/// Buffer views refused by byte offset since the start: made by element
/// (0), made null (1).
static REFUSED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// [`REFUSED`], for the session summary.
pub(crate) fn refused_totals() -> [u64; 2] {
    REFUSED.each_ref().map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
}

/// How a view of `size` bytes at byte `offset`, refused by byte offset, is
/// made instead.
fn refused_fallback(offset: u64, size: u64) -> Refused {
    match offset.checked_add(size) {
        Some(end) if end <= BY_ELEMENT_END_MOST => Refused::ByElement,
        _ => Refused::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::{Refused, byte_offset_alignment, byte_offset_view_bounds, refused_fallback};

    #[test]
    fn a_refused_byte_offset_view_never_leaves_its_slot_as_it_was() {
        // Inside the runtime's 4 GiB by element: made by element.
        assert_eq!(refused_fallback(0, 0), Refused::ByElement);
        assert_eq!(refused_fallback(0x1000, 0x100), Refused::ByElement);
        assert_eq!(refused_fallback(0xFFFF_FF00, 0xC0), Refused::ByElement);
        // Ending one dword past it (the measured removal), far past it, or
        // an end that overflows: a null view, never the old one.
        assert_eq!(refused_fallback(0xFFFF_FF00, 0xC4), Refused::Null);
        assert_eq!(refused_fallback(0xFFFF_FFF0, 0), Refused::Null);
        assert_eq!(refused_fallback(5 << 30, 64), Refused::Null);
        assert_eq!(refused_fallback(u64::MAX, 1), Refused::Null);
        assert_eq!(refused_fallback(1, u64::MAX), Refused::Null);
    }

    #[test]
    fn byte_offset_alignment_and_bounds_support_unaligned_8_and_12_byte_views() {
        assert_eq!(byte_offset_alignment(0), 0);
        assert_eq!(byte_offset_alignment(4), 4);
        assert_eq!(byte_offset_alignment(8), 4);
        assert_eq!(byte_offset_alignment(12), 4);
        assert_eq!(byte_offset_alignment(16), 16);
        assert_eq!(byte_offset_alignment(24), 8);
        assert_eq!(byte_offset_alignment(32), 16);

        // Live-log case 1: offset=70688, element=12 (70688 % 12 == 8, 70688 % 4 == 0).
        let (off, size) = byte_offset_view_bounds(70688, 100, 12, 1 << 20).expect("4B-aligned 12B view must succeed");
        assert_eq!(off, 70688);
        assert_eq!(size, 1200);
        assert_eq!(size % 12, 0);

        // Live-log case 2: offset=4476, element=8 (4476 % 8 == 4, 4476 % 4 == 0).
        let (off8, size8) = byte_offset_view_bounds(4476, 100, 8, 1 << 20).expect("4B-aligned 8B view must succeed");
        assert_eq!(off8, 4476);
        assert_eq!(size8, 800);
        assert_eq!(size8 % 8, 0);

        // Clamps count safely to remaining whole elements inside buffer width.
        let (off2, size2) = byte_offset_view_bounds(70688, 100, 12, 70688 + 30).unwrap();
        assert_eq!(off2, 70688);
        assert_eq!(size2, 24);

        // Rejects misaligned 8B/12B views (not 4B aligned) and misaligned 16B view.
        assert_eq!(byte_offset_view_bounds(4478, 10, 8, 1 << 20), None);
        assert_eq!(byte_offset_view_bounds(70690, 10, 12, 1 << 20), None);
        assert_eq!(byte_offset_view_bounds(70692, 10, 16, 1 << 20), None);
        // Rejects OOB offset and zero element count.
        assert_eq!(byte_offset_view_bounds(1 << 20, 10, 12, 1 << 20), None);
        assert_eq!(byte_offset_view_bounds(70688, 0, 12, 1 << 20), None);
    }
}
