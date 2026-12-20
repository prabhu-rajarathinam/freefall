//! The speaker for Live mode: WASAPI shared-mode playback to the default
//! render device (eRender, eConsole) on a thread of its own, with its own COM
//! apartment.
//!
//! The brain sends the Live model's voice as `VoiceOut` frames: PCM16,
//! 24 kHz, mono. [`Speaker::write`] only appends to a bounded inbox and never
//! blocks (the oldest audio is dropped when the inbox is full, so a late or
//! stuck device cannot hold up the session or grow memory). The playback
//! thread pulls the device's mix format (float or PCM 16/24/32-bit, any rate
//! and channels), converts the queued 24 kHz audio with the core's
//! [`freefall_client_core::playback::Playback`] (bounded queue and
//! resampler, every decision tested on any OS), and writes silence when the
//! queue is dry. [`Speaker::clear`] discards what is queued (barge-in, Live
//! off) and the next device buffer is silence at once; dropping the speaker
//! stops the device, clears its buffer and joins the thread promptly.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use freefall_client_core::playback::Playback;
use freefall_client_core::session::VoiceSink;
use windows::Win32::Foundation::E_ACCESSDENIED;
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator, eConsole,
    eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};

use super::audio::mix_format;

/// The shared-mode buffer: 100 ms, in 100 ns units.
const BUFFER_HNS: i64 = 1_000_000;
/// How often the playback thread tops up the device buffer and reads the inbox.
const POLL: Duration = Duration::from_millis(5);
/// The most PCM16 audio kept in the inbox before the oldest is dropped: two
/// seconds at 24 kHz mono (the core queue bounds it again).
const MAX_INBOX_BYTES: usize = 24_000 * 2 * 2;

struct Inbox {
    bytes: VecDeque<u8>,
    /// Bumped by every clear: the playback thread drops its queue when it
    /// sees a new value.
    flush: u64,
}

struct Shared {
    inbox: Mutex<Inbox>,
    stop: AtomicBool,
    /// True while non-silent agent voice is queued or just handed to the
    /// device (the HUD's "Speaking…" signal). Set by `write`, cleared when
    /// the queue runs dry and the device buffer has had time to play, or on
    /// a flush/stop.
    playing: Arc<AtomicBool>,
    /// Why playback stopped on its own (device removed, device error).
    error: Mutex<Option<String>>,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inbox> {
        self.inbox.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn set_error(&self, why: String) {
        let mut e = self.error.lock().unwrap_or_else(|e| e.into_inner());
        if e.is_none() {
            *e = Some(why);
        }
    }
    fn error(&self) -> Option<String> {
        self.error.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// The Live speaker. `Send + Sync`: the session thread writes and clears
/// while the playback thread plays. Dropping it stops and joins the thread.
pub struct Speaker {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Speaker {
    /// Open the default playback device and start silent playback. Returns
    /// once the device is running, or with a clear error (no device, access
    /// denied, a format it cannot play) and no thread left behind.
    pub fn start() -> Result<Speaker, String> {
        Speaker::start_inner(None)
    }

    /// Like [`Speaker::start`], and keeps `playing` updated: true while
    /// non-silent agent voice is queued, playing or in the device buffer,
    /// false when it runs dry or is cleared. The app shares this flag with
    /// the HUD.
    pub fn start_tracked(playing: Arc<AtomicBool>) -> Result<Speaker, String> {
        Speaker::start_inner(Some(playing))
    }

    fn start_inner(track: Option<Arc<AtomicBool>>) -> Result<Speaker, String> {
        let playing = track.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        playing.store(false, Ordering::SeqCst);
        let shared = Arc::new(Shared {
            inbox: Mutex::new(Inbox {
                bytes: VecDeque::new(),
                flush: 0,
            }),
            stop: AtomicBool::new(false),
            playing,
            error: Mutex::new(None),
        });
        let (ready_tx, ready_rx) = channel();
        let worker = shared.clone();
        let thread = std::thread::Builder::new()
            .name("freefall-speaker".into())
            .spawn(move || playback_thread(worker, ready_tx))
            .map_err(|e| format!("speaker: {e}"))?;
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Speaker {
                shared,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                shared.stop.store(true, Ordering::SeqCst);
                let _ = thread.join();
                Err("speaker: the playback device did not start within 5 seconds".into())
            }
        }
    }

    /// Queue PCM16 little-endian mono at 24 kHz (`VoiceOut` payload). Never
    /// blocks: when the inbox is full the oldest audio is dropped. `Err`
    /// when the speaker already stopped or the device failed (the reason).
    pub fn write(&self, pcm: &[u8]) -> Result<(), String> {
        if let Some(e) = self.shared.error() {
            return Err(e);
        }
        if self.shared.stop.load(Ordering::SeqCst) {
            return Err("speaker: stopped".into());
        }
        let mut inbox = self.shared.lock();
        if pcm.iter().any(|&b| b != 0) {
            self.shared.playing.store(true, Ordering::SeqCst);
        }
        inbox.bytes.extend(pcm);
        if inbox.bytes.len() > MAX_INBOX_BYTES {
            let mut excess = inbox.bytes.len() - MAX_INBOX_BYTES;
            if excess % 2 != 0 {
                excess += 1; // keep PCM16 samples whole
            }
            let excess = excess.min(inbox.bytes.len());
            inbox.bytes.drain(..excess);
        }
        Ok(())
    }

    /// Discard everything queued and whatever the device still holds: the
    /// next buffer written is silence. Safe to call at any time.
    pub fn clear(&self) {
        let mut inbox = self.shared.lock();
        inbox.bytes.clear();
        inbox.flush = inbox.flush.wrapping_add(1);
        self.shared.playing.store(false, Ordering::SeqCst);
    }

    /// Why playback ended on its own, if it did.
    pub fn error(&self) -> Option<String> {
        self.shared.error()
    }

    /// Stop and join the playback thread (also done on drop).
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.playing.store(false, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Speaker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl VoiceSink for Speaker {
    fn write(&mut self, pcm: &[u8]) {
        let _ = Speaker::write(self, pcm);
    }
    fn clear(&mut self) {
        Speaker::clear(self);
    }
}

/// A device error with what to do about the usual one.
fn device_error(what: &str, e: windows::core::Error) -> String {
    if e.code() == E_ACCESSDENIED {
        return format!(
            "speaker: {what}: access denied. Check that desktop apps may use the audio device in \
             Settings > Privacy & security > Microphone (sound devices), or turn Speak replies off"
        );
    }
    format!("speaker: {what}: {e}")
}

/// The playback thread: COM in, play until stopped, COM out. The error (if
/// any) was already sent on `ready` when the device failed to start, or is
/// stored in `shared` when playback failed later.
fn playback_thread(shared: Arc<Shared>, ready: Sender<Result<(), String>>) {
    // SAFETY: a COM apartment for this thread only, left below once every
    // COM object of the playback is released (`play` owns them).
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if hr.is_err() {
        let e = format!("speaker: COM: {}", windows::core::Error::from(hr));
        let _ = ready.send(Err(e));
        return;
    }
    let result = play(&shared, &ready);
    if let Err(e) = result {
        shared.set_error(e.clone());
        let _ = ready.send(Err(e));
    }
    // SAFETY: pairs the CoInitializeEx above, on the same thread.
    unsafe { CoUninitialize() };
}

fn play(shared: &Shared, ready: &Sender<Result<(), String>>) -> Result<(), String> {
    // SAFETY: COM calls on this thread's apartment; every pointer handed out
    // (the mix format, the render buffer) is used within the call that owns
    // it or released as documented.
    unsafe {
        let devices: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| device_error("audio devices", e))?;
        let device = devices.GetDefaultAudioEndpoint(eRender, eConsole).map_err(|e| {
            device_error(
                "no playback device (connect speakers or headphones, or turn Speak replies off)",
                e,
            )
        })?;
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| device_error("cannot open the playback device", e))?;
        let mix = client
            .GetMixFormat()
            .map_err(|e| device_error("cannot read the playback format", e))?;
        let format = mix_format(mix).map_err(|e| format!("speaker: {e}"));
        let initialized = match &format {
            Ok(_) => client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, 0, BUFFER_HNS, 0, mix, None)
                .map_err(|e| device_error("cannot start the playback device", e)),
            Err(_) => Ok(()),
        };
        CoTaskMemFree(Some(mix as *const _));
        let format = format?;
        initialized?;
        let render: IAudioRenderClient = client
            .GetService()
            .map_err(|e| device_error("cannot write to the playback device", e))?;
        let buffer_frames = client
            .GetBufferSize()
            .map_err(|e| device_error("cannot size the playback buffer", e))?;
        let mut playback =
            Playback::new(format.rate, format.channels, format.format).map_err(|e| format!("speaker: {e}"))?;
        let frame_bytes = format.block;
        client
            .Start()
            .map_err(|e| device_error("cannot start the playback device", e))?;
        let _ = ready.send(Ok(()));

        let mut seen_flush = 0u64;
        let mut out: Vec<u8> = Vec::new();
        let mut result = Ok(());
        // Keep `playing` true through the 100 ms device buffer after the
        // queue runs dry, so the HUD does not flicker between VoiceOut chunks.
        let mut tail_until: Option<Instant> = None;
        while !shared.stop.load(Ordering::SeqCst) {
            // Take what the session thread queued since the last pass.
            let (bytes, flush) = {
                let mut inbox = shared.lock();
                let flush = inbox.flush;
                let bytes: Vec<u8> = inbox.bytes.drain(..).collect();
                (bytes, flush)
            };
            if flush != seen_flush {
                playback.clear();
                seen_flush = flush;
                tail_until = None;
                shared.playing.store(false, Ordering::SeqCst);
                // Drop what the device still holds too (barge-in: the
                // interrupted reply must stop now, not in 100 ms).
                let _ = client.Stop();
                let _ = client.Reset();
                if let Err(e) = client.Start() {
                    result = Err(device_error("playback stopped", e));
                    break;
                }
                continue;
            }
            if !bytes.is_empty()
                && let Err(e) = playback.push_pcm16(&bytes)
            {
                let _ = e; // odd byte count: nothing sensible to play, skip
            }
            // Fill every free frame of the device buffer: queued audio, then
            // silence when the queue runs dry.
            let padding = match client.GetCurrentPadding() {
                Ok(p) => p,
                Err(e) => {
                    result = Err(device_error("playback stopped", e));
                    break;
                }
            };
            let free = buffer_frames.saturating_sub(padding);
            if free == 0 {
                std::thread::sleep(POLL);
                continue;
            }
            let ptr = match render.GetBuffer(free) {
                Ok(p) => p,
                Err(e) => {
                    result = Err(device_error("playback stopped", e));
                    break;
                }
            };
            let want = free as usize * frame_bytes;
            out.clear();
            playback.render(free as usize, &mut out);
            if out.len() == want {
                std::ptr::copy_nonoverlapping(out.as_ptr(), ptr, want);
            } else if !ptr.is_null() {
                // Never hand the device uninitialised memory.
                std::ptr::write_bytes(ptr, 0, want);
            }
            if let Err(e) = render.ReleaseBuffer(free, 0) {
                result = Err(device_error("playback stopped", e));
                break;
            }
            // Report whether agent voice is still queued/playing.
            let queued = playback.queued();
            let inbox_more = !shared.lock().bytes.is_empty();
            let now = Instant::now();
            if queued > 0 || inbox_more {
                shared.playing.store(true, Ordering::SeqCst);
                tail_until = Some(now + Duration::from_millis(100));
            } else if tail_until.is_none_or(|t| now >= t) {
                shared.playing.store(false, Ordering::SeqCst);
            }
            std::thread::sleep(POLL);
        }
        shared.playing.store(false, Ordering::SeqCst);
        // Stop the device and flush what it still holds, so nothing plays on
        // after the speaker is dropped.
        let _ = client.Stop();
        let _ = client.Reset();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real-device smoke test (ignored by default): opens the default
    /// playback device, queues 100 ms of silence, clears and drops promptly.
    /// Plays no audible sound and never touches the microphone.
    #[test]
    #[ignore = "needs a Windows audio output device"]
    fn speaker_opens_plays_silence_and_closes_promptly() {
        let speaker = Speaker::start().expect("the default playback device opens");
        // 100 ms of silence at 24 kHz PCM16 mono, then a second of it.
        speaker.write(&vec![0u8; 4_800]).unwrap();
        speaker.write(&vec![0u8; 48_000]).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let start = std::time::Instant::now();
        speaker.clear();
        // Writing after a clear still works and the device keeps running.
        speaker.write(&vec![0u8; 960]).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        assert!(speaker.error().is_none(), "{:?}", speaker.error());
        speaker.stop();
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "stop took {:?}",
            start.elapsed()
        );
    }
}
