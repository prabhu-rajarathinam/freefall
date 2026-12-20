//! Push-to-talk audio for the brain: PCM16, 24 kHz, mono, in 30 ms chunks
//! (`input.audio.*`, media kind 2), as the Mac app sends it.
//!
//! Everything here is OS-neutral and tested on any OS: reading a 16-bit PCM
//! WAV file (`--voice-file`), decoding the sample formats a microphone hands
//! out (WASAPI's mix format on Windows), downmixing to mono, resampling to
//! 24 kHz and cutting the result into chunks. The resampler and the chunker
//! keep their state across blocks, so microphone packets of any size give the
//! same audio as one long block.

/// The brain's audio rate (`MediaKind::AudioIn`).
pub const RATE: u32 = 24_000;
/// Samples in one 30 ms chunk at [`RATE`].
pub const CHUNK_SAMPLES: usize = 720;
/// Bytes in one full chunk: PCM16 little endian.
pub const CHUNK_BYTES: usize = CHUNK_SAMPLES * 2;
/// Bytes of audio per millisecond at [`RATE`], mono PCM16.
pub const BYTES_PER_MS: usize = RATE as usize * 2 / 1000;
/// The most audio the brain transcribes from one spoken request, in seconds
/// (the brain's own `MAX_TALK_S`). Longer audio is refused or cut off here
/// before it is sent, so the brain never drops the whole recording.
pub const MAX_TALK_S: u32 = 120;

/// `WAVE_FORMAT_PCM`, `WAVE_FORMAT_IEEE_FLOAT` and `WAVE_FORMAT_EXTENSIBLE`.
pub const FORMAT_PCM: u16 = 1;
pub const FORMAT_FLOAT: u16 = 3;
pub const FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// The tail every `KSDATAFORMAT_SUBTYPE_*` GUID built from a wave format tag
/// shares (`xxxxxxxx-0000-0010-8000-00AA00389B71`).
const KS_DATA4: [u8; 8] = [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71];

/// The wave format tag of a `WAVE_FORMAT_EXTENSIBLE` subformat GUID, given
/// as its fields; None for a GUID that is not built from a tag.
pub fn subformat_tag(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> Option<u16> {
    (data2 == 0 && data3 == 0x0010 && data4 == KS_DATA4)
        .then(|| u16::try_from(data1).ok())
        .flatten()
}

/// How one sample of one channel is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFormat {
    F32,
    I16,
    I24,
    I32,
}

impl SampleFormat {
    pub fn bytes(self) -> usize {
        match self {
            SampleFormat::I16 => 2,
            SampleFormat::I24 => 3,
            SampleFormat::F32 | SampleFormat::I32 => 4,
        }
    }
}

/// The sample format of a device or file format: `tag` is the wave format
/// tag, `sub` the subformat's tag when `tag` is `WAVE_FORMAT_EXTENSIBLE`,
/// `bits` the container size (24-bit samples in 32-bit containers are
/// left-justified, so they read as 32-bit).
pub fn sample_format(tag: u16, sub: Option<u16>, bits: u16) -> Result<SampleFormat, String> {
    let tag = if tag == FORMAT_EXTENSIBLE {
        sub.ok_or("unsupported audio format: an extensible format that is neither PCM nor float")?
    } else {
        tag
    };
    match (tag, bits) {
        (FORMAT_PCM, 16) => Ok(SampleFormat::I16),
        (FORMAT_PCM, 24) => Ok(SampleFormat::I24),
        (FORMAT_PCM, 32) => Ok(SampleFormat::I32),
        (FORMAT_FLOAT, 32) => Ok(SampleFormat::F32),
        (FORMAT_PCM, bits) => Err(format!("unsupported audio format: {bits}-bit PCM")),
        (FORMAT_FLOAT, bits) => Err(format!("unsupported audio format: {bits}-bit float")),
        (tag, _) => Err(format!("unsupported audio format: format tag {tag:#06x}")),
    }
}

/// Interleaved samples of `channels` channels to mono f32 in [-1, 1]: the
/// channels are averaged. The data must hold whole frames.
pub fn decode_mono(data: &[u8], format: SampleFormat, channels: u16) -> Result<Vec<f32>, String> {
    if channels == 0 {
        return Err("audio with no channels".into());
    }
    let width = format.bytes();
    let frame = width * channels as usize;
    if data.len() % frame != 0 {
        return Err(format!(
            "audio data of {} bytes is not whole {channels}-channel frames",
            data.len()
        ));
    }
    let sample = |b: &[u8]| -> f32 {
        match format {
            SampleFormat::F32 => {
                let v = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 }
            }
            SampleFormat::I16 => i16::from_le_bytes([b[0], b[1]]) as f32 / 32_768.0,
            SampleFormat::I24 => (i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8) as f32 / 8_388_608.0,
            SampleFormat::I32 => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0,
        }
    };
    Ok(data
        .chunks_exact(frame)
        .map(|f| f.chunks_exact(width).map(sample).sum::<f32>() / channels as f32)
        .collect())
}

/// A sample in [-1, 1] as PCM16; i16 -> f32 -> i16 gives the same sample.
fn to_i16(x: f32) -> i16 {
    (x * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16
}

/// Linear-interpolation resampler from any rate to [`RATE`], fed in blocks.
/// Output sample `k` sits at input position `k * from / RATE`; with whole
/// positions (48 kHz is every other sample) it is the input sample itself.
#[derive(Debug, Clone)]
pub struct Resampler {
    from: u64,
    /// Output samples made so far.
    k: u64,
    /// The input index of `buf[0]`.
    base: u64,
    buf: Vec<f32>,
}

impl Resampler {
    pub fn new(from: u32) -> Result<Resampler, String> {
        if from == 0 {
            return Err("audio with a sample rate of 0".into());
        }
        Ok(Resampler {
            from: from as u64,
            k: 0,
            base: 0,
            buf: Vec::new(),
        })
    }

    /// Where output sample `k` falls: input index and remainder (in 1/RATE).
    fn position(&self) -> (u64, u64) {
        let n = self.k * self.from;
        (n / RATE as u64, n % RATE as u64)
    }

    fn sample(&self, idx: u64, rem: u64) -> f32 {
        let i = (idx - self.base) as usize;
        let a = self.buf[i];
        if rem == 0 {
            return a;
        }
        let b = self.buf.get(i + 1).copied().unwrap_or(a);
        a + (b - a) * (rem as f32 / RATE as f32)
    }

    /// Resample the next block; samples that need input not seen yet wait.
    pub fn push(&mut self, input: &[f32], out: &mut Vec<f32>) {
        self.buf.extend_from_slice(input);
        let end = self.base + self.buf.len() as u64;
        loop {
            let (idx, rem) = self.position();
            let need = if rem == 0 { idx + 1 } else { idx + 2 };
            if need > end {
                break;
            }
            out.push(self.sample(idx, rem));
            self.k += 1;
        }
        let (next, _) = self.position();
        let done = (next.saturating_sub(self.base) as usize).min(self.buf.len());
        self.buf.drain(..done);
        self.base += done as u64;
    }

    /// The input ended: the last samples hold the final input sample.
    pub fn finish(&mut self, out: &mut Vec<f32>) {
        let end = self.base + self.buf.len() as u64;
        loop {
            let (idx, rem) = self.position();
            if idx >= end {
                break;
            }
            out.push(self.sample(idx, rem));
            self.k += 1;
        }
        self.base = end;
        self.buf.clear();
    }
}

/// Cuts PCM16 audio into [`CHUNK_BYTES`] chunks across blocks.
#[derive(Debug, Clone, Default)]
pub struct Chunker {
    pending: Vec<u8>,
}

impl Chunker {
    pub fn push(&mut self, samples: &[f32]) -> Vec<Vec<u8>> {
        for &x in samples {
            self.pending.extend_from_slice(&to_i16(x).to_le_bytes());
        }
        let full = self.pending.len() / CHUNK_BYTES * CHUNK_BYTES;
        let chunks = self.pending[..full].chunks(CHUNK_BYTES).map(<[u8]>::to_vec).collect();
        self.pending.drain(..full);
        chunks
    }

    /// The last, shorter chunk, if any audio is left.
    pub fn finish(&mut self) -> Option<Vec<u8>> {
        (!self.pending.is_empty()).then(|| std::mem::take(&mut self.pending))
    }
}

/// Mono audio at any rate in, 24 kHz PCM16 chunks out, block by block (the
/// microphone's packets).
#[derive(Debug, Clone)]
pub struct Stream {
    resampler: Resampler,
    chunker: Chunker,
    scratch: Vec<f32>,
}

impl Stream {
    pub fn new(rate: u32) -> Result<Stream, String> {
        Ok(Stream {
            resampler: Resampler::new(rate)?,
            chunker: Chunker::default(),
            scratch: Vec::new(),
        })
    }

    pub fn push(&mut self, mono: &[f32]) -> Vec<Vec<u8>> {
        self.scratch.clear();
        self.resampler.push(mono, &mut self.scratch);
        self.chunker.push(&self.scratch)
    }

    /// Flush the resampler and the last partial chunk.
    pub fn finish(&mut self) -> Vec<Vec<u8>> {
        self.scratch.clear();
        self.resampler.finish(&mut self.scratch);
        let mut chunks = self.chunker.push(&self.scratch);
        chunks.extend(self.chunker.finish());
        chunks
    }
}

/// A 16-bit PCM WAV file: rate, channels and interleaved samples as bytes.
#[derive(Debug, Clone, PartialEq)]
pub struct Wav<'a> {
    pub rate: u32,
    pub channels: u16,
    pub data: &'a [u8],
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// Read a RIFF/WAVE file holding 16-bit PCM (plain, or
/// `WAVE_FORMAT_EXTENSIBLE` with the PCM subformat), any rate and channels.
pub fn parse_wav(bytes: &[u8]) -> Result<Wav<'_>, String> {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("not a WAV file (no RIFF/WAVE header)".into());
    }
    let mut fmt = None;
    let mut data = None;
    let mut at = 12;
    while at + 8 <= bytes.len() {
        let id = &bytes[at..at + 4];
        let size = u32_at(bytes, at + 4) as usize;
        let body = at + 8;
        let Some(end) = body.checked_add(size).filter(|&e| e <= bytes.len()) else {
            return Err(format!(
                "truncated WAV file: the {:?} chunk runs past the end",
                String::from_utf8_lossy(id)
            ));
        };
        match id {
            b"fmt " if fmt.is_none() => fmt = Some(&bytes[body..end]),
            b"data" if data.is_none() => data = Some(&bytes[body..end]),
            _ => {}
        }
        at = end + (size & 1); // chunks are padded to an even size
    }
    let fmt = fmt.ok_or("WAV file has no fmt chunk")?;
    let data = data.ok_or("WAV file has no data chunk")?;
    if fmt.len() < 16 {
        return Err("WAV fmt chunk is too short".into());
    }
    let tag = u16_at(fmt, 0);
    let channels = u16_at(fmt, 2);
    let rate = u32_at(fmt, 4);
    let block = u16_at(fmt, 12);
    let bits = u16_at(fmt, 14);
    let sub = if tag == FORMAT_EXTENSIBLE {
        if fmt.len() < 40 {
            return Err("WAV extensible fmt chunk is too short".into());
        }
        let d4: [u8; 8] = fmt[32..40].try_into().unwrap();
        subformat_tag(u32_at(fmt, 24), u16_at(fmt, 28), u16_at(fmt, 30), d4)
    } else {
        None
    };
    let format = sample_format(tag, sub, bits)?;
    if format != SampleFormat::I16 {
        return Err(format!(
            "unsupported WAV format: {format:?} samples; use 16-bit PCM (for example ffmpeg -i in.m4a -c:a pcm_s16le out.wav)"
        ));
    }
    if channels == 0 || rate == 0 {
        return Err("WAV file has no channels or a sample rate of 0".into());
    }
    if block as usize != channels as usize * 2 {
        return Err(format!(
            "WAV block align {block} does not match {channels} channels of 16 bits"
        ));
    }
    if data.len() % 2 != 0 {
        return Err("WAV data has an odd number of bytes: not 16-bit samples".into());
    }
    if data.len() % block as usize != 0 {
        return Err("truncated WAV file: the data ends inside a frame".into());
    }
    if data.is_empty() {
        return Err("WAV file holds no audio".into());
    }
    // The brain transcribes at most MAX_TALK_S of one recording and drops
    // all of it when more arrives: refuse a longer file before anything is
    // asked or sent. Compare in whole frames (no rounding, no overflow).
    let max_bytes = u64::from(block) * u64::from(rate) * u64::from(MAX_TALK_S);
    if data.len() as u64 > max_bytes {
        let seconds = data.len() as f64 / (f64::from(block) * f64::from(rate));
        return Err(format!(
            "WAV file is {seconds:.1} s long, longer than the {MAX_TALK_S} s limit of one spoken request: \
             trim it to {MAX_TALK_S} s or less"
        ));
    }
    Ok(Wav { rate, channels, data })
}

/// A 16-bit PCM WAV file as the brain's 30 ms chunks: mono, 24 kHz, PCM16.
pub fn wav_chunks(bytes: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    let wav = parse_wav(bytes)?;
    let mono = decode_mono(wav.data, SampleFormat::I16, wav.channels)?;
    let mut stream = Stream::new(wav.rate)?;
    let mut chunks = stream.push(&mono);
    chunks.extend(stream.finish());
    Ok(chunks)
}

/// A 16-bit PCM WAV file of `samples` (interleaved), for tests and fixtures.
pub fn wav_bytes(rate: u32, channels: u16, samples: &[i16]) -> Vec<u8> {
    let data_len = samples.len() as u32 * 2;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&FORMAT_PCM.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * channels as u32 * 2).to_le_bytes());
    out.extend_from_slice(&(channels * 2).to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(chunks: &[Vec<u8>]) -> Vec<i16> {
        chunks
            .concat()
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect()
    }

    fn resample_all(input: &[f32], from: u32) -> Vec<f32> {
        let mut r = Resampler::new(from).unwrap();
        let mut out = Vec::new();
        r.push(input, &mut out);
        r.finish(&mut out);
        out
    }

    fn sine(rate: u32, n: usize, hz: f32) -> Vec<f32> {
        (0..n)
            .map(|i| 0.5 * (2.0 * std::f32::consts::PI * hz * i as f32 / rate as f32).sin())
            .collect()
    }

    #[test]
    fn resampled_lengths_follow_the_rate() {
        // ceil(n * 24000 / from) samples for n input samples.
        for (from, n, expected) in [
            (48_000, 48_000, 24_000),
            (44_100, 44_100, 24_000),
            (16_000, 16_000, 24_000),
            (8_000, 800, 2_400),
            (24_000, 1_000, 1_000),
            (44_100, 441, 240),
            (48_000, 3, 2),
        ] {
            assert_eq!(resample_all(&sine(from, n, 440.0), from).len(), expected, "{from} Hz");
        }
        assert!(resample_all(&[], 16_000).is_empty());
        assert!(Resampler::new(0).is_err());
    }

    #[test]
    fn forty_eight_kilohertz_is_exact_decimation_and_24_khz_is_unchanged() {
        let ramp: Vec<f32> = (0..1000).map(|i| i as f32 / 1000.0).collect();
        let out = resample_all(&ramp, 48_000);
        let every_other: Vec<f32> = ramp.iter().step_by(2).copied().collect();
        assert_eq!(out, every_other);
        assert_eq!(resample_all(&ramp, 24_000), ramp);
    }

    #[test]
    fn upsampling_interpolates_a_ramp_linearly() {
        // 16 kHz -> 24 kHz: output k at input 2k/3.
        let ramp: Vec<f32> = (0..300).map(|i| i as f32 / 300.0).collect();
        let out = resample_all(&ramp, 16_000);
        for (k, y) in out.iter().enumerate().take(440) {
            let x = (k as f32 * 2.0 / 3.0) / 300.0;
            assert!((y - x).abs() < 1e-5, "{k}: {y} vs {x}");
        }
    }

    #[test]
    fn a_resampled_sine_keeps_its_frequency_and_level() {
        // 44.1 kHz, 1 kHz tone: at 24 kHz one period is 24 samples.
        let out = resample_all(&sine(44_100, 44_100, 1_000.0), 44_100);
        let expected = sine(24_000, out.len(), 1_000.0);
        let worst = out
            .iter()
            .zip(&expected)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f32::max);
        assert!(worst < 0.01, "{worst}");
    }

    #[test]
    fn blocks_of_any_size_give_the_same_audio_as_one_block() {
        for from in [8_000, 16_000, 44_100, 48_000, 96_000] {
            let input = sine(from, from as usize / 3, 300.0);
            let whole = resample_all(&input, from);
            let mut r = Resampler::new(from).unwrap();
            let mut out = Vec::new();
            for block in input.chunks(37) {
                r.push(block, &mut out);
            }
            r.push(&[], &mut out);
            r.finish(&mut out);
            assert_eq!(out, whole, "{from} Hz");
            // Streams cut the same chunks too.
            let mut s = Stream::new(from).unwrap();
            let mut chunks = Vec::new();
            for block in input.chunks(441) {
                chunks.extend(s.push(block));
            }
            chunks.extend(s.finish());
            let mut one = Stream::new(from).unwrap();
            let mut expected = one.push(&input);
            expected.extend(one.finish());
            assert_eq!(chunks, expected, "{from} Hz");
        }
    }

    #[test]
    fn chunks_are_30_ms_with_a_shorter_even_last_one() {
        let mut c = Chunker::default();
        let chunks = c.push(&vec![0.25; 2 * CHUNK_SAMPLES + 10]);
        assert_eq!(chunks.len(), 2);
        assert!(chunks.iter().all(|ch| ch.len() == CHUNK_BYTES));
        assert_eq!(c.finish(), Some([0x00, 0x20].repeat(10)));
        assert_eq!(c.finish(), None);
        assert_eq!(BYTES_PER_MS * 30, CHUNK_BYTES);
    }

    #[test]
    fn pcm16_survives_the_float_round_trip_and_clips() {
        assert_eq!(to_i16(1.5), i16::MAX);
        assert_eq!(to_i16(-1.5), i16::MIN);
        for s in [i16::MIN, -1, 0, 1, 12_345, i16::MAX] {
            assert_eq!(to_i16(s as f32 / 32_768.0), s);
        }
    }

    #[test]
    fn device_formats_decode_to_mono() {
        let f32s: Vec<u8> = [0.5f32, -0.5, 1.0, 0.0].iter().flat_map(|v| v.to_le_bytes()).collect();
        assert_eq!(decode_mono(&f32s, SampleFormat::F32, 2).unwrap(), [0.0, 0.5]);
        assert_eq!(decode_mono(&f32s, SampleFormat::F32, 1).unwrap(), [0.5, -0.5, 1.0, 0.0]);
        let nan: Vec<u8> = f32::NAN.to_le_bytes().to_vec();
        assert_eq!(decode_mono(&nan, SampleFormat::F32, 1).unwrap(), [0.0]);
        let i16s: Vec<u8> = [16_384i16, -16_384].iter().flat_map(|v| v.to_le_bytes()).collect();
        assert_eq!(decode_mono(&i16s, SampleFormat::I16, 1).unwrap(), [0.5, -0.5]);
        // 24-bit: 0x400000 is 0.5, 0xC00000 is -0.5.
        let i24 = [0x00, 0x00, 0x40, 0x00, 0x00, 0xC0];
        assert_eq!(decode_mono(&i24, SampleFormat::I24, 1).unwrap(), [0.5, -0.5]);
        assert_eq!(decode_mono(&i24, SampleFormat::I24, 2).unwrap(), [0.0]);
        let i32s: Vec<u8> = [i32::MIN, 1 << 30].iter().flat_map(|v| v.to_le_bytes()).collect();
        assert_eq!(decode_mono(&i32s, SampleFormat::I32, 1).unwrap(), [-1.0, 0.5]);
        // Four channels averaged.
        let quad: Vec<u8> = [0.4f32, 0.4, 0.0, 0.0].iter().flat_map(|v| v.to_le_bytes()).collect();
        assert_eq!(decode_mono(&quad, SampleFormat::F32, 4).unwrap(), [0.2]);
        assert!(decode_mono(&f32s[..6], SampleFormat::F32, 1).is_err(), "half a sample");
        assert!(decode_mono(&f32s[..12], SampleFormat::F32, 2).is_err(), "half a frame");
        assert!(decode_mono(&f32s, SampleFormat::F32, 0).is_err());
    }

    #[test]
    fn device_format_tags_pick_the_decoder() {
        let pcm_sub = subformat_tag(1, 0, 0x10, KS_DATA4);
        let float_sub = subformat_tag(3, 0, 0x10, KS_DATA4);
        assert_eq!((pcm_sub, float_sub), (Some(1), Some(3)));
        assert_eq!(subformat_tag(3, 0, 0x11, KS_DATA4), None);
        assert_eq!(subformat_tag(0x1_0000, 0, 0x10, KS_DATA4), None);
        assert_eq!(sample_format(FORMAT_FLOAT, None, 32), Ok(SampleFormat::F32));
        assert_eq!(sample_format(FORMAT_EXTENSIBLE, float_sub, 32), Ok(SampleFormat::F32));
        assert_eq!(sample_format(FORMAT_EXTENSIBLE, pcm_sub, 24), Ok(SampleFormat::I24));
        assert_eq!(sample_format(FORMAT_PCM, None, 16), Ok(SampleFormat::I16));
        assert_eq!(sample_format(FORMAT_PCM, None, 32), Ok(SampleFormat::I32));
        assert!(sample_format(FORMAT_PCM, None, 8).unwrap_err().contains("8-bit PCM"));
        assert!(
            sample_format(FORMAT_FLOAT, None, 64)
                .unwrap_err()
                .contains("64-bit float")
        );
        assert!(sample_format(FORMAT_EXTENSIBLE, None, 32).is_err());
        assert!(sample_format(0x55, None, 16).unwrap_err().contains("0x0055"));
    }

    #[test]
    fn an_8_khz_wav_becomes_24_khz_chunks() {
        // 0.1 s at 8 kHz: 2,400 samples at 24 kHz, three full chunks and 240 samples.
        let samples: Vec<i16> = (0..800).map(|i| (i * 40 - 16_000) as i16).collect();
        let chunks = wav_chunks(&wav_bytes(8_000, 1, &samples)).unwrap();
        let lens: Vec<usize> = chunks.iter().map(Vec::len).collect();
        assert_eq!(lens, [CHUNK_BYTES, CHUNK_BYTES, CHUNK_BYTES, 480]);
        let out = pcm(&chunks);
        assert_eq!(out[0], samples[0]);
        assert_eq!(out[3], samples[1], "every third sample is an input sample");
        assert_eq!(out[2397], samples[799]);
        assert_eq!(out[2399], samples[799], "the end holds the last sample");
    }

    #[test]
    fn a_stereo_48_khz_wav_is_downmixed_and_decimated() {
        // Left a ramp, right its negation plus 200: the mean is 100.
        let mut samples = Vec::new();
        for i in 0..4_800i16 {
            samples.push(i);
            samples.push(200 - i);
        }
        let out = pcm(&wav_chunks(&wav_bytes(48_000, 2, &samples)).unwrap());
        assert_eq!(out.len(), 2_400);
        assert!(out.iter().all(|&s| s == 100), "{:?}", &out[..4]);
        // A 24 kHz mono file goes through untouched.
        let same: Vec<i16> = (0..1_000).map(|i| (i * 31) as i16).collect();
        assert_eq!(pcm(&wav_chunks(&wav_bytes(24_000, 1, &same)).unwrap()), same);
    }

    #[test]
    fn a_44_1_and_a_16_khz_wav_give_the_expected_length() {
        let tone = |rate: u32| -> Vec<i16> {
            sine(rate, rate as usize / 2, 440.0)
                .iter()
                .map(|&x| to_i16(x))
                .collect()
        };
        assert_eq!(
            pcm(&wav_chunks(&wav_bytes(44_100, 1, &tone(44_100))).unwrap()).len(),
            12_000
        );
        assert_eq!(
            pcm(&wav_chunks(&wav_bytes(16_000, 1, &tone(16_000))).unwrap()).len(),
            12_000
        );
    }

    #[test]
    fn extensible_pcm_wavs_and_extra_chunks_are_read() {
        // WAVE_FORMAT_EXTENSIBLE, PCM subformat, a LIST chunk of odd size before data.
        let mut f = Vec::new();
        f.extend_from_slice(b"WAVEfmt ");
        f.extend_from_slice(&40u32.to_le_bytes());
        f.extend_from_slice(&FORMAT_EXTENSIBLE.to_le_bytes());
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&24_000u32.to_le_bytes());
        f.extend_from_slice(&48_000u32.to_le_bytes());
        f.extend_from_slice(&2u16.to_le_bytes());
        f.extend_from_slice(&16u16.to_le_bytes());
        f.extend_from_slice(&22u16.to_le_bytes()); // cbSize
        f.extend_from_slice(&16u16.to_le_bytes()); // valid bits
        f.extend_from_slice(&4u32.to_le_bytes()); // channel mask
        f.extend_from_slice(&1u32.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&0x10u16.to_le_bytes());
        f.extend_from_slice(&KS_DATA4);
        f.extend_from_slice(b"LIST");
        f.extend_from_slice(&3u32.to_le_bytes());
        f.extend_from_slice(b"abc\0");
        f.extend_from_slice(b"data");
        f.extend_from_slice(&4u32.to_le_bytes());
        f.extend_from_slice(&[1, 0, 2, 0]);
        let mut file = b"RIFF".to_vec();
        file.extend_from_slice(&(f.len() as u32).to_le_bytes());
        file.extend_from_slice(&f);
        assert_eq!(pcm(&wav_chunks(&file).unwrap()), [1, 2]);
        // A float subformat is refused, with what to do instead.
        let mut float = file.clone();
        float[44] = 3; // subformat
        float[34] = 32; // bits per sample
        assert!(
            wav_chunks(&float).unwrap_err().contains("16-bit PCM"),
            "{:?}",
            wav_chunks(&float)
        );
    }

    #[test]
    fn bad_wavs_are_refused_clearly() {
        let good = wav_bytes(16_000, 2, &[1, 2, 3, 4]);
        assert!(wav_chunks(&good).is_ok());
        let err = |bytes: &[u8]| wav_chunks(bytes).unwrap_err();
        assert!(err(b"ID3 not a wav at all").contains("not a WAV file"));
        assert!(
            err(&good[..good.len() - 1]).contains("truncated"),
            "{}",
            err(&good[..good.len() - 1])
        );
        assert!(err(&good[..12]).contains("no fmt chunk"));
        let mut odd = wav_bytes(16_000, 1, &[1, 2, 3]);
        odd[40] = 5; // data size 5
        odd.truncate(44 + 5);
        assert!(err(&odd).contains("odd number of bytes"), "{}", err(&odd));
        let mut stereo_half = wav_bytes(16_000, 2, &[1, 2, 3]);
        stereo_half[40] = 6;
        assert!(err(&stereo_half).contains("inside a frame"), "{}", err(&stereo_half));
        let mut eight = wav_bytes(8_000, 1, &[1, 2]);
        eight[34] = 8;
        assert!(err(&eight).contains("8-bit PCM"));
        let mut adpcm = wav_bytes(8_000, 1, &[1, 2]);
        adpcm[20] = 2;
        assert!(err(&adpcm).contains("format tag"));
        assert!(err(&wav_bytes(8_000, 1, &[])).contains("no audio"));
        let mut no_rate = wav_bytes(8_000, 1, &[1]);
        no_rate[24..28].copy_from_slice(&[0; 4]);
        assert!(err(&no_rate).contains("sample rate of 0"));
        let mut block = wav_bytes(8_000, 1, &[1, 2]);
        block[32] = 4;
        assert!(err(&block).contains("block align"));
        let mut no_data = wav_bytes(8_000, 1, &[1]);
        no_data[36..40].copy_from_slice(b"junk");
        assert!(err(&no_data).contains("no data chunk"));

        // Over the brain's 120 s limit is refused with the limit and the
        // file's length (1 Hz mono PCM16: one frame is one second).
        let long = wav_bytes(1, 1, &vec![0i16; MAX_TALK_S as usize + 1]);
        let e = err(&long);
        assert!(
            e.contains("121.0 s") && e.contains("longer than the 120 s limit"),
            "{e}"
        );
        // Exactly the limit is accepted.
        let at_limit = wav_bytes(1, 1, &vec![0i16; MAX_TALK_S as usize]);
        assert!(parse_wav(&at_limit).is_ok(), "{:?}", parse_wav(&at_limit));
        // Stereo is measured in frames too: 120 s at 1 Hz is 120 frames (480 bytes).
        assert!(parse_wav(&wav_bytes(1, 2, &vec![0i16; 2 * MAX_TALK_S as usize])).is_ok());
        let stereo_long = wav_bytes(1, 2, &vec![0i16; 2 * (MAX_TALK_S as usize + 1)]);
        assert!(err(&stereo_long).contains("longer than the 120 s limit"));
    }
}
