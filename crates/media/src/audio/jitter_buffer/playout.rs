//! 自适应抗抖动缓冲播放出队、截止时间驱动 FEC/PLC、持续欠载平滑淡出与超限裁剪逻辑。
//!
//! @author kongweiguang

use nndesk_session_core::AppError;

use super::{AdaptiveJitterBuffer, JitterPacketDecoder, MAX_CONSECUTIVE_PLC};

impl AdaptiveJitterBuffer {
    /// 在显式播放时间 `now_us` 下弹出可播放样本，返回实际写入的每声道帧数。
    pub fn pop_available_at<D: JitterPacketDecoder>(
        &mut self,
        dst: &mut [f32],
        now_us: u64,
        decoder: &mut D,
    ) -> Result<usize, AppError> {
        let ch = self.channels;
        let requested = dst.len() / ch;
        if requested == 0 {
            dst.fill(0.0);
            return Ok(0);
        }
        let mut produced = 0usize;
        while produced < requested {
            if !self.playing && !self.try_start_playout(now_us, decoder)? {
                break;
            }
            if self.pcm_ring.len() < ch {
                self.drain_in_order(decoder)?;
            }
            if self.pcm_ring.len() >= ch {
                while produced < requested && self.pcm_ring.len() >= ch {
                    let base = produced * ch;
                    let fade = (self.resume_fade_pos < self.fade_frames).then(|| {
                        self.resume_fade_pos += 1;
                        self.resume_fade_pos as f32 / self.fade_frames as f32
                    });
                    for c in 0..ch {
                        let raw = self.pcm_ring.pop_front().unwrap_or(0.0);
                        let out =
                            fade.map_or(raw, |a| self.resume_fade_start[c] * (1.0 - a) + raw * a);
                        dst[base + c] = out;
                        self.last_output_frame[c] = out;
                    }
                    produced += 1;
                }
                continue;
            }
            if self.in_sustained_underrun {
                if self.underrun_fade_pos < self.fade_frames {
                    self.underrun_fade_pos += 1;
                    let gain = 1.0 - (self.underrun_fade_pos as f32 / self.fade_frames as f32);
                    for c in 0..ch {
                        let v = self.underrun_fade_start[c] * gain;
                        dst[produced * ch + c] = v;
                        self.last_output_frame[c] = v;
                    }
                    produced += 1;
                    continue;
                }
                break;
            }
            let Some(exp) = self.expected_seq else { break };
            if now_us < self.timing.packet_deadline_us(exp) {
                break;
            }
            if self.consecutive_plc >= MAX_CONSECUTIVE_PLC {
                self.enter_sustained_underrun(now_us);
                continue;
            }
            self.conceal_or_advance(decoder, now_us)?;
            if self.pcm_ring.len() < ch {
                break;
            }
        }
        if produced * ch < dst.len() {
            dst[produced * ch..].fill(0.0);
        }
        Ok(produced)
    }

    /// 预缓冲满足且到达起播时间后启动播放（起播瞬间按真实时钟重锚）。
    fn try_start_playout<D: JitterPacketDecoder>(
        &mut self,
        now_us: u64,
        decoder: &mut D,
    ) -> Result<bool, AppError> {
        if self.timing.anchor_raw_seq.is_none()
            || now_us < self.timing.anchor_playout_us
            || self.total_queued_frames() < self.timing.target_frames
        {
            return Ok(false);
        }
        if now_us > self.timing.anchor_playout_us {
            let target_us = (self.timing.target_frames as u64).saturating_mul(1_000_000)
                / u64::from(self.sample_rate);
            self.timing.anchor_arrival_us = now_us.saturating_sub(target_us);
            self.timing.recompute_anchor_playout();
        }
        if self.pcm_ring.is_empty() {
            self.drain_in_order(decoder)?;
        }
        while self.buffered_pcm_frames() == 0 {
            let Some(exp) = self.expected_seq else { break };
            if now_us < self.timing.packet_deadline_us(exp) {
                break;
            }
            if self.consecutive_plc < MAX_CONSECUTIVE_PLC {
                self.conceal_or_advance(decoder, now_us)?;
            } else if let Some(next) = self.reorder_ring.earliest_seq() {
                self.expected_seq = Some(next);
                self.consecutive_plc = 0;
                self.drain_in_order(decoder)?;
            } else {
                break;
            }
        }
        if self.buffered_pcm_frames() == 0 {
            return Ok(false);
        }
        self.playing = true;
        self.in_sustained_underrun = false;
        self.consecutive_plc = 0;
        self.resume_fade_start
            .copy_from_slice(&self.last_output_frame);
        self.resume_fade_pos = 0;
        Ok(true)
    }

    /// 连续弹出重排窗口中命中的期望包并送入 `pcm_ring`。
    pub(super) fn drain_in_order<D: JitterPacketDecoder>(
        &mut self,
        decoder: &mut D,
    ) -> Result<(), AppError> {
        while let Some(exp) = self.expected_seq {
            let scratch = &mut self.decode_scratch;
            let Some(ok) = self.reorder_ring.take_seq_with(exp, |_fm, payload| {
                scratch.clear();
                decoder.decode_packet(payload, scratch).is_ok() && !scratch.is_empty()
            }) else {
                break;
            };
            if ok {
                self.consecutive_plc = 0;
            } else {
                self.stats.decode_errors += 1;
                self.fill_plc_or_silence(decoder);
            }
            self.pcm_ring.extend_from_slice(&self.decode_scratch);
            self.expected_seq = Some(exp + 1);
        }
        Ok(())
    }

    /// 截止时间到达仍缺包时执行真带内 FEC 恢复或有界原生 PLC。
    fn conceal_or_advance<D: JitterPacketDecoder>(
        &mut self,
        decoder: &mut D,
        now_us: u64,
    ) -> Result<(), AppError> {
        let Some(exp) = self.expected_seq else {
            return Ok(());
        };
        self.decode_scratch.clear();
        let recovered = self
            .reorder_ring
            .peek_seq(exp + 1)
            .is_some_and(|(fm, next_payload)| {
                let n = ((self.sample_rate as usize) * usize::from(fm) / 1000).max(1);
                decoder
                    .decode_inband_fec(next_payload, n, &mut self.decode_scratch)
                    .unwrap_or_else(|_| {
                        self.stats.decode_errors += 1;
                        false
                    })
            });
        if recovered && !self.decode_scratch.is_empty() {
            self.stats.fec_recovered_frames += 1;
            self.consecutive_plc = 0;
        } else {
            self.fill_plc_or_silence(decoder);
            self.timing.note_instability(now_us, 5);
        }
        self.pcm_ring.extend_from_slice(&self.decode_scratch);
        self.expected_seq = Some(exp + 1);
        Ok(())
    }

    /// 执行一次原生 PLC；失败时重置解码器并填充静音维持时间轴前进。
    fn fill_plc_or_silence<D: JitterPacketDecoder>(&mut self, decoder: &mut D) {
        self.decode_scratch.clear();
        if decoder
            .decode_plc(self.default_frame_samples_per_ch, &mut self.decode_scratch)
            .is_err()
            || self.decode_scratch.is_empty()
        {
            self.stats.decode_errors += 1;
            decoder.reset();
            self.decode_scratch.clear();
            self.decode_scratch
                .resize(self.default_frame_samples_per_ch * self.channels, 0.0);
        }
        self.stats.plc_concealed_frames += 1;
        self.consecutive_plc += 1;
    }

    /// 持续断流达上限后转入 5ms 平滑淡出至静音状态。
    fn enter_sustained_underrun(&mut self, now_us: u64) {
        if self.in_sustained_underrun {
            return;
        }
        self.in_sustained_underrun = true;
        self.stats.sustained_underrun_events += 1;
        self.stats.underrun_events += 1;
        self.underrun_fade_start
            .copy_from_slice(&self.last_output_frame);
        self.underrun_fade_pos = 0;
        self.resume_fade_pos = self.fade_frames;
        self.timing.note_instability(now_us, 10);
    }

    /// 超过自适应上限时原地交叉淡化并精确净裁掉 `trim` 帧。
    pub(super) fn trim_overrun_with_crossfade(&mut self) {
        let pcm_frames = self.buffered_pcm_frames();
        if pcm_frames <= self.upper_trim_frames() || pcm_frames <= self.fade_frames {
            return;
        }
        let trim = pcm_frames
            .saturating_sub(self.timing.target_frames)
            .min(pcm_frames.saturating_sub(self.fade_frames));
        if trim == 0 {
            return;
        }
        self.pcm_ring.trim_front_with_crossfade(
            trim,
            self.fade_frames,
            self.channels,
            &mut self.trim_scratch,
        );
        self.stats.overrun_trim_events += 1;
    }
}
