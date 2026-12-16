//! 固件镜像结构校验的回归测试
//!
//! 这些用例直接针对真机发现：**被截断的 OTA 镜像只要 Content-Length 与
//! 实际字节一致，设备就会照常写满分区并切槽，最后靠引导器拒绝后才回滚**。
//! 用例用 `xtask` 无关的合成镜像构造边界，并额外读取仓库里真实的
//! `xiaozhi-s3` ELF → bin 产物做一次端到端核对（路径不存在则跳过）。

extern crate alloc;

use xiaozhi_core::image_check::{IMAGE_HEADER_LEN, ImageCheck, ImageValidator};

const ALIGN: usize = 16;
const HASH: usize = 32;

/// 构造合法镜像：头 + 段 + 1B 校验和 + 对齐填充 + appended hash
fn build_image(seg_lens: &[u32]) -> Vec<u8> {
    let mut v = alloc::vec![0u8; IMAGE_HEADER_LEN];
    v[0] = 0xE9;
    v[1] = seg_lens.len() as u8;
    v[3] = 0x02; // DIO
    for len in seg_lens {
        v.extend_from_slice(&0x3c00_0000u32.to_le_bytes());
        v.extend_from_slice(&len.to_le_bytes());
        v.extend(core::iter::repeat_n(0xAAu8, *len as usize));
    }
    let checksum_end = v.len() + 1;
    let pad = (ALIGN - (checksum_end % ALIGN)) % ALIGN;
    v.push(0);
    v.extend(core::iter::repeat_n(0u8, pad));
    v.extend(core::iter::repeat_n(0x5Au8, HASH));
    v
}

fn validate_all(img: &[u8], chunk: usize) -> ImageCheck {
    let Some(mut vd) = ImageValidator::new(&img[..IMAGE_HEADER_LEN.min(img.len())]) else {
        return ImageCheck::Bad;
    };
    let mut last = ImageCheck::Ok {
        consumed: IMAGE_HEADER_LEN as u64,
    };
    for part in img[IMAGE_HEADER_LEN..].chunks(chunk) {
        last = vd.feed(part);
        if last == ImageCheck::Bad {
            return last;
        }
    }
    match last {
        ImageCheck::Complete { .. } => last,
        _ => vd.finish(img.len() as u64),
    }
}

#[test]
fn complete_image_reports_declared_length() {
    let img = build_image(&[9, 5000, 33]);
    assert_eq!(
        validate_all(&img, 17),
        ImageCheck::Complete {
            len: img.len() as u64
        }
    );
}

#[test]
fn truncated_image_fails_finish() {
    let img = build_image(&[9, 4000, 33]);
    let cut = &img[..img.len() - 200];
    assert_eq!(validate_all(cut, 64), ImageCheck::Bad);
}

#[test]
fn extra_bytes_fail_validation() {
    // 尾部之后又追加字节: 镜像比声明更长
    let mut img = build_image(&[100]);
    img.extend_from_slice(&[0xEE; 4]);
    assert_eq!(validate_all(&img, 512), ImageCheck::Bad);
}

#[test]
fn zero_length_segment_is_rejected() {
    let bad = build_image(&[0]);
    assert_eq!(validate_all(&bad, 8), ImageCheck::Bad);
}

#[test]
fn absurd_segment_length_is_rejected() {
    let bad = build_image(&[0x00FF_FFFF]);
    assert_eq!(validate_all(&bad, 256), ImageCheck::Bad);
}

#[test]
fn wrong_segment_count_is_rejected() {
    let mut img = build_image(&[100, 100]);
    img[1] = 3; // 头声称 3 段, 实际只有 2 段
    assert_eq!(validate_all(&img, 64), ImageCheck::Bad);
}

#[test]
fn header_only_is_not_complete() {
    let v = alloc::vec![0u8; IMAGE_HEADER_LEN];
    assert!(ImageValidator::new(&v).is_none(), "magic 非 0xE9 应拒绝");
}

/// 用仓库真实产物做一次端到端核对（不存在则跳过）
#[test]
fn real_firmware_image_is_structurally_valid() {
    let candidates = [
        "target/xtensa-esp32s3-none-elf/release/xiaozhi-s3",
        "../target/xtensa-esp32s3-none-elf/release/xiaozhi-s3",
    ];
    let Some(path) = candidates
        .iter()
        .map(std::path::Path::new)
        .find(|p| p.exists())
    else {
        return;
    };
    // ELF 不能直接喂校验器；这里只验证同目录下的 .bin（若有）
    let bin = path.with_extension("bin");
    if !bin.exists() {
        return;
    }
    let data = std::fs::read(&bin).unwrap();
    if data.len() < IMAGE_HEADER_LEN || data[0] != 0xE9 {
        return; // 不是 app 镜像 (例如整片镜像)
    }
    assert_eq!(
        validate_all(&data, 512),
        ImageCheck::Complete {
            len: data.len() as u64
        },
        "真实固件镜像应通过结构校验"
    );
}
