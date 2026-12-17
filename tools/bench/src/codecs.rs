use super::{black_box, measure, pattern};
use larp_formats::texture::{Desc, Dimension, Layout, Swizzle};
use zlib_rs::{Inflate, InflateFlush, ReturnCode, Status};

fn detile(mip: u32) {
    let layout = Layout::new(&Desc {
        dimension: Dimension::Tex2d,
        width: 1024,
        height: 1024,
        depth: 1,
        mips: 11,
        element_bytes: 16,
        block: 4,
        samples: 1,
        swizzle: Swizzle::SW_64KB_S,
    })
    .unwrap();
    let side = (1024_u32 >> mip).div_ceil(4);
    let pitch = side as usize * 16;
    let size = pitch * side as usize;
    let mut tiled = vec![0x42; layout.bytes_from(mip) as usize];
    let src = pattern(size);
    // Write each block by address, independent of the fast copy loops.
    for y in 0..side {
        for x in 0..side {
            let dst = layout.offset(mip, x, y, 0).unwrap() as usize;
            let at = (y * side + x) as usize * 16;
            tiled[dst..dst + 16].copy_from_slice(&src[at..at + 16]);
        }
    }
    let mut out = vec![0; size];
    measure(&format!("detile/mip{mip}/{size}B"), || {
        layout
            .detile(black_box(&tiled), mip, 0, &mut out, pitch, size)
            .unwrap();
        black_box(&out);
    });
    assert!(src == out, "detile mismatch");
}

fn inflate() {
    let src = pattern(4096).repeat(64);
    let mut encoded = vec![0; zlib_rs::compress_bound(src.len())];
    let (compressed, status) = zlib_rs::compress_slice(&mut encoded, &src, Default::default());
    assert_eq!(status, ReturnCode::Ok);
    println!(
        "inflate compressed_bytes={} plain_bytes={}",
        compressed.len(),
        src.len()
    );
    let mut out = vec![0; src.len()];
    let mut decoder = larp_deflate::Decompressor::new().unwrap();
    measure("inflate/libdeflate", || {
        let len = decoder.zlib(black_box(compressed), &mut out).unwrap();
        black_box(&out);
        assert_eq!(len, src.len());
    });
    assert!(src == out, "libdeflate mismatch");
    out.fill(0);
    let mut decoder = Inflate::new(true, 15);
    measure("inflate/zlib-rs", || {
        decoder.reset(true);
        let status = decoder
            .decompress(black_box(compressed), &mut out, InflateFlush::NoFlush)
            .unwrap();
        black_box(&out);
        assert_eq!(status, Status::StreamEnd);
        assert_eq!(decoder.total_out() as usize, src.len());
    });
    assert!(src == out, "zlib mismatch");
}

pub(super) fn run() {
    detile(0);
    detile(5);
    inflate();
}
