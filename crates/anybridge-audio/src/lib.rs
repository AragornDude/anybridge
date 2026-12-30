//! anybridge audio streaming: low-latency Opus over the engine's datagram channel.
//!
//! * [`Sender`] turns arbitrary-size chunks of interleaved stereo `f32` PCM into 10 ms Opus
//!   packets (restricted-low-delay mode: ~2.5 ms codec lookahead).
//! * [`Receiver`] is the playback side: an adaptive jitter buffer with packet-loss
//!   concealment, catch-up when it falls behind, and a slowly-steered resampler that absorbs
//!   the clock drift between the two devices so the delay stays constant for hours.
//!
//! Control messages (`start`/`stop`) travel reliably as plugin messages; audio packets travel
//! as datagrams (UDP on Wi-Fi/Tailscale, a lossy queue on Bluetooth).

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

pub const PLUGIN_ID: &str = "core.audio";
pub const PLUGIN_VERSION: u32 = 1;
pub const MSG_START: &str = "start";
pub const MSG_STOP: &str = "stop";

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// 10 ms frames.
pub const FRAME_SAMPLES: usize = 480;
const FRAME_MS: f64 = 10.0;
const MAX_PACKET: usize = 1000;

/// Suggested bitrates. Quality is traded for latency and reliability on slow links.
pub const BITRATE_WIFI: i32 = 160_000;
pub const BITRATE_BLUETOOTH: i32 = 64_000;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("opus: {0}")]
    Opus(#[from] opus::Error),
    #[error("bad packet")]
    BadPacket,
    #[error("encoding: {0}")]
    Encode(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// `start` control message: a new stream begins (the receiver resets its buffer).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Start {
    pub stream: u16,
    pub sample_rate: u32,
    pub channels: u8,
    pub frame_samples: u16,
    pub codec: String,
}

impl Start {
    pub fn new(stream: u16) -> Self {
        Start {
            stream,
            sample_rate: SAMPLE_RATE,
            channels: CHANNELS as u8,
            frame_samples: FRAME_SAMPLES as u16,
            codec: "opus".into(),
        }
    }

    /// Can this receiver play the stream as described?
    pub fn supported(&self) -> bool {
        self.sample_rate == SAMPLE_RATE
            && self.channels as usize == CHANNELS
            && self.frame_samples as usize == FRAME_SAMPLES
            && self.codec == "opus"
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Stop {
    pub stream: u16,
}

pub fn encode_msg<T: Serialize>(m: &T) -> Vec<u8> {
    let mut out = Vec::new();
    ciborium::into_writer(m, &mut out).expect("serializing to a Vec cannot fail");
    out
}

pub fn decode_msg<T: for<'de> Deserialize<'de>>(b: &[u8]) -> Option<T> {
    ciborium::from_reader(b).ok()
}

/// Datagram payload: version (1) || stream (u16) || seq (u32) || opus bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub stream: u16,
    pub seq: u32,
    pub opus: Vec<u8>,
}

const PACKET_VERSION: u8 = 1;
const PACKET_HEADER: usize = 7;

impl Packet {
    pub fn encode(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(PACKET_HEADER + self.opus.len());
        v.push(PACKET_VERSION);
        v.extend_from_slice(&self.stream.to_be_bytes());
        v.extend_from_slice(&self.seq.to_be_bytes());
        v.extend_from_slice(&self.opus);
        v
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        if b.len() <= PACKET_HEADER || b[0] != PACKET_VERSION || b.len() > PACKET_HEADER + MAX_PACKET {
            return Err(Error::BadPacket);
        }
        Ok(Packet {
            stream: u16::from_be_bytes([b[1], b[2]]),
            seq: u32::from_be_bytes([b[3], b[4], b[5], b[6]]),
            opus: b[PACKET_HEADER..].to_vec(),
        })
    }
}

// ------------------------------------------------------------------------------------ send

/// Encodes PCM into packets. One `Sender` per stream.
pub struct Sender {
    enc: opus::Encoder,
    stream: u16,
    seq: u32,
    pcm: Vec<f32>,
    out: Vec<u8>,
}

impl Sender {
    pub fn new(stream: u16, bitrate: i32) -> Result<Self> {
        let mut enc = opus::Encoder::new(SAMPLE_RATE, opus::Channels::Stereo, opus::Application::LowDelay)?;
        enc.set_bitrate(opus::Bitrate::Bits(bitrate))?;
        enc.set_complexity(8)?;
        Ok(Sender { enc, stream, seq: 0, pcm: Vec::with_capacity(FRAME_SAMPLES * CHANNELS * 2), out: vec![0; MAX_PACKET] })
    }

    pub fn set_bitrate(&mut self, bitrate: i32) -> Result<()> {
        Ok(self.enc.set_bitrate(opus::Bitrate::Bits(bitrate))?)
    }

    pub fn stream(&self) -> u16 {
        self.stream
    }

    /// Feed interleaved stereo samples; returns the encoded packets completed by them.
    pub fn push(&mut self, interleaved: &[f32]) -> Result<Vec<Packet>> {
        self.pcm.extend_from_slice(interleaved);
        let mut packets = Vec::new();
        let frame = FRAME_SAMPLES * CHANNELS;
        while self.pcm.len() >= frame {
            let n = self.enc.encode_float(&self.pcm[..frame], &mut self.out)?;
            self.pcm.drain(..frame);
            packets.push(Packet { stream: self.stream, seq: self.seq, opus: self.out[..n].to_vec() });
            self.seq = self.seq.wrapping_add(1);
        }
        Ok(packets)
    }
}

/// True if a chunk is (near) digital silence.
pub fn is_silent(interleaved: &[f32]) -> bool {
    interleaved.iter().all(|s| s.abs() < 1.0e-4)
}

// ------------------------------------------------------------------------------------ receive

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Stats {
    /// Audio buffered ahead of playback, in ms.
    pub buffered_ms: f64,
    /// Current adaptive buffering target, in ms.
    pub target_ms: f64,
    pub underruns: u64,
    pub concealed: u64,
    pub dropped_late: u64,
    pub dropped_catchup: u64,
    /// Current resampling ratio correction (1.0 = none).
    pub drift_ratio: f64,
}

/// Jitter buffer + decoder + drift-correcting resampler.
///
/// `push` is called from the network side and `pull` from the audio output callback; wrap the
/// receiver in a mutex. Both take a monotonic `now` so the logic is testable.
pub struct Receiver {
    dec: opus::Decoder,
    stream: Option<u16>,
    pending: BTreeMap<u32, Vec<u8>>,
    next_seq: Option<u32>,
    pcm: VecDeque<f32>,
    playing: bool,
    // Jitter estimation: arrival lateness relative to the best-case arrival clock.
    lateness: VecDeque<f64>,
    clock_base: Option<f64>,
    target_ms: f64,
    min_target_ms: f64,
    max_target_ms: f64,
    // Resampler state (input frames are 48 kHz; output at `out_rate`).
    base_step: f64,
    pos: f64,
    prev: [f32; 2],
    cur: [f32; 2],
    level_avg: f64,
    ratio: f64,
    stats: Stats,
    scratch: Vec<f32>,
}

const JITTER_WINDOW: usize = 300; // ~3 s of packets
const CATCHUP_MARGIN_MS: f64 = 60.0;
const MAX_DRIFT: f64 = 0.004; // ±0.4 %: inaudible, absorbs any real crystal drift
const DRIFT_GAIN: f64 = 0.0005; // per ms of level error

impl Receiver {
    /// `out_rate`: the output device's sample rate. `min/max_target_ms` bound the adaptive
    /// jitter buffer (e.g. 30..=80 on Wi-Fi for low latency).
    pub fn new(out_rate: u32, min_target_ms: f64, max_target_ms: f64) -> Result<Self> {
        Ok(Receiver {
            dec: opus::Decoder::new(SAMPLE_RATE, opus::Channels::Stereo)?,
            stream: None,
            pending: BTreeMap::new(),
            next_seq: None,
            pcm: VecDeque::with_capacity(SAMPLE_RATE as usize),
            playing: false,
            lateness: VecDeque::with_capacity(JITTER_WINDOW),
            clock_base: None,
            target_ms: min_target_ms,
            min_target_ms,
            max_target_ms,
            base_step: SAMPLE_RATE as f64 / out_rate as f64,
            pos: 1.0,
            prev: [0.0; 2],
            cur: [0.0; 2],
            level_avg: 0.0,
            ratio: 1.0,
            stats: Stats::default(),
            scratch: vec![0.0; FRAME_SAMPLES * CHANNELS * 6],
        })
    }

    pub fn set_target_bounds(&mut self, min_ms: f64, max_ms: f64) {
        self.min_target_ms = min_ms;
        self.max_target_ms = max_ms.max(min_ms);
        self.target_ms = self.target_ms.clamp(self.min_target_ms, self.max_target_ms);
    }

    /// Begin a new stream: drop everything buffered.
    pub fn reset(&mut self, stream: u16) {
        self.stream = Some(stream);
        self.pending.clear();
        self.next_seq = None;
        self.pcm.clear();
        self.playing = false;
        self.lateness.clear();
        self.clock_base = None;
        self.pos = 1.0;
        self.prev = [0.0; 2];
        self.cur = [0.0; 2];
        self.level_avg = 0.0;
        self.ratio = 1.0;
        let _ = self.dec.reset_state();
    }

    pub fn stop(&mut self) {
        self.stream = None;
        self.pending.clear();
        self.pcm.clear();
        self.playing = false;
    }

    pub fn is_active(&self) -> bool {
        self.stream.is_some()
    }

    pub fn stats(&self) -> Stats {
        Stats { buffered_ms: self.level_ms(), target_ms: self.target_ms, drift_ratio: self.ratio, ..self.stats }
    }

    /// A packet arrived at time `now`.
    pub fn push(&mut self, data: &[u8], now: Duration) {
        let Ok(p) = Packet::decode(data) else { return };
        if self.stream != Some(p.stream) {
            return; // stale stream, or no `start` seen yet
        }
        if let Some(next) = self.next_seq
            && (p.seq.wrapping_sub(next) as i32) < 0
        {
            self.stats.dropped_late += 1;
            return;
        }
        self.note_arrival(p.seq, now);
        self.pending.insert(p.seq, p.opus);
        if self.next_seq.is_none() {
            self.next_seq = Some(p.seq);
        }
        // Ignore absurd sequence jumps (keeps memory bounded).
        while self.pending.len() > 200 {
            self.pending.pop_first();
        }
    }

    /// Track how late each packet is relative to the earliest-possible arrival clock and size
    /// the buffer to cover ~all of it.
    fn note_arrival(&mut self, seq: u32, now: Duration) {
        let t = now.as_secs_f64() * 1000.0 - seq as f64 * FRAME_MS;
        let base = match self.clock_base {
            Some(b) if t >= b => b,
            _ => {
                self.clock_base = Some(t);
                t
            }
        };
        // Let the base creep forward so a one-off early packet doesn't skew it forever,
        // and so sender/receiver clock drift doesn't accumulate here.
        self.clock_base = Some(base + 0.02);
        if self.lateness.len() == JITTER_WINDOW {
            self.lateness.pop_front();
        }
        self.lateness.push_back(t - base);
        if self.lateness.len() >= 20 {
            let mut v: Vec<f64> = self.lateness.iter().copied().collect();
            v.sort_by(|a, b| a.partial_cmp(b).expect("finite"));
            let p98 = v[(v.len() * 98) / 100];
            let wanted = (p98 + FRAME_MS + 5.0).clamp(self.min_target_ms, self.max_target_ms);
            // Grow fast, shrink slowly.
            self.target_ms = if wanted > self.target_ms { wanted } else { self.target_ms * 0.999 + wanted * 0.001 };
        }
    }

    fn level_ms(&self) -> f64 {
        let frames = self.pcm.len() / CHANNELS + self.pending.len() * FRAME_SAMPLES;
        frames as f64 * 1000.0 / SAMPLE_RATE as f64
    }

    /// Fill `out` (interleaved stereo at the output rate). Always fills every sample.
    pub fn pull(&mut self, out: &mut [f32]) {
        if !self.is_active() {
            out.fill(0.0);
            return;
        }
        let level = self.level_ms();
        if !self.playing {
            if level >= self.target_ms && !self.pending.is_empty() {
                self.playing = true;
                self.level_avg = level;
            } else {
                out.fill(0.0);
                return;
            }
        }
        // Fell far behind (e.g. after a Wi-Fi hiccup delivered a burst): skip ahead.
        if level > self.target_ms + CATCHUP_MARGIN_MS {
            while self.level_ms() > self.target_ms + 10.0 {
                if self.pcm.len() >= FRAME_SAMPLES * CHANNELS {
                    self.pcm.drain(..FRAME_SAMPLES * CHANNELS);
                } else if let Some((seq, _)) = self.pending.pop_first() {
                    self.next_seq = Some(seq.wrapping_add(1));
                    let _ = self.dec.reset_state();
                } else {
                    break;
                }
                self.stats.dropped_catchup += 1;
            }
            self.level_avg = self.level_ms();
        }
        // Steer the playback speed so the buffer level settles on the target.
        self.level_avg = self.level_avg * 0.995 + self.level_ms() * 0.005;
        let err = self.level_avg - self.target_ms;
        self.ratio = 1.0 + (err * DRIFT_GAIN).clamp(-MAX_DRIFT, MAX_DRIFT);
        let step = self.base_step * self.ratio;

        let frames = out.len() / CHANNELS;
        for i in 0..frames {
            while self.pos >= 1.0 {
                let Some(next) = self.next_input_frame() else {
                    // Underrun: silence, then rebuffer to the target before resuming.
                    self.stats.underruns += 1;
                    self.playing = false;
                    out[i * CHANNELS..].fill(0.0);
                    return;
                };
                self.prev = self.cur;
                self.cur = next;
                self.pos -= 1.0;
            }
            let f = self.pos as f32;
            out[i * CHANNELS] = self.prev[0] + (self.cur[0] - self.prev[0]) * f;
            out[i * CHANNELS + 1] = self.prev[1] + (self.cur[1] - self.prev[1]) * f;
            self.pos += step;
        }
    }

    /// Next 48 kHz input frame, decoding (or concealing) a packet when needed.
    fn next_input_frame(&mut self) -> Option<[f32; 2]> {
        if self.pcm.len() < CHANNELS {
            self.decode_next()?;
        }
        let l = self.pcm.pop_front()?;
        let r = self.pcm.pop_front()?;
        Some([l, r])
    }

    fn decode_next(&mut self) -> Option<()> {
        let next = self.next_seq?;
        let n = if let Some(data) = self.pending.remove(&next) {
            self.dec.decode_float(&data, &mut self.scratch, false).ok()?
        } else if !self.pending.is_empty() {
            // Lost (or very late) packet with newer ones queued: conceal it.
            self.stats.concealed += 1;
            self.dec.decode_float(&[], &mut self.scratch[..FRAME_SAMPLES * CHANNELS], false).ok()?
        } else {
            return None;
        };
        self.next_seq = Some(next.wrapping_add(1));
        self.pcm.extend(&self.scratch[..n * CHANNELS]);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{RngExt, SeedableRng};

    fn sine(t0: usize, frames: usize, rate: f64) -> Vec<f32> {
        let mut v = Vec::with_capacity(frames * 2);
        for i in t0..t0 + frames {
            let s = (i as f64 * 440.0 * std::f64::consts::TAU / rate).sin() as f32 * 0.5;
            v.push(s);
            v.push(s);
        }
        v
    }

    /// Simulate sender -> network -> receiver in 1 ms steps.
    /// `drift`: sender clock speed relative to the receiver (1.0003 = 300 ppm fast).
    struct Sim {
        stats: Stats,
        silent_out_ms: usize,
        levels: Vec<f64>,
    }

    fn simulate(secs: usize, drift: f64, jitter_ms: u64, loss: f64, seed: u64) -> Sim {
        let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
        let mut tx = Sender::new(7, BITRATE_WIFI).unwrap();
        let mut rx = Receiver::new(48_000, 30.0, 120.0).unwrap();
        rx.reset(7);
        let mut in_flight: Vec<(f64, Vec<u8>)> = Vec::new();
        let mut produced = 0usize;
        let mut out = vec![0f32; 96 * 2]; // 2 ms output bursts
        let mut silent_out_ms = 0;
        let mut levels = Vec::new();
        for ms in 0..secs * 1000 {
            let now = ms as f64;
            // Sender produces audio at its own (drifted) clock.
            let due = ((now + 1.0) * 48.0 * drift) as usize;
            if due > produced {
                for p in tx.push(&sine(produced, due - produced, 48_000.0)).unwrap() {
                    if rng.random::<f64>() < loss {
                        continue;
                    }
                    let delay = 3.0 + rng.random_range(0..=jitter_ms) as f64;
                    in_flight.push((now + delay, p.encode()));
                }
                produced = due;
            }
            in_flight.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
            while in_flight.first().is_some_and(|(t, _)| *t <= now) {
                let (_, d) = in_flight.remove(0);
                rx.push(&d, Duration::from_secs_f64(now / 1000.0));
            }
            if ms % 2 == 0 {
                rx.pull(&mut out);
                if ms > 1000 && is_silent(&out) {
                    silent_out_ms += 2;
                }
            }
            if ms % 1000 == 0 {
                levels.push(rx.stats().buffered_ms);
            }
        }
        Sim { stats: rx.stats(), silent_out_ms, levels }
    }

    #[test]
    fn packet_and_message_roundtrip() {
        let p = Packet { stream: 3, seq: 99, opus: vec![1, 2, 3] };
        assert_eq!(Packet::decode(&p.encode()).unwrap(), p);
        assert!(Packet::decode(&[1, 0]).is_err());
        let s = Start::new(5);
        assert!(s.supported());
        assert_eq!(decode_msg::<Start>(&encode_msg(&s)), Some(s));
    }

    #[test]
    fn clean_network_plays_continuously_at_low_latency() {
        let sim = simulate(10, 1.0, 2, 0.0, 1);
        assert_eq!(sim.stats.underruns, 0, "{:?}", sim.stats);
        assert_eq!(sim.silent_out_ms, 0);
        let last = *sim.levels.last().unwrap();
        assert!(last < 45.0, "buffer should sit near the 30 ms floor, was {last} ({:?})", sim.stats);
    }

    #[test]
    fn jitter_and_loss_are_absorbed() {
        let sim = simulate(20, 1.0, 25, 0.02, 2);
        assert!(sim.stats.underruns <= 2, "{:?}", sim.stats);
        assert!(sim.stats.concealed > 0, "lost packets should be concealed: {:?}", sim.stats);
        assert!(sim.silent_out_ms < 100, "silent for {} ms", sim.silent_out_ms);
        assert!(sim.stats.target_ms < 70.0, "target grew too much: {:?}", sim.stats);
    }

    #[test]
    fn clock_drift_does_not_accumulate_latency() {
        for drift in [1.0005, 0.9995] {
            let sim = simulate(120, drift, 5, 0.0, 3);
            let late = &sim.levels[60..];
            let max = late.iter().cloned().fold(0.0, f64::max);
            let min = late.iter().cloned().fold(f64::MAX, f64::min);
            assert!(max < sim.stats.target_ms + 25.0, "drift {drift}: level grew to {max} ({:?})", sim.stats);
            assert!(min > 5.0, "drift {drift}: level fell to {min} ({:?})", sim.stats);
            assert_eq!(sim.stats.dropped_catchup, 0, "drift {drift} should be absorbed by resampling: {:?}", sim.stats);
            assert!(sim.stats.underruns <= 1, "drift {drift}: {:?}", sim.stats);
        }
    }

    #[test]
    fn burst_after_stall_skips_ahead() {
        let mut tx = Sender::new(1, BITRATE_WIFI).unwrap();
        let mut rx = Receiver::new(48_000, 30.0, 80.0).unwrap();
        rx.reset(1);
        let mut out = vec![0f32; 960];
        // 300 ms of packets all arriving at once.
        for (t, p) in tx.push(&sine(0, 48 * 300, 48_000.0)).unwrap().into_iter().enumerate() {
            rx.push(&p.encode(), Duration::from_millis(t as u64));
        }
        rx.pull(&mut out);
        assert!(rx.stats().buffered_ms <= rx.stats().target_ms + 15.0, "{:?}", rx.stats());
        assert!(rx.stats().dropped_catchup > 0);
    }
}
