//! TDM 槽位解包、软件增益、峰值限幅与能量 VAD（`no_std`，输入为小端 `i16` DMA 字节流）。

const SAMPLE_BYTES: usize = core::mem::size_of::<i16>();

/// 从交错小端 `i16` 帧中提取单个槽位，返回写入样本数。
pub fn extract_slot(frames: &[u8], slot_count: usize, slot_index: usize, out: &mut [i16]) -> usize {
    if slot_count == 0 || slot_index >= slot_count {
        return 0;
    }
    let frame_bytes = slot_count * SAMPLE_BYTES;
    let slot_offset = slot_index * SAMPLE_BYTES;

    frames
        .chunks_exact(frame_bytes)
        .zip(out.iter_mut())
        .map(|(frame, dst)| {
            let bytes = [frame[slot_offset], frame[slot_offset + 1]];
            *dst = i16::from_le_bytes(bytes);
        })
        .count()
}

/// 从立体声小端 `i16` 帧中提取交错 `L, R` 样本，返回写入的样本数（偶数）。
pub fn extract_two_slots(frames: &[u8], out_lr: &mut [i16]) -> usize {
    let stereo_bytes = 2 * SAMPLE_BYTES;
    let mut written = 0;

    for (frame, dst) in frames
        .chunks_exact(stereo_bytes)
        .zip(out_lr.chunks_exact_mut(2))
    {
        dst[0] = i16::from_le_bytes([frame[0], frame[1]]);
        dst[1] = i16::from_le_bytes([frame[2], frame[3]]);
        written += 2;
    }
    written
}

/// 按百分比施加饱和软件增益（`100` 为 0 dB，`0` 为静音）。
pub fn apply_gain_percent(samples: &mut [i16], gain_percent: u16) {
    let gain = i32::from(gain_percent);
    for s in samples {
        let scaled = i32::from(*s) * gain / 100;
        *s = scaled.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
    }
}

/// 整帧等比限幅，使绝对峰值不超过 `ceiling`；返回是否触发限幅。
pub fn limit_peak(samples: &mut [i16], ceiling: i16) -> bool {
    let Some(peak) = samples.iter().map(|&s| i32::from(s).abs()).max() else {
        return false;
    };
    let ceiling = i32::from(ceiling.max(1));
    if peak <= ceiling {
        return false;
    }
    for s in samples {
        let scaled = i32::from(*s) * ceiling / peak;
        *s = scaled.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
    }
    true
}

/// 上行链路处理：先增益再限幅，返回是否触发限幅。
pub fn condition_for_uplink(samples: &mut [i16], gain_percent: u16, ceiling: i16) -> bool {
    apply_gain_percent(samples, gain_percent);
    limit_peak(samples, ceiling)
}

/// 计算帧均值（DC 偏置）与去均值后的 RMS。
pub fn level_stats(samples: &[i16]) -> (i32, i32) {
    let n = samples.len();
    if n == 0 {
        return (0, 0);
    }

    let sum: i64 = samples.iter().map(|&s| i64::from(s)).sum();
    let mean = (sum / n as i64) as i32;

    let dev_sq_sum: u64 = samples
        .iter()
        .map(|&s| {
            let d = i64::from(s) - i64::from(mean);
            (d * d) as u64
        })
        .sum();

    let rms = ((dev_sq_sum / n as u64) as f64).sqrt();
    // ESP32-S3 no_std 下若无 libm/f64，可改回整数平方根（见下方说明）
    let _ = rms;
    let rms_int = (dev_sq_sum / n as u64).isqrt() as i32;
    (mean, rms_int)
}

/// 去 DC 后的能量 VAD。
pub fn is_voice_active(samples: &[i16], threshold: i16) -> bool {
    if samples.is_empty() {
        return false;
    }
    let (_, rms) = level_stats(samples);
    rms >= i32::from(threshold)
}

/// WakeNet 输入条件化：在 `i32` 域去 DC 并按 AC 峰值自适应压低增益，返回实际增益（%）。
pub fn condition_wakenet_block(frame: &mut [i16], gain_percent: i32, target_peak: i32) -> i32 {
    if frame.is_empty() {
        return gain_percent;
    }

    let sum: i64 = frame.iter().map(|&s| i64::from(s)).sum();
    let mean = (sum / frame.len() as i64) as i32;

    let peak = frame
        .iter()
        .map(|&s| (i32::from(s) - mean).abs())
        .max()
        .unwrap_or(0);

    if peak == 0 {
        frame.fill(0);
        return 0;
    }

    let max_gain = i64::from(gain_percent.max(0));
    let cap_gain = (i64::from(target_peak.max(1)) * 100) / i64::from(peak);
    let gain = max_gain.min(cap_gain);

    for s in frame.iter_mut() {
        let centered = i64::from(*s) - i64::from(mean);
        let out = (centered * gain) / 100;
        *s = out.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16;
    }

    gain as i32
}


#[cfg(test)]
mod tests {
    use super::*;

    fn pack_le<const N: usize>(frames: &[[i16; N]], buf: &mut [u8]) -> usize {
        let mut len = 0;
        for frame in frames {
            for sample in frame {
                buf[len..len + 2].copy_from_slice(&sample.to_le_bytes());
                len += 2;
            }
        }
        len
    }

    fn alternating(amp: i16, active_len: usize) -> [i16; 16] {
        let mut buf = [0i16; 16];
        for (i, s) in buf.iter_mut().enumerate().take(active_len) {
            *s = if i % 2 == 0 { amp } else { -amp };
        }
        buf
    }

    #[test]
    fn extract_slot_reads_target_channel_and_clamps() {
        let mut raw = [0u8; 18];
        let len = pack_le(&[[100, -200, 300], [-400, 500, -600], [7, 8, 9]], &mut raw);

        let mut out = [0i16; 4];
        assert_eq!(extract_slot(&raw[..len], 3, 0, &mut out), 3);
        assert_eq!(&out[..3], &[100, -400, 7]);

        assert_eq!(extract_slot(&raw[..len], 3, 1, &mut out), 3);
        assert_eq!(&out[..3], &[-200, 500, 8]);

        assert_eq!(extract_slot(&raw[..len], 3, 2, &mut out), 3);
        assert_eq!(&out[..3], &[300, -600, 9]);

        let mut small = [0i16; 2];
        assert_eq!(extract_slot(&raw[..len], 3, 1, &mut small), 2);
        assert_eq!(small, [-200, 500]);
    }

    #[test]
    fn extract_slot_rejects_invalid_params() {
        let mut out = [0i16; 4];
        assert_eq!(extract_slot(&[], 2, 0, &mut out), 0);
        assert_eq!(extract_slot(&[0u8; 3], 2, 0, &mut out), 0);
        assert_eq!(extract_slot(&[0u8; 8], 2, 2, &mut out), 0);
        assert_eq!(extract_slot(&[0u8; 8], 0, 0, &mut out), 0);
    }

    #[test]
    fn extract_two_slots_preserves_lr_and_drops_incomplete_tail() {
        let mut raw = [0u8; 16];
        let len = pack_le(
            &[[100, -200], [-300, 400], [500, -600], [700, -800]],
            &mut raw,
        );

        let mut out = [0i16; 8];
        assert_eq!(extract_two_slots(&raw[..len], &mut out), 8);
        assert_eq!(out, [100, -200, -300, 400, 500, -600, 700, -800]);

        let mut small = [0i16; 4];
        assert_eq!(extract_two_slots(&raw[..len], &mut small), 4);
        assert_eq!(small, [100, -200, -300, 400]);

        let mut partial = [0i16; 4];
        assert_eq!(extract_two_slots(&raw[..7], &mut partial), 2);
        assert_eq!(&partial[..2], &[100, -200]);

        let le_extremes = [0xFF, 0x7F, 0x00, 0x80];
        assert_eq!(extract_two_slots(&le_extremes, &mut partial), 2);
        assert_eq!(&partial[..2], &[i16::MAX, i16::MIN]);
    }

    #[test]
    fn gain_scales_saturates_and_mutes() {
        let mut identity = [0, 1, -1, i16::MAX, i16::MIN];
        apply_gain_percent(&mut identity, 100);
        assert_eq!(identity, [0, 1, -1, i16::MAX, i16::MIN]);

        let mut clipped = [20_000, -20_000];
        apply_gain_percent(&mut clipped, 200);
        assert_eq!(clipped, [i16::MAX, i16::MIN]);

        let mut muted = [1234, -5678];
        apply_gain_percent(&mut muted, 0);
        assert_eq!(muted, [0, 0]);

        let mut half = [100, -100];
        apply_gain_percent(&mut half, 50);
        assert_eq!(half, [50, -50]);
    }

    #[test]
    fn limit_peak_and_uplink_conditioning() {
        let mut untouched = [100, -200, 300];
        assert!(!limit_peak(&mut untouched, 1000));
        assert_eq!(untouched, [100, -200, 300]);

        let mut scaled = [30_000, -15_000, 0];
        assert!(limit_peak(&mut scaled, 3000));
        assert_eq!(scaled, [3000, -1500, 0]);

        let mut neg_peak = [100, i16::MIN];
        assert!(limit_peak(&mut neg_peak, 16_384));
        assert_eq!(neg_peak, [50, -16_384]);

        let mut uplink = [1000, -1000, 4000, -4000];
        assert!(condition_for_uplink(&mut uplink, 150, 3000));
        assert_eq!(uplink, [750, -750, 3000, -3000]);

        let mut uplink_ok = [1000, -1000];
        assert!(!condition_for_uplink(&mut uplink_ok, 150, 3000));
        assert_eq!(uplink_ok, [1500, -1500]);
    }

    #[test]
    fn stats_and_vad_reject_dc_and_detect_ac() {
        assert_eq!(level_stats(&[]), (0, 0));
        assert_eq!(level_stats(&[100, -100, 100, -100]), (0, 100));
        assert_eq!(level_stats(&[1000; 4]), (1000, 0));

        assert!(!is_voice_active(&[], 100));
        assert!(!is_voice_active(&[0; 4], 100));
        assert!(!is_voice_active(&[5000; 16], 100));
        assert!(!is_voice_active(&[10, -10, 10, -10], 100));
        assert!(is_voice_active(&[100, -100, 100, -100], 100));
        assert!(is_voice_active(&alternating(1000, 16), 500));

        let mut dc_plus_ac = [0i16; 16];
        for (i, s) in dc_plus_ac.iter_mut().enumerate() {
            *s = 2000 + if i % 2 == 0 { 300 } else { -300 };
        }
        assert!(is_voice_active(&dc_plus_ac, 100));
    }

    #[test]
    fn wakenet_block_removes_dc_and_caps_loud_peaks() {
        let mut normal = [0i16; 64];
        for (i, s) in normal.iter_mut().enumerate() {
            *s = 3000 + if i % 2 == 0 { 100 } else { -100 };
        }
        assert_eq!(condition_wakenet_block(&mut normal, 1500, 30_000), 1500);
        assert_eq!((normal[0], normal[1]), (1500, -1500));
        assert_eq!(level_stats(&normal).0, 0);

        let mut loud = [0i16; 64];
        for (i, s) in loud.iter_mut().enumerate() {
            *s = if i % 2 == 0 { 3000 } else { -3000 };
        }
        assert_eq!(condition_wakenet_block(&mut loud, 1500, 30_000), 1000);
        assert_eq!((loud[0], loud[1]), (30_000, -30_000));

        let mut square = [0i16; 512];
        for (i, s) in square.iter_mut().enumerate() {
            *s = if i % 2 == 0 { i16::MAX } else { i16::MIN };
        }
        assert_eq!(condition_wakenet_block(&mut square, 1500, 30_000), 91);
        assert!(square.iter().all(|&s| s.abs() <= 30_000));
        assert!(level_stats(&square).0.abs() <= 1);

        let mut asym = [0i16; 512];
        for (i, s) in asym.iter_mut().enumerate() {
            *s = if i % 3 == 0 { i16::MIN } else { i16::MAX };
        }
        let gain = condition_wakenet_block(&mut asym, 1500, 30_000);
        assert!((1..100).contains(&gain));
        assert!(asym.iter().all(|&s| s.abs() <= 30_000));
        assert!(level_stats(&asym).0.abs() <= 2);

        let mut dc_only = [123i16; 32];
        assert_eq!(condition_wakenet_block(&mut dc_only, 1500, 30_000), 0);
        assert!(dc_only.iter().all(|&s| s == 0));

        let mut empty: [i16; 0] = [];
        assert_eq!(condition_wakenet_block(&mut empty, 1500, 30_000), 1500);
    }
}
