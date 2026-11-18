//! 聆听回合结束策略 — 纯逻辑, host 可单测
//!
//! 输入每个采集块的 VAD 有声时长与块时长, 输出是否应收尾 (auto 模式)。
//! 时间语义与固件原实现一致:
//! - 前 `warmup_ms` 内不把有声计入 (codec/DMA 上电瞬态);
//! - 累计有声 ≥ `min_voiced_ms` 才认为用户说过话;
//! - 说过话后持续静音 `silence_ms` → 收尾;
//! - 从未说过话则 `no_voice_ms` 后收尾;
//! - `mic_muted` 阻止"有声"判定 (但不阻止静音累计);
//! - `in_grace` 同时阻止有声与静音累计 (播报尾音保护)。

use crate::audio::capture::is_voice_active;
use crate::audio::wake::zero_crossing_permille;

/// 统计一块 PCM 中「人声」子块的累计时长（毫秒）
///
/// 子块需同时满足能量 VAD 与 ZCR 上限（人声浊音集中在低频），
/// 避免键盘敲击/宽带瞬态被计入"说过话"。最后不足一个子块的部分
/// 按实际长度折算。
pub fn voiced_ms(
    samples: &[i16],
    frame_samples: usize,
    threshold: i16,
    max_zcr_permille: u32,
    sample_rate: u32,
) -> u64 {
    if frame_samples == 0 || sample_rate == 0 {
        return 0;
    }
    samples
        .chunks(frame_samples)
        .filter(|chunk| {
            is_voice_active(chunk, threshold) && zero_crossing_permille(chunk) <= max_zcr_permille
        })
        .map(|chunk| chunk.len() as u64 * 1000 / sample_rate as u64)
        .sum()
}

/// 回合结束参数
#[derive(Debug, Clone, Copy)]
pub struct ListenTurnConfig {
    pub warmup_ms: u64,
    pub min_voiced_ms: u64,
    pub silence_ms: u64,
    pub no_voice_ms: u64,
}

impl Default for ListenTurnConfig {
    fn default() -> Self {
        Self {
            warmup_ms: 600,
            min_voiced_ms: 250,
            // 仅作 `silence_threshold_ms()` 的语义占位: 实际阈值按已说时长
            // 动态计算 (见 listen.rs `silence_threshold_ms`)。
            silence_ms: 1_500,
            no_voice_ms: 12_000,
        }
    }
}

/// 聆听回合跟踪
#[derive(Debug, Clone, Copy)]
pub struct ListenTurn {
    cfg: ListenTurnConfig,
    total_ms: u64,
    voiced_ms: u64,
    silence_ms: u64,
    heard: bool,
}

impl ListenTurn {
    pub const fn new(cfg: ListenTurnConfig) -> Self {
        Self {
            cfg,
            total_ms: 0,
            voiced_ms: 0,
            silence_ms: 0,
            heard: false,
        }
    }

    pub fn reset(&mut self) {
        self.total_ms = 0;
        self.voiced_ms = 0;
        self.silence_ms = 0;
        self.heard = false;
    }

    pub fn total_ms(&self) -> u64 {
        self.total_ms
    }

    pub fn voiced_ms(&self) -> u64 {
        self.voiced_ms
    }

    pub fn silence_ms(&self) -> u64 {
        self.silence_ms
    }

    pub fn heard(&self) -> bool {
        self.heard
    }

    /// 是否应结束本回合 (auto 模式)
    ///
    /// 静音阈值**自适应已说时长**: 长句中间常有换气/思考停顿, 固定 900ms
    /// 会把「话还没说完」判成结束 (真机: 服务器提前开始回答); 固定 1500ms
    /// 又让短问句的响应偏慢。因此说得越久越宽容:
    ///   1s 语音 → ~800ms 静音即收尾 (短问句快)
    ///   6s 语音 → ~1800ms 静音才收尾 (长句容忍停顿)
    pub fn should_stop(&self) -> bool {
        if !self.heard {
            return self.total_ms >= self.cfg.no_voice_ms;
        }
        self.silence_ms >= self.silence_threshold_ms()
    }

    /// 当前回合的动态静音阈值 (ms)
    pub fn silence_threshold_ms(&self) -> u64 {
        // 400 + voiced/4, 下限 800 上限 1800
        (400 + self.voiced_ms / 4).clamp(800, 1_800)
    }

    /// 喂入一个采集块
    ///
    /// `block_voiced_ms`: 块内 60ms 子块的有声时长之和;
    /// `block_ms`: 块总时长; `mic_muted`: 提示音/唤醒静音窗; `in_grace`:
    /// TTS 结束后的尾音保护窗。返回是否应结束回合。
    pub fn feed(
        &mut self,
        block_voiced_ms: u64,
        block_ms: u64,
        mic_muted: bool,
        in_grace: bool,
    ) -> bool {
        self.total_ms = self.total_ms.saturating_add(block_ms);
        let warmup = self.total_ms <= self.cfg.warmup_ms;
        let voiced_ms = if warmup { 0 } else { block_voiced_ms };
        self.voiced_ms = self.voiced_ms.saturating_add(voiced_ms);
        if self.voiced_ms >= self.cfg.min_voiced_ms {
            self.heard = true;
        }
        let voiced = voiced_ms > 0 && !mic_muted && !in_grace;
        if voiced {
            self.silence_ms = 0;
        } else if self.heard && !in_grace {
            self.silence_ms = self.silence_ms.saturating_add(block_ms);
        }
        self.should_stop()
    }
}

impl Default for ListenTurn {
    fn default() -> Self {
        Self::new(ListenTurnConfig::default())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    const FRAME: u64 = 60;
    const RATE: u32 = 16_000;

    /// 200Hz 方波 (16kHz 下 80 点/周期), 模拟人声浊音 (低 ZCR)
    fn speech_like(n: usize, amp: i16) -> Vec<i16> {
        (0..n)
            .map(|i| if i % 80 < 40 { amp } else { -amp })
            .collect()
    }

    /// 逐点交替 (最高频), 模拟键盘/宽带瞬态 (高 ZCR)
    fn transient_like(n: usize, amp: i16) -> Vec<i16> {
        (0..n)
            .map(|i| if i % 2 == 0 { amp } else { -amp })
            .collect()
    }

    #[test]
    fn voiced_ms_counts_speech_like_chunks() {
        // 1600 样本 = 960 (60ms) + 640 (40ms), 两段都是人声
        let pcm = speech_like(1600, 2000);
        assert_eq!(voiced_ms(&pcm, 960, 300, 250, RATE), 100);
    }

    #[test]
    fn voiced_ms_rejects_broadband_transients() {
        let pcm = transient_like(1600, 2000);
        assert_eq!(voiced_ms(&pcm, 960, 300, 250, RATE), 0);
    }

    #[test]
    fn voiced_ms_mixes_speech_and_transient_chunks() {
        let mut pcm = speech_like(960, 2000);
        pcm.extend_from_slice(&transient_like(640, 2000));
        assert_eq!(voiced_ms(&pcm, 960, 300, 250, RATE), 60);
    }

    #[test]
    fn voiced_ms_handles_degenerate_inputs() {
        let pcm = speech_like(320, 2000);
        assert_eq!(voiced_ms(&pcm, 0, 300, 250, RATE), 0);
        assert_eq!(voiced_ms(&pcm, 960, 300, 250, 0), 0);
        // 不足一个子块也按实际长度折算 (320 样本 = 20ms)
        assert_eq!(voiced_ms(&pcm, 960, 300, 250, RATE), 20);
    }

    #[test]
    fn speech_then_silence_stops() {
        let mut t = ListenTurn::default();
        // warmup: 即使有声也不计入
        for _ in 0..10 {
            assert!(!t.feed(FRAME, FRAME, false, false));
        }
        // 连续 5 帧有声 (300ms) → heard
        for _ in 0..5 {
            assert!(!t.feed(FRAME, FRAME, false, false));
        }
        assert!(t.heard());
        assert_eq!(t.voiced_ms(), 300);
        // 短句 (300ms 语音) → 阈值取下限 800ms, 第 14 帧 (840ms) 收尾
        let threshold = t.silence_threshold_ms();
        assert_eq!(threshold, 800);
        let frames = (threshold / FRAME) as usize;
        for i in 0..=frames {
            let stop = t.feed(0, FRAME, false, false);
            assert_eq!(stop, i == frames, "frame {i}");
        }
    }

    #[test]
    fn silence_without_speech_times_out() {
        let mut t = ListenTurn::default();
        // warmup 之后仍无有声, 12s 收尾
        let frames = 12_000 / FRAME;
        for i in 0..frames {
            let stop = t.feed(0, FRAME, false, false);
            assert!(!stop || i + 1 == frames);
        }
        assert!(!t.heard());
        assert!(t.should_stop());
    }

    #[test]
    fn mic_mute_blocks_voiced_but_not_silence() {
        let mut t = ListenTurn::default();
        for _ in 0..10 {
            t.feed(0, FRAME, false, false);
        }
        for _ in 0..5 {
            t.feed(FRAME, FRAME, false, false); // 300ms 有声 → heard
        }
        // 静音窗内: 有声判定被阻止, 静音继续累计
        for _ in 0..10 {
            t.feed(FRAME, FRAME, true, false);
        }
        assert!(t.silence_ms() >= 600);
        assert!(t.voiced_ms() >= 300);
    }

    #[test]
    fn silence_threshold_grows_with_speech_length() {
        let mut short = ListenTurn::default();
        for _ in 0..10 {
            short.feed(0, FRAME, false, false);
        }
        for _ in 0..17 {
            short.feed(FRAME, FRAME, false, false); // ≈1s 有声
        }
        // 短问句: 阈值 ≈ 400 + 1020/4 = 655 → 下限 800
        assert_eq!(short.silence_threshold_ms(), 800);

        let mut long = ListenTurn::default();
        for _ in 0..10 {
            long.feed(0, FRAME, false, false);
        }
        for _ in 0..100 {
            long.feed(FRAME, FRAME, false, false); // 6s 有声
        }
        // 长句: 400 + 6000/4 = 1900 → 上限 1800, 容忍换气停顿
        assert_eq!(long.silence_threshold_ms(), 1_800);
    }

    #[test]
    fn long_speech_tolerates_mid_sentence_pause() {
        // 回归: 固定 900ms 会把 6s 长句里的 1.2s 换气停顿判成说完,
        // 表现为"话还没说完服务器就开始回答"。
        let mut t = ListenTurn::default();
        for _ in 0..10 {
            t.feed(0, FRAME, false, false);
        }
        for _ in 0..100 {
            t.feed(FRAME, FRAME, false, false); // 6s 说话
        }
        let mut stopped = false;
        for _ in 0..20 {
            stopped |= t.feed(0, FRAME, false, false); // 1.2s 停顿
        }
        assert!(!stopped, "长句中的 1.2s 停顿不应结束回合");
        // 继续说完再接 1.9s 静音才收尾
        for _ in 0..20 {
            t.feed(FRAME, FRAME, false, false);
        }
        let mut ended = false;
        for _ in 0..32 {
            ended |= t.feed(0, FRAME, false, false);
        }
        assert!(ended);
    }

    #[test]
    fn short_question_ends_quickly() {
        // 短问句 (≈0.5s 语音) 不应让用户等 1.5s+: 800ms 静音即收尾
        let mut t = ListenTurn::default();
        for _ in 0..10 {
            t.feed(0, FRAME, false, false);
        }
        for _ in 0..9 {
            t.feed(FRAME, FRAME, false, false);
        }
        let mut stopped = false;
        for _ in 0..14 {
            stopped |= t.feed(0, FRAME, false, false); // 840ms
        }
        assert!(stopped);
    }

    #[test]
    fn grace_blocks_both() {
        let mut t = ListenTurn::default();
        for _ in 0..10 {
            t.feed(0, FRAME, false, false);
        }
        for _ in 0..5 {
            t.feed(FRAME, FRAME, false, false);
        }
        let before = t.silence_ms();
        for _ in 0..10 {
            t.feed(FRAME, FRAME, false, true); // grace: 不累计静音
        }
        assert_eq!(t.silence_ms(), before);
        assert!(!t.should_stop());
    }

    #[test]
    fn short_voice_does_not_set_heard() {
        let mut t = ListenTurn::default();
        for _ in 0..10 {
            t.feed(0, FRAME, false, false);
        }
        // 仅 120ms 有声 (<250ms) → 不认为说过话
        t.feed(FRAME, FRAME, false, false);
        t.feed(FRAME, FRAME, false, false);
        assert!(!t.heard());
        // 之后静音不会按 1500ms 收尾, 而是等 12s
        for _ in 0..30 {
            assert!(!t.feed(0, FRAME, false, false));
        }
    }
}
