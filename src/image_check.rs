//! 流式镜像结构校验器（OTA 下载中的增量检查）
//!
//! 背景：OTA 下载阶段只校验 `Content-Length` 与可选的 SHA-256。若服务器上的
//! 镜像本身被截断/损坏，只要 `Content-Length` 与文件长度一致，设备会照常
//! 写满整个分区并切槽，最后由二级引导器在启动时拒绝（`invalid segment
//! length`）再靠回滚救回 —— 代价是白写数百 KB 并多两次复位。
//!
//! 本模块按 ESP-IDF app 镜像格式增量校验：段头/段边界/总长是否与写入的
//! 字节流吻合。校验在写入过程中逐块推进，结束时用 [`ImageValidator::finish`]
//! 判定结构是否恰好结束于声明总长；不合格则在切 otadata 之前拒绝升级。
//!
//! 纯逻辑、无 IO，可在 host 单测覆盖。

/// app 镜像头 (esp_image_header_t) 总长
pub const IMAGE_HEADER_LEN: usize = 24;
/// 段头 (load_addr u32 + data_len u32)
const SEG_HEADER_LEN: usize = 8;
/// 段数上限 (IDF 实际最多 16)
const MAX_SEGMENTS: u8 = 16;
/// 单段载荷上限: 超过即视为损坏 (16MB, 远大于任何合法段)
const MAX_SEGMENT_LEN: u32 = 0x10_0000;
/// 镜像尾部 appended SHA-256 长度
const APPENDED_HASH_LEN: u64 = 32;
/// 尾部对齐粒度 (ESP-IDF `ESP_IMAGE_HEADER_MAGIC` 后续区按 16 字节填充)
const TAIL_ALIGN: u64 = 16;

/// 校验结论
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageCheck {
    /// 结构合法且尚未结束, 已消费 `consumed` 字节
    Ok {
        /// 已接收字节数 (镜像内偏移)
        consumed: u64,
    },
    /// 结构非法 (段头越界/长度为 0 或超限/段数不符)
    Bad,
    /// 已完整接收, 声明总长为 `len`
    Complete {
        /// 镜像声明总长
        len: u64,
    },
}

/// 增量校验器
#[derive(Debug)]
pub struct ImageValidator {
    /// 待解析的不足 8 字节残片 (跨块到达的段头)
    pending: [u8; SEG_HEADER_LEN],
    /// `pending` 已填字节数
    pending_len: u8,
    /// 当前段剩余载荷字节 (0 = 位于段头位置)
    seg_remaining: u32,
    /// 已读段数
    segs_seen: u8,
    /// 总段数 (来自镜像头)
    seg_count: u8,
    /// 段后的位置 (段全部结束时确定)
    seg_end: u64,
    /// 声明总长 (段结束后才确定)
    total_len: u64,
    /// 已消费的镜像字节数 (pending 中尚未解析的残片也已计入)
    pos: u64,
    /// 是否已判定完整 (之后再收到任何字节都非法)
    done: bool,
}

impl ImageValidator {
    /// 由镜像前 [`IMAGE_HEADER_LEN`] 字节创建; 头部明显非法时返回 `None`
    ///
    /// 只校验结构字段 (magic/段数); 版本/项目名仍由
    /// [`xiaozhi_core::ota::validate_image_header`] 负责。
    pub fn new(header: &[u8]) -> Option<Self> {
        if header.len() < IMAGE_HEADER_LEN || header[0] != 0xE9 {
            return None;
        }
        let seg_count = header[1];
        if seg_count == 0 || seg_count > MAX_SEGMENTS {
            return None;
        }
        Some(Self {
            pending: [0u8; SEG_HEADER_LEN],
            pending_len: 0,
            seg_remaining: 0,
            segs_seen: 0,
            seg_count,
            seg_end: 0,
            total_len: 0,
            pos: IMAGE_HEADER_LEN as u64,
            done: false,
        })
    }

    /// 依次喂入镜像头之后的连续字节; 返回本块的校验结论
    ///
    /// 任何越界/长度异常返回 [`ImageCheck::Bad`]，调用方应立即拒绝切槽。
    pub fn feed(&mut self, buf: &[u8]) -> ImageCheck {
        // 已判定完整后又收到数据: 镜像比声明的更长 → 拒绝
        if self.done {
            return if buf.is_empty() {
                ImageCheck::Complete {
                    len: self.total_len,
                }
            } else {
                ImageCheck::Bad
            };
        }
        let mut i = 0usize;
        while i < buf.len() {
            match self.step(buf, &mut i) {
                ImageCheck::Bad => return ImageCheck::Bad,
                ImageCheck::Complete { len } => return Self::finish_in_buf(len, i, buf.len()),
                ImageCheck::Ok { .. } => {},
            }
        }
        self.conclusion()
    }

    /// 同一块里已判定完整: 若还有剩余字节则镜像比声明的更长
    fn finish_in_buf(len: u64, consumed: usize, total: usize) -> ImageCheck {
        if consumed < total {
            ImageCheck::Bad
        } else {
            ImageCheck::Complete { len }
        }
    }

    /// 处理当前位置的一小步
    fn step(&mut self, buf: &[u8], i: &mut usize) -> ImageCheck {
        if self.seg_remaining > 0 {
            return self.feed_segment(buf, i);
        }
        if self.total_len != 0 {
            return self.feed_tail(buf, i);
        }
        self.feed_segment_header(buf, i)
    }

    fn feed_segment(&mut self, buf: &[u8], i: &mut usize) -> ImageCheck {
        let take = (buf.len() - *i).min(self.seg_remaining as usize);
        self.seg_remaining -= take as u32;
        self.pos += take as u64;
        *i += take;
        if self.seg_remaining == 0 && self.segs_seen == self.seg_count {
            self.set_tail();
            if self.pos > self.total_len {
                return ImageCheck::Bad;
            }
        }
        self.conclusion()
    }

    fn feed_tail(&mut self, buf: &[u8], i: &mut usize) -> ImageCheck {
        let remain = self.total_len.saturating_sub(self.pos);
        if remain == 0 {
            return self.conclusion();
        }
        let take = (buf.len() - *i).min(remain as usize);
        self.pos += take as u64;
        *i += take;
        self.conclusion()
    }

    fn feed_segment_header(&mut self, buf: &[u8], i: &mut usize) -> ImageCheck {
        while (self.pending_len as usize) < SEG_HEADER_LEN && *i < buf.len() {
            self.pending[self.pending_len as usize] = buf[*i];
            self.pending_len += 1;
            self.pos += 1;
            *i += 1;
        }
        if (self.pending_len as usize) < SEG_HEADER_LEN {
            return ImageCheck::Ok { consumed: self.pos };
        }
        let data_len = u32::from_le_bytes([
            self.pending[4],
            self.pending[5],
            self.pending[6],
            self.pending[7],
        ]);
        self.pending_len = 0;
        if data_len == 0 || data_len > MAX_SEGMENT_LEN {
            return ImageCheck::Bad;
        }
        self.segs_seen += 1;
        if self.segs_seen > self.seg_count {
            return ImageCheck::Bad;
        }
        self.seg_remaining = data_len;
        self.conclusion()
    }

    /// 依据当前状态给出结论
    fn conclusion(&mut self) -> ImageCheck {
        if self.total_len != 0 && self.pos == self.total_len {
            self.done = true;
            return ImageCheck::Complete {
                len: self.total_len,
            };
        }
        ImageCheck::Ok { consumed: self.pos }
    }

    /// 段全部读完: 之后的 1 字节校验和 + 对齐填充 + appended SHA-256
    fn set_tail(&mut self) {
        // 段之后: 1B 段校验和, 然后 16 字节对齐 (hash 区自身 4 字节对齐),
        // 最后 32B appended SHA-256。真机产物 del以外实测 = 1 + 3 + 32 = 36。
        let checksum_end = self.pos + 1;
        let pad = (TAIL_ALIGN - (checksum_end % TAIL_ALIGN)) % TAIL_ALIGN;
        self.seg_end = self.pos;
        self.total_len = checksum_end + pad + APPENDED_HASH_LEN;
    }

    /// 全部数据喂完后调用: 结构是否恰好结束于声明总长
    pub fn finish(&self, received: u64) -> ImageCheck {
        if self.total_len == 0 || self.pending_len != 0 || self.seg_remaining != 0 {
            return ImageCheck::Bad;
        }
        if received == self.total_len {
            ImageCheck::Complete {
                len: self.total_len,
            }
        } else {
            ImageCheck::Bad
        }
    }

    /// 已推导出的声明总长 (段未读完时为 0)
    pub fn declared_len(&self) -> u64 {
        self.total_len
    }

    /// 段区结束位置 (段未读完时为 0)
    pub fn segments_end(&self) -> u64 {
        self.seg_end
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    extern crate alloc;
    use alloc::vec::Vec;

    /// 构造一个合法镜像: 头 24B + N 个段 + 校验/填充/hash 尾部
    fn build_image(segs: &[u32]) -> Vec<u8> {
        let mut v = alloc::vec![0u8; IMAGE_HEADER_LEN];
        v[0] = 0xE9;
        v[1] = segs.len() as u8;
        for len in segs {
            v.extend_from_slice(&0x3c00_0000u32.to_le_bytes());
            v.extend_from_slice(&len.to_le_bytes());
            v.extend(core::iter::repeat_n(0xAAu8, *len as usize));
        }
        let checksum_end = v.len() as u64 + 1;
        let pad = (TAIL_ALIGN - (checksum_end % TAIL_ALIGN)) % TAIL_ALIGN;
        v.push(0); // 段校验和
        v.extend(core::iter::repeat_n(0u8, pad as usize));
        v.extend(core::iter::repeat_n(0x5Au8, APPENDED_HASH_LEN as usize));
        v
    }

    fn run_all(v: &[u8]) -> (ImageCheck, ImageCheck) {
        let mut vd = ImageValidator::new(&v[..IMAGE_HEADER_LEN]).unwrap();
        let mut last = ImageCheck::Ok { consumed: 0 };
        for chunk in v[IMAGE_HEADER_LEN..].chunks(37) {
            last = vd.feed(chunk);
            if last == ImageCheck::Bad {
                return (last, last);
            }
        }
        (last, vd.finish(v.len() as u64))
    }

    #[test]
    fn valid_image_passes_and_reports_length() {
        let img = build_image(&[100, 2500, 7]);
        let (last, fin) = run_all(&img);
        assert_eq!(
            fin,
            ImageCheck::Complete {
                len: img.len() as u64
            }
        );
        assert!(matches!(
            last,
            ImageCheck::Complete { .. } | ImageCheck::Ok { .. }
        ));
    }

    #[test]
    fn truncated_image_is_rejected() {
        let img = build_image(&[100, 9000, 7]);
        let cut = &img[..img.len() - 500];
        let mut vd = ImageValidator::new(&cut[..IMAGE_HEADER_LEN]).unwrap();
        for chunk in cut[IMAGE_HEADER_LEN..].chunks(64) {
            let c = vd.feed(chunk);
            assert_ne!(c, ImageCheck::Bad);
        }
        assert_eq!(vd.finish(cut.len() as u64), ImageCheck::Bad);
    }
}
