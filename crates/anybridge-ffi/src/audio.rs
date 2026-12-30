//! Phone side of `core.audio`: receive the desktop's Opus stream and play it with AAudio.
//!
//! The network path pushes packets into the shared jitter buffer; AAudio's realtime data
//! callback pulls PCM out of it. Kotlin is only told when playback starts/stops (to hold the
//! low-latency Wi-Fi lock and show a media notification). We never request audio focus: like
//! apps with TAKE_AUDIO_FOCUS=ignore, we mix with everything and nothing pauses us.

use anybridge_audio::{self as audio, MSG_START, MSG_STOP, PLUGIN_ID, PLUGIN_VERSION, Receiver, Start, Stop};
use anybridge_core::datagram::CHANNEL_AUDIO;
use anybridge_core::messages::Direction;
use anybridge_core::plugins::{Plugin, PluginCtx};
use anybridge_core::trust::Acl;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// Jitter-buffer bounds. The floor keeps Wi-Fi latency low; the ceiling lets the adaptive
/// target grow on Bluetooth or a congested network rather than stutter.
const MIN_BUFFER_MS: f64 = 30.0;
const MAX_BUFFER_MS: f64 = 250.0;
/// Stop playing (and release the Wi-Fi lock) if packets stop arriving without a `stop`.
const IDLE_STOP: Duration = Duration::from_secs(5);

/// Implemented in Kotlin.
#[uniffi::export(with_foreign)]
pub trait AudioHost: Send + Sync {
    fn playback_started(&self, from_name: String);
    fn playback_stopped(&self);
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct AudioStats {
    pub playing: bool,
    pub from_name: Option<String>,
    pub buffered_ms: f64,
    pub target_ms: f64,
    pub output_latency_ms: f64,
    pub underruns: u64,
    pub concealed: u64,
    pub dropped_late: u64,
}

struct Playback {
    stream: u16,
    from: anybridge_core::DeviceId,
    from_name: String,
    last_packet: Instant,
    output: Option<output::Output>,
}

pub struct AudioPlayer {
    receiver: Arc<Mutex<Receiver>>,
    playback: Mutex<Option<Playback>>,
    host: Mutex<Option<Arc<dyn AudioHost>>>,
    muted: Arc<AtomicBool>,
    epoch: Instant,
    me: Weak<AudioPlayer>,
}

impl AudioPlayer {
    pub fn new() -> Arc<Self> {
        let player = Arc::new_cyclic(|me| AudioPlayer {
            receiver: Arc::new(Mutex::new(
                Receiver::new(audio::SAMPLE_RATE, MIN_BUFFER_MS, MAX_BUFFER_MS).expect("opus decoder"),
            )),
            playback: Mutex::new(None),
            host: Mutex::new(None),
            muted: Arc::new(AtomicBool::new(false)),
            epoch: Instant::now(),
            me: me.clone(),
        });
        // Watchdog: idle timeout and periodic stats in the log.
        let weak = Arc::downgrade(&player);
        std::thread::Builder::new()
            .name("anybridge-audio-watch".into())
            .spawn(move || {
                let mut tick = 0u32;
                while let Some(p) = weak.upgrade() {
                    p.watchdog(tick);
                    drop(p);
                    tick = tick.wrapping_add(1);
                    std::thread::sleep(Duration::from_secs(1));
                }
            })
            .expect("spawn audio watchdog");
        player
    }

    pub fn set_host(&self, host: Option<Arc<dyn AudioHost>>) {
        *self.host.lock().expect("host lock") = host;
    }

    /// Mute (e.g. during a phone call) without tearing the stream down.
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn stats(&self) -> AudioStats {
        let s = self.receiver.lock().expect("receiver lock").stats();
        let pb = self.playback.lock().expect("playback lock");
        AudioStats {
            playing: pb.is_some(),
            from_name: pb.as_ref().map(|p| p.from_name.clone()),
            buffered_ms: s.buffered_ms,
            target_ms: s.target_ms,
            output_latency_ms: pb.as_ref().and_then(|p| p.output.as_ref()).map(|o| o.latency_ms()).unwrap_or(0.0),
            underruns: s.underruns,
            concealed: s.concealed,
            dropped_late: s.dropped_late,
        }
    }

    /// Stop immediately if `peer` is the one playing (its audio was just switched off).
    pub fn stop_if_from(&self, peer: &anybridge_core::DeviceId) {
        let playing_from = self.playback.lock().expect("playback lock").as_ref().map(|p| p.from);
        if playing_from == Some(*peer) {
            self.stop("disabled for this device");
        }
    }

    fn start(&self, msg: Start, from: anybridge_core::DeviceId, from_name: &str) {
        if !msg.supported() {
            tracing::warn!("unsupported audio stream: {msg:?}");
            return;
        }
        self.receiver.lock().expect("receiver lock").reset(msg.stream);
        let newly_started = {
            let mut pb = self.playback.lock().expect("playback lock");
            match pb.as_mut() {
                Some(p) => {
                    p.stream = msg.stream;
                    p.from = from;
                    p.from_name = from_name.to_string();
                    p.last_packet = Instant::now();
                    if p.output.is_none() {
                        p.output = self.open_output();
                    }
                    false
                }
                None => {
                    *pb = Some(Playback {
                        stream: msg.stream,
                        from,
                        from_name: from_name.to_string(),
                        last_packet: Instant::now(),
                        output: self.open_output(),
                    });
                    true
                }
            }
        };
        tracing::info!("audio stream {} from {from_name} started", msg.stream);
        if newly_started && let Some(h) = self.host.lock().expect("host lock").clone() {
            h.playback_started(from_name.to_string());
        }
    }

    fn stop(&self, reason: &str) {
        let had = self.playback.lock().expect("playback lock").take();
        self.receiver.lock().expect("receiver lock").stop();
        if let Some(p) = had {
            let _closed = p.output; // dropping it stops the AAudio stream
            tracing::info!("audio from {} stopped ({reason})", p.from_name);
            if let Some(h) = self.host.lock().expect("host lock").clone() {
                h.playback_stopped();
            }
        }
    }

    fn open_output(&self) -> Option<output::Output> {
        let weak = self.me.clone();
        match output::Output::open(self.receiver.clone(), self.muted.clone(), move || {
            // Device changed (headphones, Bluetooth headset...): reopen off the callback thread.
            if let Some(p) = weak.upgrade() {
                std::thread::spawn(move || p.reopen_output());
            }
        }) {
            Ok(o) => {
                // The device pulls audio in bursts; the buffer must hold at least one burst
                // plus network jitter, or every slightly-late packet becomes a dropout.
                let floor = MIN_BUFFER_MS.max(o.burst_ms() * 1.5 + 15.0);
                self.receiver.lock().expect("receiver lock").set_target_bounds(floor, MAX_BUFFER_MS);
                tracing::info!("audio buffer floor {floor:.0} ms (device burst {:.1} ms)", o.burst_ms());
                Some(o)
            }
            Err(e) => {
                tracing::error!("cannot open audio output: {e}");
                None
            }
        }
    }

    fn reopen_output(&self) {
        let mut pb = self.playback.lock().expect("playback lock");
        if let Some(p) = pb.as_mut() {
            p.output = None;
            std::thread::sleep(Duration::from_millis(100));
            p.output = self.open_output();
            tracing::info!("audio output reopened");
        }
    }

    fn watchdog(&self, tick: u32) {
        let idle = self.playback.lock().expect("playback lock").as_ref().map(|p| p.last_packet.elapsed());
        if idle.is_some_and(|d| d > IDLE_STOP) {
            self.stop("no data");
        } else if idle.is_some() && tick.is_multiple_of(10) {
            let s = self.stats();
            tracing::info!(
                "audio: buffer {:.0}/{:.0} ms, output {:.0} ms, underruns {}, concealed {}, late {}",
                s.buffered_ms,
                s.target_ms,
                s.output_latency_ms,
                s.underruns,
                s.concealed,
                s.dropped_late
            );
        }
    }
}

impl Plugin for AudioPlayer {
    fn id(&self) -> &'static str {
        PLUGIN_ID
    }
    fn versions(&self) -> &'static [u32] {
        &[PLUGIN_VERSION]
    }
    fn direction(&self) -> Direction {
        Direction::ReceiveOnly
    }
    /// Off until the user enables audio for a device in its settings.
    fn default_acl(&self) -> Acl {
        Acl { allow_send: false, allow_receive: false }
    }

    fn handle(&self, ctx: &PluginCtx, _version: u32, msg_type: &str, payload: &[u8]) -> anybridge_core::Result<()> {
        match msg_type {
            MSG_START => {
                if let Some(m) = audio::decode_msg::<Start>(payload) {
                    self.start(m, ctx.peer, &ctx.peer_name);
                }
            }
            MSG_STOP => {
                let current = self.playback.lock().expect("playback lock").as_ref().map(|p| p.stream);
                if let Some(m) = audio::decode_msg::<Stop>(payload)
                    && current == Some(m.stream)
                {
                    self.stop("sender stopped");
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn datagram_channel(&self) -> Option<u8> {
        Some(CHANNEL_AUDIO)
    }

    fn handle_datagram(&self, _ctx: &PluginCtx, payload: &[u8]) {
        if let Some(p) = self.playback.lock().expect("playback lock").as_mut() {
            p.last_packet = Instant::now();
        }
        self.receiver.lock().expect("receiver lock").push(payload, self.epoch.elapsed());
    }
}

#[cfg(target_os = "android")]
mod output {
    use anybridge_audio::Receiver;
    use ndk::audio::{
        AudioCallbackResult, AudioContentType, AudioDirection, AudioError, AudioFormat, AudioPerformanceMode,
        AudioSharingMode, AudioStream, AudioStreamBuilder, AudioUsage,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    pub struct Output {
        stream: AudioStream,
    }

    // SAFETY: AAudio stream control calls (start/stop/query) are thread-safe per the NDK
    // documentation; the only restriction is not closing a stream while another thread uses
    // it. `Output` is only ever reached through `AudioPlayer::playback`'s mutex, and the data
    // callback never touches the `Output` itself.
    unsafe impl Send for Output {}

    impl Output {
        pub fn open(
            receiver: Arc<Mutex<Receiver>>,
            muted: Arc<AtomicBool>,
            on_disconnect: impl Fn() + Send + 'static,
        ) -> Result<Self, String> {
            let stream = AudioStreamBuilder::new()
                .map_err(|e| e.to_string())?
                .direction(AudioDirection::Output)
                .performance_mode(AudioPerformanceMode::LowLatency)
                // Shared: mixes with other apps (exclusive would block them).
                .sharing_mode(AudioSharingMode::Shared)
                .format(AudioFormat::PCM_Float)
                .channel_count(2)
                .sample_rate(anybridge_audio::SAMPLE_RATE as i32)
                .usage(AudioUsage::Media)
                .content_type(AudioContentType::Music)
                .data_callback(Box::new(move |_s: &AudioStream, data, frames| {
                    let out = unsafe { std::slice::from_raw_parts_mut(data as *mut f32, frames as usize * 2) };
                    match receiver.try_lock() {
                        // Never wait in the realtime callback; a missed lock is one silent burst.
                        Ok(mut r) => r.pull(out),
                        Err(_) => out.fill(0.0),
                    }
                    if muted.load(Ordering::Relaxed) {
                        out.fill(0.0);
                    }
                    AudioCallbackResult::Continue
                }))
                .error_callback(Box::new(move |_s: &AudioStream, e: AudioError| {
                    tracing::warn!("audio output error: {e:?}");
                    on_disconnect();
                }))
                .open_stream()
                .map_err(|e| e.to_string())?;
            // Smallest safe device buffer: two bursts.
            let burst = stream.frames_per_burst();
            let _ = stream.set_buffer_size_in_frames(burst * 2);
            stream.request_start().map_err(|e| e.to_string())?;
            tracing::info!(
                "audio output open: {} Hz, burst {} frames, buffer {} frames, mode {:?}",
                stream.sample_rate(),
                burst,
                stream.buffer_size_in_frames(),
                stream.performance_mode()
            );
            Ok(Output { stream })
        }

        pub fn latency_ms(&self) -> f64 {
            self.stream.buffer_size_in_frames() as f64 * 1000.0 / self.stream.sample_rate().max(1) as f64
        }

        pub fn burst_ms(&self) -> f64 {
            self.stream.frames_per_burst() as f64 * 1000.0 / self.stream.sample_rate().max(1) as f64
        }
    }

    impl Drop for Output {
        fn drop(&mut self) {
            let _ = self.stream.request_stop();
        }
    }
}

#[cfg(not(target_os = "android"))]
mod output {
    //! Host builds (binding generation, tests): no audio device.
    use anybridge_audio::Receiver;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    pub struct Output;

    impl Output {
        pub fn open(_r: Arc<Mutex<Receiver>>, _m: Arc<AtomicBool>, _d: impl Fn() + Send + 'static) -> Result<Self, String> {
            Err("no audio output on this platform".into())
        }
        pub fn latency_ms(&self) -> f64 {
            0.0
        }
        pub fn burst_ms(&self) -> f64 {
            0.0
        }
    }
}
