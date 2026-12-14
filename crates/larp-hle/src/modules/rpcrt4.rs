//! Minimal offline `rpcrt4.dll` HLE implementation: provides local RFC 4122
//! v4 UUID generation, formatting, parsing, and comparison with zero host RPC
//! or network surface exposed (`host DLL: outside the host policy, refused`).
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_char;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{HleModule, hle_export};

const RPC_S_OK: i32 = 0;
const RPC_S_INVALID_ARG: i32 = 87;
const RPC_S_INVALID_STRING_UUID: i32 = 1705;
const RPC_S_OUT_OF_MEMORY: i32 = 14;
const RPC_S_UUID_LOCAL_ONLY: i32 = 1824;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Uuid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

static COUNTER: AtomicU64 = AtomicU64::new(1);

fn fill_random_bytes(out: &mut [u8; 16]) {
    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(
            h_algorithm: *mut std::ffi::c_void,
            pb_buffer: *mut u8,
            cb_buffer: u32,
            dw_flags: u32,
        ) -> i32;
    }
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
    // SAFETY: writing 16 bytes into stack array using Windows system preferred RNG.
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            out.as_mut_ptr(),
            out.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status != 0 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut s0 = nanos ^ (seq.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut s1 = (std::process::id() as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9) ^ seq;
        for chunk in out.chunks_exact_mut(8) {
            s0 = s0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = s0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^= z >> 31;
            chunk.copy_from_slice(&(z ^ s1).to_le_bytes());
            s1 = s1.rotate_left(17).wrapping_add(0x517C_C1B7_2722_0A95);
        }
    }
}

fn new_v4_uuid() -> Uuid {
    let mut b = [0u8; 16];
    fill_random_bytes(&mut b);
    // RFC 4122 version 4 (`data3 >> 12 == 4` in Windows `GUID`), variant 1.
    let data3 = (u16::from_le_bytes([b[6], b[7]]) & 0x0FFF) | 0x4000;
    b[8] = (b[8] & 0x3F) | 0x80;
    Uuid {
        data1: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        data2: u16::from_le_bytes([b[4], b[5]]),
        data3,
        data4: [b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]],
    }
}

fn format_uuid(u: &Uuid) -> String {
    let d = u.data4;
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        u.data1, u.data2, u.data3, d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]
    )
}

fn parse_uuid(s: &str) -> Option<Uuid> {
    let s = s.trim().trim_start_matches('{').trim_end_matches('}');
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() != 5
        || parts[0].len() != 8
        || parts[1].len() != 4
        || parts[2].len() != 4
        || parts[3].len() != 4
        || parts[4].len() != 12
    {
        return None;
    }
    let data1 = u32::from_str_radix(parts[0], 16).ok()?;
    let data2 = u16::from_str_radix(parts[1], 16).ok()?;
    let data3 = u16::from_str_radix(parts[2], 16).ok()?;
    let p3 = u16::from_str_radix(parts[3], 16).ok()?.to_be_bytes();
    let mut data4 = [0u8; 8];
    data4[0] = p3[0];
    data4[1] = p3[1];
    for i in 0..6 {
        data4[2 + i] = u8::from_str_radix(&parts[4][i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(Uuid {
        data1,
        data2,
        data3,
        data4,
    })
}

pub extern "system" fn UuidCreate(uuid: *mut Uuid) -> i32 {
    if uuid.is_null() {
        return RPC_S_INVALID_ARG;
    }
    // SAFETY: caller passed writable `Uuid` pointer.
    unsafe { uuid.write(new_v4_uuid()) };
    RPC_S_OK
}

pub extern "system" fn UuidCreateSequential(uuid: *mut Uuid) -> i32 {
    if uuid.is_null() {
        return RPC_S_INVALID_ARG;
    }
    // SAFETY: caller passed writable `Uuid` pointer.
    unsafe { uuid.write(new_v4_uuid()) };
    RPC_S_UUID_LOCAL_ONLY
}

pub extern "system" fn UuidCreateNil(uuid: *mut Uuid) -> i32 {
    if uuid.is_null() {
        return RPC_S_INVALID_ARG;
    }
    // SAFETY: caller passed writable `Uuid` pointer.
    unsafe {
        uuid.write(Uuid {
            data1: 0,
            data2: 0,
            data3: 0,
            data4: [0; 8],
        });
    }
    RPC_S_OK
}

pub extern "system" fn UuidToStringA(uuid: *const Uuid, out: *mut *mut c_char) -> i32 {
    if out.is_null() {
        return RPC_S_INVALID_ARG;
    }
    let u = if uuid.is_null() {
        Uuid {
            data1: 0,
            data2: 0,
            data3: 0,
            data4: [0; 8],
        }
    } else {
        // SAFETY: caller passed readable `Uuid`.
        unsafe { *uuid }
    };
    let text = format_uuid(&u);
    let len = text.len() + 1;
    let Ok(layout) = std::alloc::Layout::from_size_align(len + std::mem::size_of::<usize>(), 8)
    else {
        return RPC_S_OUT_OF_MEMORY;
    };
    // SAFETY: allocate header + NUL-terminated ASCII string freed by `RpcStringFreeA`.
    unsafe {
        let raw = std::alloc::alloc(layout);
        if raw.is_null() {
            return RPC_S_OUT_OF_MEMORY;
        }
        raw.cast::<usize>().write(layout.size());
        let str_ptr = raw.add(std::mem::size_of::<usize>());
        std::ptr::copy_nonoverlapping(text.as_ptr(), str_ptr, text.len());
        *str_ptr.add(text.len()) = 0;
        out.write(str_ptr.cast());
    }
    RPC_S_OK
}

pub extern "system" fn UuidToStringW(uuid: *const Uuid, out: *mut *mut u16) -> i32 {
    if out.is_null() {
        return RPC_S_INVALID_ARG;
    }
    let u = if uuid.is_null() {
        Uuid {
            data1: 0,
            data2: 0,
            data3: 0,
            data4: [0; 8],
        }
    } else {
        // SAFETY: caller passed readable `Uuid`.
        unsafe { *uuid }
    };
    let utf16: Vec<u16> = format_uuid(&u).encode_utf16().chain(Some(0)).collect();
    let byte_len = utf16.len() * 2;
    let Ok(layout) =
        std::alloc::Layout::from_size_align(byte_len + std::mem::size_of::<usize>(), 8)
    else {
        return RPC_S_OUT_OF_MEMORY;
    };
    // SAFETY: allocate header + NUL-terminated UTF-16 string freed by `RpcStringFreeW`.
    unsafe {
        let raw = std::alloc::alloc(layout);
        if raw.is_null() {
            return RPC_S_OUT_OF_MEMORY;
        }
        raw.cast::<usize>().write(layout.size());
        let str_ptr = raw.add(std::mem::size_of::<usize>()).cast::<u16>();
        std::ptr::copy_nonoverlapping(utf16.as_ptr(), str_ptr, utf16.len());
        out.write(str_ptr);
    }
    RPC_S_OK
}

pub extern "system" fn RpcStringFreeA(string: *mut *mut c_char) -> i32 {
    if string.is_null() {
        return RPC_S_OK;
    }
    // SAFETY: frees string allocated by `UuidToStringA` and nulls the caller pointer.
    unsafe {
        let ptr = *string;
        if !ptr.is_null() {
            let raw = ptr.cast::<u8>().sub(std::mem::size_of::<usize>());
            let size = raw.cast::<usize>().read();
            if let Ok(layout) = std::alloc::Layout::from_size_align(size, 8) {
                std::alloc::dealloc(raw, layout);
            }
            string.write(std::ptr::null_mut());
        }
    }
    RPC_S_OK
}

pub extern "system" fn RpcStringFreeW(string: *mut *mut u16) -> i32 {
    if string.is_null() {
        return RPC_S_OK;
    }
    // SAFETY: frees string allocated by `UuidToStringW` and nulls the caller pointer.
    unsafe {
        let ptr = *string;
        if !ptr.is_null() {
            let raw = ptr.cast::<u8>().sub(std::mem::size_of::<usize>());
            let size = raw.cast::<usize>().read();
            if let Ok(layout) = std::alloc::Layout::from_size_align(size, 8) {
                std::alloc::dealloc(raw, layout);
            }
            string.write(std::ptr::null_mut());
        }
    }
    RPC_S_OK
}

pub extern "system" fn UuidFromStringA(string: *const c_char, uuid: *mut Uuid) -> i32 {
    if uuid.is_null() {
        return RPC_S_INVALID_ARG;
    }
    if string.is_null() {
        return UuidCreateNil(uuid);
    }
    // SAFETY: NUL-terminated C string from caller.
    let Ok(text) = unsafe { std::ffi::CStr::from_ptr(string) }.to_str() else {
        return RPC_S_INVALID_STRING_UUID;
    };
    let Some(parsed) = parse_uuid(text) else {
        return RPC_S_INVALID_STRING_UUID;
    };
    // SAFETY: checked non-null.
    unsafe { uuid.write(parsed) };
    RPC_S_OK
}

pub extern "system" fn UuidFromStringW(string: *const u16, uuid: *mut Uuid) -> i32 {
    if uuid.is_null() {
        return RPC_S_INVALID_ARG;
    }
    if string.is_null() {
        return UuidCreateNil(uuid);
    }
    // SAFETY: NUL-terminated UTF-16 string from caller.
    let len = unsafe { (0..).take_while(|&i| *string.add(i) != 0).count() };
    let slice = unsafe { std::slice::from_raw_parts(string, len) };
    let text = String::from_utf16_lossy(slice);
    let Some(parsed) = parse_uuid(&text) else {
        return RPC_S_INVALID_STRING_UUID;
    };
    // SAFETY: checked non-null.
    unsafe { uuid.write(parsed) };
    RPC_S_OK
}

pub extern "system" fn UuidCompare(u1: *const Uuid, u2: *const Uuid, status: *mut i32) -> i32 {
    if !status.is_null() {
        // SAFETY: checked non-null.
        unsafe { status.write(RPC_S_OK) };
    }
    let read_or_nil = |p: *const Uuid| -> [u8; 16] {
        if p.is_null() {
            [0; 16]
        } else {
            // SAFETY: caller passed readable `Uuid`.
            let u = unsafe { *p };
            let mut b = [0u8; 16];
            b[..4].copy_from_slice(&u.data1.to_be_bytes());
            b[4..6].copy_from_slice(&u.data2.to_be_bytes());
            b[6..8].copy_from_slice(&u.data3.to_be_bytes());
            b[8..16].copy_from_slice(&u.data4);
            b
        }
    };
    match read_or_nil(u1).cmp(&read_or_nil(u2)) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }
}

pub extern "system" fn UuidEqual(u1: *const Uuid, u2: *const Uuid, status: *mut i32) -> i32 {
    i32::from(UuidCompare(u1, u2, status) == 0)
}

pub extern "system" fn UuidIsNil(uuid: *const Uuid, status: *mut i32) -> i32 {
    if !status.is_null() {
        // SAFETY: checked non-null.
        unsafe { status.write(RPC_S_OK) };
    }
    if uuid.is_null() {
        return 1;
    }
    // SAFETY: checked non-null.
    let u = unsafe { *uuid };
    i32::from(u.data1 == 0 && u.data2 == 0 && u.data3 == 0 && u.data4 == [0; 8])
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "rpcrt4",
        dlls: &["rpcrt4.dll"],
        exports: vec![
            hle_export!(UuidCreate),
            hle_export!(UuidCreateSequential),
            hle_export!(UuidCreateNil),
            hle_export!(UuidToStringA),
            hle_export!(UuidToStringW),
            hle_export!(RpcStringFreeA),
            hle_export!(RpcStringFreeW),
            hle_export!(UuidFromStringA),
            hle_export!(UuidFromStringW),
            hle_export!(UuidCompare),
            hle_export!(UuidEqual),
            hle_export!(UuidIsNil),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_create_format_parse_compare_and_free_round_trip() {
        let mut a = Uuid { data1: 0, data2: 0, data3: 0, data4: [0; 8] };
        let mut b = a;
        assert_eq!(UuidCreate(&mut a), RPC_S_OK);
        assert_eq!(UuidCreate(&mut b), RPC_S_OK);
        assert_ne!(a, b);
        assert_eq!(a.data3 >> 12, 4);
        assert_eq!(a.data4[0] >> 6, 2);

        let mut sa: *mut c_char = std::ptr::null_mut();
        assert_eq!(UuidToStringA(&a, &mut sa), RPC_S_OK);
        assert!(!sa.is_null());
        let mut parsed_a = b;
        assert_eq!(UuidFromStringA(sa, &mut parsed_a), RPC_S_OK);
        assert_eq!(parsed_a, a);
        assert_eq!(RpcStringFreeA(&mut sa), RPC_S_OK);
        assert!(sa.is_null());

        let mut sw: *mut u16 = std::ptr::null_mut();
        assert_eq!(UuidToStringW(&b, &mut sw), RPC_S_OK);
        let mut parsed_b = a;
        assert_eq!(UuidFromStringW(sw, &mut parsed_b), RPC_S_OK);
        assert_eq!(parsed_b, b);
        assert_eq!(RpcStringFreeW(&mut sw), RPC_S_OK);
        assert!(sw.is_null());

        let mut st = -1;
        assert_eq!(UuidEqual(&a, &parsed_a, &mut st), 1);
        assert_eq!(st, RPC_S_OK);
        assert_eq!(UuidIsNil(&a, &mut st), 0);
        let mut nil = a;
        assert_eq!(UuidCreateNil(&mut nil), RPC_S_OK);
        assert_eq!(UuidIsNil(&nil, &mut st), 1);
    }
}
