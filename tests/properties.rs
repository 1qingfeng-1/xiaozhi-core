//! 协议/清单解析器的属性测试 (host only)
//!
//! 目标不是覆盖业务逻辑 (已有单元测试), 而是验证: 任意输入不 panic、
//! 编解码往返一致、长度边界不越界。发现 panic 时 proptest 会给出最小化输入。

use proptest::prelude::*;
use xiaozhi_core::{mqtt, ota, server_msg, udp, ws};

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// 任意字节流都不应让 WS 解析器 panic
    #[test]
    fn ws_parse_never_panics(data in prop::collection::vec(any::<u8>(), 0..128)) {
        let _ = ws::header_len(&data);
        let _ = ws::parse_header(&data, 4096);
    }

    /// 客户端帧编码 → 解析 → 解掩码应还原原始 payload
    #[test]
    fn ws_roundtrip(
        opcode in prop::sample::select(vec![0x1u8, 0x2u8]),
        payload in prop::collection::vec(any::<u8>(), 0..4096),
        mask in any::<[u8; 4]>(),
    ) {
        let mut frame = vec![0u8; payload.len() + ws::MAX_HEADER];
        let n = ws::encode_client_frame(opcode, &payload, mask, &mut frame)
            .expect("frame buffer is sized for the header + payload");
        let hdr = ws::parse_header(&frame[..n], 4096).expect("self-encoded frame must parse");
        prop_assert_eq!(hdr.opcode, opcode);
        prop_assert_eq!(hdr.payload_len, payload.len());
        prop_assert_eq!(hdr.mask, mask);

        let mut body = frame[hdr.header_len..n].to_vec();
        ws::unmask(&mut body, hdr.mask);
        prop_assert_eq!(body, payload);
    }

    /// UDP 包头字段往返一致 (payload 长度被 u16 限制)
    #[test]
    fn udp_header_roundtrip(
        base in any::<[u8; 16]>(),
        payload_len in 0u16..=u16::MAX,
        timestamp in any::<u32>(),
        sequence in any::<u32>(),
    ) {
        let built = udp::build_header(&base, payload_len as usize, timestamp, sequence)
            .expect("payload_len fits in u16");
        let parsed = udp::parse_header(&built).expect("built header is 16 bytes");
        prop_assert_eq!(parsed.payload_len, payload_len);
        prop_assert_eq!(parsed.timestamp, timestamp);
        prop_assert_eq!(parsed.sequence, sequence);
        prop_assert_eq!(parsed.msg_type, base[0]);
        prop_assert_eq!(parsed.flags, base[1]);
        prop_assert_eq!(parsed.ssrc, u32::from_be_bytes([base[4], base[5], base[6], base[7]]));
    }

    /// 任意字节流都不应让 UDP 解析器 panic
    #[test]
    fn udp_parse_never_panics(data in prop::collection::vec(any::<u8>(), 0..64)) {
        let _ = udp::parse_header(&data);
    }

    /// 十六进制解码与编码互逆
    #[test]
    fn hex_roundtrip(bytes in any::<[u8; 8]>()) {
        let text: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        prop_assert_eq!(udp::decode_hex::<8>(&text), Some(bytes));
    }

    /// 任意 JSON/文本输入都不应让 OTA 清单解析 panic
    #[test]
    fn ota_manifest_never_panics(body in any::<String>()) {
        let _ = ota::parse_manifest(&body);
    }

    /// 任意文本输入都不应让服务器消息解析 panic
    #[test]
    fn server_msg_never_panics(text in any::<String>()) {
        let _ = server_msg::parse(&text);
    }

    /// 任意字节流都不应让 MQTT 解码 panic
    #[test]
    fn mqtt_decode_never_panics(data in prop::collection::vec(any::<u8>(), 0..256)) {
        let _ = mqtt::decode(&data);
    }

    /// 二级引导器选槽安全性质: 任意前置状态 + 写入一个新镜像 (NEW 在 next_write
    /// 指向的「另一槽」) + 两次 boot_decide — 若另一条在写入后仍可启动,
    /// 则第二次 boot 的 slot 必不等于新镜像所在槽 (未确认的新镜像崩溃重启后
    /// 不会抢走仍可启动的旧槽)。
    #[test]
    fn boot_decide_never_selects_unconfirmed_new_image_over_bootable_other(
        s0 in any::<u32>(),
        s1 in any::<u32>(),
        st0 in prop::sample::select(vec![
            ota::OtaImageState::Undefined,
            ota::OtaImageState::New,
            ota::OtaImageState::PendingVerify,
            ota::OtaImageState::Valid,
            ota::OtaImageState::Invalid,
            ota::OtaImageState::Aborted,
        ]),
        st1 in prop::sample::select(vec![
            ota::OtaImageState::Undefined,
            ota::OtaImageState::New,
            ota::OtaImageState::PendingVerify,
            ota::OtaImageState::Valid,
            ota::OtaImageState::Invalid,
            ota::OtaImageState::Aborted,
        ]),
        corrupt0 in any::<bool>(),
        corrupt1 in any::<bool>(),
    ) {
        let mut e0 = ota::OtaDataEntry::new(s0, "old", st0);
        let mut e1 = ota::OtaDataEntry::new(s1, "old", st1);
        if corrupt0 {
            e0.crc ^= 0x5A5A_5A5A;
        }
        if corrupt1 {
            e1.crc ^= 0x5A5A_5A5A;
        }
        let entries = [e0, e1];

        // 1) 写入新镜像: NEW, 落在 next_write 指向的目标槽
        let (new_seq, target_slot) = ota::next_write(&entries, 2);
        let other = 1 - target_slot;
        let mut after_write = entries;
        let old_other = after_write[other];
        after_write[target_slot] =
            ota::OtaDataEntry::new(new_seq, "new", ota::OtaImageState::New);
        // 前提:
        // - 另一条在写入后仍可启动 (未被新镜像的写入/擦除破坏);
        // - 该条按引导器映射 (seq-1)%2 落到的槽不是新镜像所在槽。
        //   前置状态的 seq 奇偶可能与条目不匹配 (两条可映射到同一个槽),
        //   那种病态状态不算「NEW 在另一槽」, 且其 slot 冲突是 T10/T15 记录
        //   的模型性质而非回滚缺陷。
        prop_assume!(old_other.is_bootable());
        let old_slot = (old_other.ota_seq.wrapping_sub(1) % 2) as usize;
        prop_assume!(old_slot != target_slot);

        // 2) 第一次 boot
        let d1 = ota::boot_decide(&after_write, 2);
        let mut state = after_write;
        for &(idx, entry) in &d1.writes {
            state[idx] = entry;
        }

        // 3) 第二次 boot (新镜像未确认, 模拟崩溃重启)
        let d2 = ota::boot_decide(&state, 2);
        if state[other].is_bootable() {
            prop_assert_ne!(d2.slot, target_slot);
        }
    }
}
