//! 音量映射 — 用户百分比 (0~100) ↔ ES8311 REG32

/// 用户音量百分比范围 (0 = 静音, 100 = 最大)
pub const VOLUME_MIN: u8 = 0;
pub const VOLUME_MAX: u8 = 100;

/// 最大音量对应的 REG32 (-3dB; 留模拟余量防削顶)
pub const CODEC_REG_MAX: u8 = 185;
/// 最小非零音量对应的 REG32 (-50dB)
pub const CODEC_REG_MIN: u8 = 91;

const _: () = {
    assert!(VOLUME_MIN < VOLUME_MAX);
    assert!(CODEC_REG_MIN < CODEC_REG_MAX);
};

const CODEC_SPAN: u32 = (CODEC_REG_MAX - CODEC_REG_MIN) as u32;
const VOLUME_SPAN: u32 = (VOLUME_MAX - VOLUME_MIN) as u32;

#[inline]
const fn div_round_u32(num: u32, den: u32) -> u32 {
    (num + den / 2) / den
}

/// 百分比 → REG32（0 为静音；1..=100 线性映射到 `[CODEC_REG_MIN, CODEC_REG_MAX]`）
#[must_use]
pub const fn percent_to_codec(percent: u8) -> u8 {
    if percent == VOLUME_MIN {
        return 0;
    }

    let p = percent.clamp(VOLUME_MIN + 1, VOLUME_MAX) as u32;
    let norm = div_round_u32((p - 1) * VOLUME_SPAN, VOLUME_SPAN - 1);
    let reg = CODEC_REG_MIN as u32 + div_round_u32(norm * CODEC_SPAN, VOLUME_SPAN);

    reg.min(CODEC_REG_MAX as u32) as u8
}

/// REG32 → 百分比（0 为静音；非零钳制到 `[CODEC_REG_MIN, CODEC_REG_MAX]` 后映射回 `1..=100`）
#[must_use]
pub const fn codec_to_percent(reg: u8) -> u8 {
    if reg == 0 {
        return VOLUME_MIN;
    }

    let clamped = reg.clamp(CODEC_REG_MIN, CODEC_REG_MAX);
    let offset = (clamped - CODEC_REG_MIN) as u32;
    let p = div_round_u32(offset * (VOLUME_SPAN - 1), CODEC_SPAN);

    (VOLUME_MIN + 1 + p as u8).min(VOLUME_MAX)
}

/// 在当前百分比上增减 `delta`，结果钳制到 `[VOLUME_MIN, VOLUME_MAX]`
#[must_use]
pub const fn adjust_volume(current: u8, delta: i16) -> u8 {
    let base = current.clamp(VOLUME_MIN, VOLUME_MAX) as i32;
    let next = base + delta as i32;
    next.clamp(VOLUME_MIN as i32, VOLUME_MAX as i32) as u8
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_to_codec_bounds() {
        assert_eq!(percent_to_codec(0), 0);
        assert_eq!(percent_to_codec(1), CODEC_REG_MIN);
        assert_eq!(percent_to_codec(100), CODEC_REG_MAX);
        assert_eq!(percent_to_codec(150), CODEC_REG_MAX);
        // 100% 不能进入 +dB 区 (REG > 191 会削顶): 由 CODEC_REG_MAX 常量保证
    }

    #[test]
    fn percent_to_codec_monotonic() {
        let a = percent_to_codec(20);
        let b = percent_to_codec(50);
        let c = percent_to_codec(80);
        assert!(a < b && b < c);
        assert_eq!(percent_to_codec(60), 147);
    }

    #[test]
    fn codec_to_percent_bounds() {
        assert_eq!(codec_to_percent(0), 0);
        assert_eq!(codec_to_percent(CODEC_REG_MAX), 100);
        assert_eq!(codec_to_percent(255), 100);
    }

    #[test]
    fn roundtrip_approx() {
        for p in [0, 1, 10, 25, 50, 60, 75, 90, 100] {
            let reg = percent_to_codec(p);
            let back = codec_to_percent(reg);
            assert!(
                (p as i32 - back as i32).abs() <= 1,
                "roundtrip failed: {p} -> {reg} -> {back}"
            );
        }
    }

    #[test]
    fn adjust_volume_clamps() {
        assert_eq!(adjust_volume(0, -10), 0);
        assert_eq!(adjust_volume(100, 10), 100);
        assert_eq!(adjust_volume(50, 10), 60);
        assert_eq!(adjust_volume(50, -10), 40);
        assert_eq!(adjust_volume(0, 5), 5);
    }
}
