//! The microphone for `--voice`: WASAPI shared-mode capture from the default
//! recording device (eCapture, eConsole) on a thread of its own, with its own
//! COM apartment. The device's mix format (float 32 or PCM 16/24/32 bit, any
//! rate and channels) is decoded, downmixed and resampled to the brain's
//! 24 kHz PCM16 chunks by the core's `voice` module, where every decision is
//! tested on any OS. The device opens when the run starts recording (after
//! the user accepted the recipients) and closes when it stops.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

use freefall_client_core::runner::Recording;
use freefall_client_core::voice::{self, SampleFormat};
use windows::Win32::Foundation::E_ACCESSDENIED;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eCapture, eConsole,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};

/// The shared-mode buffer: 100 ms, in 100 ns units.
const BUFFER_HNS: i64 = 1_000_000;
/// How often the capture thread reads the device's packets.
const POLL: Duration = Duration::from_millis(10);

/// Open the default microphone and record until the returned stop runs.
pub fn start() -> Result<Recording, String> {
    let (tx, rx) = channel();
    let (ready_tx, ready_rx) = channel();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let thread = std::thread::Builder::new()
        .name("freefall-microphone".into())
        .spawn(move || capture_thread(tx, ready_tx, flag))
        .map_err(|e| format!("microphone: {e}"))?;
    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            let _ = thread.join();
            return Err(e);
        }
        Err(_) => {
            // Never block the run on a device that does not answer.
            stop.store(true, Ordering::SeqCst);
            return Err("microphone: the recording device did not start within 5 seconds".into());
        }
    }
    Ok(Recording {
        chunks: rx,
        stop: Box::new(move || {
            stop.store(true, Ordering::SeqCst);
            thread
                .join()
                .map_err(|_| "microphone: the capture thread failed".to_string())?
        }),
    })
}

/// The capture thread: COM in, record, COM out. The sender drops when it
/// ends, so the run sees the end of the audio.
fn capture_thread(tx: Sender<Vec<u8>>, ready: Sender<Result<(), String>>, stop: Arc<AtomicBool>) -> Result<(), String> {
    // SAFETY: a COM apartment for this thread only, left below once every
    // COM object of the recording is released (`record` owns them).
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if hr.is_err() {
        let e = format!("microphone: COM: {}", windows::core::Error::from(hr));
        let _ = ready.send(Err(e.clone()));
        return Err(e);
    }
    let result = record(&tx, &ready, &stop);
    if let Err(e) = &result {
        // Before the device started this is the start error; after, no one
        // waits on `ready` and stop() returns it instead.
        let _ = ready.send(Err(e.clone()));
    }
    // SAFETY: pairs the CoInitializeEx above, on the same thread.
    unsafe { CoUninitialize() };
    result
}

/// A Windows error with what to do about the usual ones.
fn device_error(what: &str, e: windows::core::Error) -> String {
    if e.code() == E_ACCESSDENIED {
        return format!(
            "microphone: {what}: access denied. Turn on \"Let desktop apps access your microphone\" in \
             Settings > Privacy & security > Microphone, or use --voice-file or --text"
        );
    }
    format!("microphone: {what}: {e}")
}

/// The device's sample format, channels, rate and frame size (shared by the
/// microphone capture in `audio.rs` and the speaker playback in `audio_out.rs`).
pub(crate) struct MixFormat {
    pub(crate) format: SampleFormat,
    pub(crate) channels: u16,
    pub(crate) rate: u32,
    pub(crate) block: usize,
}

/// Read a mix format WASAPI handed out (either endpoint). The error carries
/// no device prefix; the caller adds "microphone:" or "speaker:".
///
/// # Safety
/// `mix` points to a valid WAVEFORMATEX (or WAVEFORMATEXTENSIBLE when its
/// cbSize says so).
pub(crate) unsafe fn mix_format(mix: *const WAVEFORMATEX) -> Result<MixFormat, String> {
    // SAFETY: per the contract; the structs are packed, so read unaligned.
    let wf = unsafe { std::ptr::read_unaligned(mix) };
    let sub = if wf.wFormatTag == voice::FORMAT_EXTENSIBLE && wf.cbSize >= 22 {
        // SAFETY: cbSize covers the WAVEFORMATEXTENSIBLE fields.
        let ext = unsafe { std::ptr::read_unaligned(mix as *const WAVEFORMATEXTENSIBLE) };
        let g = ext.SubFormat;
        voice::subformat_tag(g.data1, g.data2, g.data3, g.data4)
    } else {
        None
    };
    let format = voice::sample_format(wf.wFormatTag, sub, wf.wBitsPerSample)?;
    let (channels, rate, block) = (wf.nChannels, wf.nSamplesPerSec, wf.nBlockAlign as usize);
    if channels == 0 || rate == 0 || block != format.bytes() * channels as usize {
        return Err(format!(
            "unsupported format: {channels} channels at {rate} Hz, {block}-byte frames"
        ));
    }
    Ok(MixFormat {
        format,
        channels,
        rate,
        block,
    })
}

fn record(tx: &Sender<Vec<u8>>, ready: &Sender<Result<(), String>>, stop: &AtomicBool) -> Result<(), String> {
    // SAFETY: COM calls on this thread's apartment; every pointer handed out
    // is read within the call that owns it and released as documented.
    unsafe {
        let devices: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| device_error("audio devices", e))?;
        // Microphone only: the default *capture* endpoint (`eCapture`), opened
        // in WASAPI shared mode with no loopback flag. Freefall never opens a
        // render endpoint for capture and never uses AUDCLNT_STREAMFLAGS_LOOPBACK
        // (or Stereo Mix), so speaker/system output is not recorded directly.
        // Sound played through speakers can still reach the microphone
        // acoustically: there is no echo cancellation. Use headphones or say
        // "listening only" in Live (transcribe only, no acting).
        let device = devices.GetDefaultAudioEndpoint(eCapture, eConsole).map_err(|e| {
            device_error(
                "no recording device (connect or turn on a microphone in Windows sound settings)",
                e,
            )
        })?;
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| device_error("cannot open the recording device", e))?;
        let mix = client
            .GetMixFormat()
            .map_err(|e| device_error("cannot read the recording format", e))?;
        let format = mix_format(mix).map_err(|e| format!("microphone: {e}"));
        let initialized = match &format {
            Ok(_) => client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, 0, BUFFER_HNS, 0, mix, None)
                .map_err(|e| device_error("cannot start the recording device", e)),
            Err(_) => Ok(()),
        };
        CoTaskMemFree(Some(mix as *const _));
        let format = format?;
        initialized?;
        let capture: IAudioCaptureClient = client
            .GetService()
            .map_err(|e| device_error("cannot read the recording device", e))?;
        let mut stream = voice::Stream::new(format.rate)?;
        client
            .Start()
            .map_err(|e| device_error("cannot start the recording device", e))?;
        let _ = ready.send(Ok(()));
        let mut result = Ok(());
        let mut listening = true;
        while !stop.load(Ordering::SeqCst) {
            match read_packets(&capture, &format, &mut stream, tx) {
                Ok(true) => {}
                Ok(false) => {
                    // The receiver is gone (the run dropped the recording):
                    // nobody will ever read another chunk, so end capture
                    // here instead of polling a dead channel until stop.
                    listening = false;
                    break;
                }
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
            std::thread::sleep(POLL);
        }
        // What the device still holds, then the end of the stream. Only while
        // the receiver is still there: a closed one ends capture at once.
        if result.is_ok() && listening {
            result = read_packets(&capture, &format, &mut stream, tx).map(|_| ());
        }
        let _ = client.Stop();
        for chunk in stream.finish() {
            let _ = tx.send(chunk);
        }
        result
    }
}

/// Sends `chunks` on `tx`, in order. Returns false as soon as the receiver is
/// gone (the run stopped listening or dropped the recording), so capture can
/// end and let go of the microphone instead of polling forever.
fn send_chunks(tx: &Sender<Vec<u8>>, chunks: impl IntoIterator<Item = Vec<u8>>) -> bool {
    for chunk in chunks {
        if tx.send(chunk).is_err() {
            return false;
        }
    }
    true
}

/// Every packet the device has ready, as 24 kHz chunks on `tx`. `Ok(true)`:
/// captured, keep going. `Ok(false)`: the receiver is gone, end capture.
///
/// # Safety
/// `capture` belongs to a started client on this thread's apartment.
unsafe fn read_packets(
    capture: &IAudioCaptureClient,
    f: &MixFormat,
    stream: &mut voice::Stream,
    tx: &Sender<Vec<u8>>,
) -> Result<bool, String> {
    let lost = |e| device_error("recording stopped", e);
    loop {
        // SAFETY: per the contract.
        let frames = unsafe { capture.GetNextPacketSize() }.map_err(lost)?;
        if frames == 0 {
            return Ok(true);
        }
        let mut data = std::ptr::null_mut();
        let mut n = 0u32;
        let mut flags = 0u32;
        // SAFETY: the out pointers live for the call; the buffer stays
        // valid until ReleaseBuffer below.
        unsafe { capture.GetBuffer(&mut data, &mut n, &mut flags, None, None) }.map_err(lost)?;
        let mono = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
            Ok(vec![0.0; n as usize])
        } else {
            // SAFETY: GetBuffer returned n frames of `block` bytes at `data`.
            let bytes = unsafe { std::slice::from_raw_parts(data, n as usize * f.block) };
            voice::decode_mono(bytes, f.format, f.channels).map_err(|e| format!("microphone: {e}"))
        };
        // SAFETY: releases the n frames GetBuffer handed out, before any error returns.
        unsafe { capture.ReleaseBuffer(n) }.map_err(lost)?;
        if !send_chunks(tx, stream.push(&mono?)) {
            return Ok(false); // the run stopped listening
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_receiver_ends_delivery_and_capture() {
        let (tx, rx) = channel();
        assert!(send_chunks(&tx, [vec![1u8; 4], vec![2u8; 4]]));
        assert_eq!(rx.try_iter().count(), 2);

        // The receiver is gone (the Recording was dropped): the first send
        // fails, the rest are not tried, and capture is told to end.
        drop(rx);
        let tried = std::cell::Cell::new(0);
        let chunks = (0..3).map(|i| {
            tried.set(tried.get() + 1);
            vec![i as u8; 4]
        });
        assert!(!send_chunks(&tx, chunks), "a closed receiver ends capture");
        assert_eq!(tried.get(), 1, "the loop stops at the first refused chunk");
    }
}
