//! Agent voice playback for Live mode: PCM16, 24 kHz, mono `VoiceOut` frames
//! in, the playback device's mix format out.
//!
//! Only the queuing and conversion live here, OS-neutral and unit-tested on
//! any OS; `freefall-windows::win::audio_out` is the WASAPI render thread that
//! pulls device frames from [`Playback::render`]. The ring is bounded (two
//! seconds): a slow or stuck device never makes writes block or the queue grow
//! without end, the oldest samples are dropped instead. Underruns are silence
//! and the stream resumes where it left off; [`Playback::clear`] is a barge-in
//! or the end of Live.

use std::collections::VecDeque;

use crate::voice::{RATE, SampleFormat};

/// The most audio kept queued at 24 kHz: two seconds, PCM16 mono.
pub const MAX_QUEUED_SAMPLES: usize = RATE as usize * 2;

/// What the playback device can take: its mix format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceFormat {
    pub rate: u32,
    pub channels: u16,
    pub format: SampleFormat,
}

/// Bounded 24 kHz queue and linear-interpolation resampler to the device rate.
pub struct Playback {
    device: DeviceFormat,
    /// Queued 24 kHz mono samples; `buf[0]` is input sample `base`.
    buf: VecDeque<f32>,
    /// The next output frame's position in 1/device.rate input units:
    /// source index `pos / rate`, fraction `(pos % rate) / rate`.
    pos: u64,
    /// The input index `buf[0]` holds.
    base: u64,
    capacity: usize,
    dropped: u64,
}

impl Playback {
    pub fn new(rate: u32, channels: u16, format: SampleFormat) -> Result<Playback, String> {
        if rate == 0 {
            return Err("playback device with a sample rate of 0".into());
        }
        if channels == 0 {
            return Err("playback device with no channels".into());
        }
        Ok(Playback {
            device: DeviceFormat { rate, channels, format },
            buf: VecDeque::new(),
            pos: 0,
            base: 0,
            capacity: MAX_QUEUED_SAMPLES,
            dropped: 0,
        })
    }

    pub fn device(&self) -> DeviceFormat {
        self.device
    }

    /// Samples queued at 24 kHz, not counting the one-sample lookahead.
    pub fn queued(&self) -> usize {
        self.buf.len()
    }

    /// Samples dropped because the queue was full (oldest first).
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Bytes in one device frame.
    pub fn frame_bytes(&self) -> usize {
        self.device.format.bytes() * self.device.channels as usize
    }

    /// Queue PCM16 little-endian mono at 24 kHz (a `VoiceOut` payload). Never
    /// blocks: when the queue is full the oldest samples are dropped, so the
    /// newest words always play. Returns how many samples were taken.
    pub fn push_pcm16(&mut self, pcm: &[u8]) -> Result<usize, String> {
        if pcm.len() % 2 != 0 {
            return Err("agent voice with an odd number of bytes is not PCM16".into());
        }
        let samples: Vec<f32> = pcm
            .chunks_exact(2)
            .map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32_768.0)
            .collect();
        self.push(&samples);
        Ok(samples.len())
    }

    /// Queue mono 24 kHz samples in [-1, 1].
    pub fn push(&mut self, samples: &[f32]) {
        // More than fits in the whole queue: only the newest tail can play.
        let tail = if samples.len() > self.capacity {
            self.dropped += (samples.len() - self.capacity) as u64;
            &samples[samples.len() - self.capacity..]
        } else {
            samples
        };
        let excess = (self.buf.len() + tail.len()).saturating_sub(self.capacity);
        if excess > 0 {
            let from_buf = excess.min(self.buf.len());
            self.buf.drain(..from_buf);
            self.base += from_buf as u64;
            self.dropped += from_buf as u64;
            // Samples the next output frame still needs were dropped: carry on
            // from the oldest one left rather than reading the wrong index.
            if self.pos / self.device.rate as u64 <= self.base {
                self.pos = self.base * self.device.rate as u64;
            }
        }
        self.buf.extend(tail.iter().copied());
    }

    /// Discard everything queued and start over (barge-in, Live off).
    pub fn clear(&mut self) {
        self.buf.clear();
        self.base = 0;
        self.pos = 0;
    }

    /// The next device frame (mono f32 at the device rate): silence when the
    /// queue has run dry, without losing the stream's place.
    fn next_frame(&mut self) -> f32 {
        let rate = self.device.rate as u64;
        let idx = self.pos / rate;
        let frac = (self.pos % rate) as f32 / self.device.rate as f32;
        let end = self.base + self.buf.len() as u64;
        if idx < self.base || idx >= end {
            return 0.0;
        }
        let a = self.buf[(idx - self.base) as usize];
        let s = if frac == 0.0 {
            a
        } else {
            if idx + 1 >= end {
                return 0.0; // need the next sample to interpolate
            }
            let b = self.buf[(idx + 1 - self.base) as usize];
            a + (b - a) * frac
        };
        self.pos += RATE as u64;
        s
    }

    /// Forget the input samples no later output frame can need; the sample at
    /// the next source position stays as the interpolation lookahead.
    fn discard_consumed(&mut self) {
        let next = self.pos / self.device.rate as u64;
        let drop = next.saturating_sub(self.base).min(self.buf.len() as u64) as usize;
        if drop > 0 {
            self.buf.drain(..drop);
            self.base += drop as u64;
        }
    }

    /// Render `frames` device frames in the device's format (interleaved, all
    /// channels the same mono signal), appending the bytes to `out`.
    pub fn render(&mut self, frames: usize, out: &mut Vec<u8>) {
        out.reserve(frames * self.frame_bytes());
        let width = self.device.format.bytes();
        for _ in 0..frames {
            let sample = self.next_frame();
            let bytes = encode_sample(sample, self.device.format);
            for _ in 0..self.device.channels {
                out.extend_from_slice(&bytes[..width]);
            }
        }
        self.discard_consumed();
    }

    /// Render `frames` device frames as mono floats at the device rate (tests
    /// and diagnostics).
    pub fn render_mono(&mut self, frames: usize, out: &mut Vec<f32>) {
        out.reserve(frames);
        for _ in 0..frames {
            out.push(self.next_frame());
        }
        self.discard_consumed();
    }
}

/// One sample in [-1, 1] as the device's sample format (little endian).
fn encode_sample(sample: f32, format: SampleFormat) -> [u8; 4] {
    let s = if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let mut out = [0u8; 4];
    match format {
        SampleFormat::F32 => out.copy_from_slice(&s.to_le_bytes()),
        SampleFormat::I16 => {
            let v = (s * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16;
            out[..2].copy_from_slice(&v.to_le_bytes());
        }
        SampleFormat::I24 => {
            let v = (f64::from(s) * 8_388_608.0).round().clamp(-8_388_608.0, 8_388_607.0) as i32;
            out[..3].copy_from_slice(&v.to_le_bytes()[..3]);
        }
        SampleFormat::I32 => {
            let v = (f64::from(s) * 2_147_483_648.0)
                .round()
                .clamp(-2_147_483_648.0, 2_147_483_647.0) as i32;
            out.copy_from_slice(&v.to_le_bytes());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    fn play(rate: u32, frames: usize) -> (Playback, Vec<f32>) {
        let mut p = Playback::new(rate, 1, SampleFormat::F32).unwrap();
        let mut out = Vec::new();
        p.render_mono(frames, &mut out);
        (p, out)
    }

    #[test]
    fn empty_queue_renders_silence_and_odd_bytes_are_refused() {
        let (mut p, out) = play(48_000, 16);
        assert_eq!(out, vec![0.0; 16]);
        assert!(p.push_pcm16(&[1, 2, 3]).unwrap_err().contains("odd"));
        assert!(Playback::new(0, 1, SampleFormat::F32).is_err());
        assert!(Playback::new(48_000, 0, SampleFormat::F32).is_err());
        assert_eq!(p.push_pcm16(&pcm(&[16_384, -16_384])).unwrap(), 2);
        assert_eq!(p.queued(), 2);
    }

    #[test]
    fn pcm16_is_decoded_at_24_khz_and_resampled_to_48_khz() {
        // 24 kHz: 4 samples are 4 frames; 48 kHz: 8 frames, linear between.
        let mut p = Playback::new(48_000, 1, SampleFormat::F32).unwrap();
        p.push_pcm16(&pcm(&[0, 16_384, 32_767, 16_384])).unwrap();
        let mut out = Vec::new();
        p.render_mono(16, &mut out);
        let a = 0.5f32;
        let b = 32_767.0 / 32_768.0;
        let expected = [0.0, a / 2.0, a, (a + b) / 2.0, b, (b + a) / 2.0, a, 0.0, 0.0, 0.0];
        for (i, want) in expected.iter().enumerate() {
            assert!((out[i] - want).abs() < 1e-4, "frame {i}: {} vs {want}", out[i]);
        }
    }

    #[test]
    fn resampling_44100_gives_the_expected_length_and_keeps_the_frequency() {
        // One second of 440 Hz at 24 kHz -> 44100 samples at 44.1 kHz.
        let n = RATE as usize;
        let input: Vec<f32> = (0..n)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / RATE as f32).sin() * 0.5)
            .collect();
        let mut p = Playback::new(44_100, 1, SampleFormat::F32).unwrap();
        p.push(&input);
        let mut out = Vec::new();
        p.render_mono(44_100, &mut out);
        // Output frame k sits at input position k * 24000 / 44100: the last
        // frame (44099) needs input sample 23999 and its neighbour 24000,
        // which the one-second input does not have, so the stream plays
        // 44099 frames and then holds at that position.
        let rms = (out[..44_090].iter().map(|v| v * v).sum::<f32>() / 44_090.0).sqrt();
        assert!((rms - 0.3535).abs() < 0.02, "rms {rms}");
        let crossings = out[..44_090].windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
        assert!((crossings as i32 - 440).abs() <= 1, "crossings {crossings}");
        // The last frame is waiting for its lookahead: it renders silence, and
        // one more input sample lets it play.
        p.push(&[input[0]]);
        let mut tail = Vec::new();
        p.render_mono(1, &mut tail);
        assert_ne!(tail[0], 0.0, "the held last frame plays with its lookahead");
    }

    #[test]
    fn blocks_of_any_size_give_the_same_audio_as_one_block() {
        let input: Vec<f32> = (0..2400).map(|i| ((i as f32) * 0.01).sin() * 0.4).collect();
        for rate in [48_000u32, 44_100, 16_000, 8_000, 24_000] {
            let mut one = Playback::new(rate, 1, SampleFormat::F32).unwrap();
            one.push(&input);
            let mut a = Vec::new();
            one.render_mono(5000, &mut a);

            let mut many = Playback::new(rate, 1, SampleFormat::F32).unwrap();
            let mut b = Vec::new();
            // Render less than each chunk holds, so no block underruns and
            // the resampler is exercised across block boundaries.
            let per_chunk = (137 * rate as usize / RATE as usize / 2).max(1);
            for chunk in input.chunks(137) {
                many.push(chunk);
                many.render_mono(per_chunk, &mut b);
            }
            many.render_mono(5000, &mut b);
            let played = (input.len() as u64 * rate as u64 / RATE as u64) as usize;
            assert_eq!(&a[..played], &b[..played], "rate {rate}");
        }
    }

    #[test]
    fn downsampling_to_16_khz_reads_every_third_sample() {
        let mut p = Playback::new(16_000, 1, SampleFormat::F32).unwrap();
        let input: Vec<f32> = (0..12).map(|i| i as f32 / 100.0).collect();
        p.push(&input);
        let mut out = Vec::new();
        p.render_mono(4, &mut out);
        // Output k sits at input index 1.5 k: 0, 1.5, 3, 4.5.
        assert_eq!(out[0], 0.0);
        assert!((out[1] - 0.015).abs() < 1e-5, "{}", out[1]);
        assert!((out[2] - 0.03).abs() < 1e-5, "{}", out[2]);
        assert!((out[3] - 0.045).abs() < 1e-5, "{}", out[3]);
    }

    #[test]
    fn underrun_is_silence_and_the_stream_resumes_where_it_stopped() {
        let mut p = Playback::new(24_000, 1, SampleFormat::F32).unwrap();
        p.push(&[0.25, 0.5]);
        let mut out = Vec::new();
        // Ask for more than queued: 2 real frames, then silence.
        p.render_mono(5, &mut out);
        assert_eq!(out, vec![0.25, 0.5, 0.0, 0.0, 0.0]);
        // New audio continues at sample 2: no sample is skipped or repeated.
        p.push(&[0.75]);
        out.clear();
        p.render_mono(3, &mut out);
        assert_eq!(out, vec![0.75, 0.0, 0.0]);
    }

    #[test]
    fn the_queue_is_bounded_and_drops_the_oldest_samples() {
        let mut p = Playback::new(24_000, 1, SampleFormat::F32).unwrap();
        let first: Vec<f32> = vec![0.1; MAX_QUEUED_SAMPLES];
        p.push(&first);
        assert_eq!(p.queued(), MAX_QUEUED_SAMPLES);
        // One more sample: the oldest goes, the newest is kept.
        p.push(&[0.5]);
        assert_eq!(p.queued(), MAX_QUEUED_SAMPLES);
        assert_eq!(p.dropped(), 1);
        // A huge push keeps only its newest tail.
        let mut p = Playback::new(24_000, 1, SampleFormat::F32).unwrap();
        let big: Vec<f32> = (0..MAX_QUEUED_SAMPLES + 100).map(|i| i as f32 / 1000.0).collect();
        p.push(&big);
        assert_eq!(p.queued(), MAX_QUEUED_SAMPLES);
        assert_eq!(p.dropped(), 100);
        let mut out = Vec::new();
        p.render_mono(1, &mut out);
        assert_eq!(out[0], 100.0 / 1000.0, "the first sample played is the oldest kept");
    }

    #[test]
    fn clear_discards_everything_for_barge_in() {
        let mut p = Playback::new(48_000, 1, SampleFormat::F32).unwrap();
        p.push(&[0.25; 500]);
        let mut out = Vec::new();
        p.render_mono(10, &mut out);
        p.clear();
        assert_eq!(p.queued(), 0);
        out.clear();
        p.render_mono(8, &mut out);
        assert_eq!(out, vec![0.0; 8], "nothing of the interrupted reply plays");
        // After clear, audio starts over from its first sample.
        p.push(&[0.5, 0.5, 0.5, 0.5]);
        out.clear();
        p.render_mono(4, &mut out);
        assert!(out.iter().all(|v| (*v - 0.5).abs() < 1e-6), "{out:?}");
    }

    #[test]
    fn render_writes_the_device_format_and_every_channel() {
        // Stereo 48 kHz I16: 2 input samples -> 4 device frames -> 16 bytes.
        let mut p = Playback::new(48_000, 2, SampleFormat::I16).unwrap();
        assert_eq!(p.frame_bytes(), 4);
        p.push(&[0.0, 0.5]);
        let mut out = Vec::new();
        p.render(6, &mut out);
        assert_eq!(out.len(), 6 * 4);
        let s = |i: usize| i16::from_le_bytes([out[i * 2], out[i * 2 + 1]]);
        // Frames: 0, 0.25, 0.5, then silence (the next frame would need a
        // third input sample); each channel carries the same mono signal.
        let want = [0i16, 0, 8192, 8192, 16384, 16384, 0, 0, 0, 0, 0, 0];
        let got: Vec<i16> = (0..12).map(s).collect();
        assert_eq!(got, want);

        // Float, 24-bit and 32-bit containers encode the same sample.
        for (format, expect) in [
            (SampleFormat::F32, 0.5f32.to_le_bytes().to_vec()),
            (SampleFormat::I24, vec![0x00, 0x00, 0x40]),
            (SampleFormat::I32, 0x4000_0000i32.to_le_bytes().to_vec()),
        ] {
            let mut p = Playback::new(24_000, 1, format).unwrap();
            p.push(&[0.5]);
            let mut out = Vec::new();
            p.render(1, &mut out);
            assert_eq!(out, expect, "{format:?}");
        }
        // Clipping never wraps: loud input stays at full scale.
        let mut p = Playback::new(24_000, 1, SampleFormat::I16).unwrap();
        p.push(&[4.0, -4.0, f32::NAN]);
        let mut out = Vec::new();
        p.render(3, &mut out);
        assert_eq!(
            out.chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]]))
                .collect::<Vec<_>>(),
            [32_767, -32_768, 0]
        );
    }
}
