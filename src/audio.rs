// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Goran Draganić

//! Host side of the audio path, standing in for QEMU's audio backends.
//!
//! Output: every running output stream feeds its own `Fifo`; once per tick the
//! controller pulls the same number of bus-rate frames from each and sums them
//! into one mix (written to the dump and, with `loopback`, to the capture bus).
//!
//! Capture: the `Bus` holds stereo f32 frames at the producer's rate. `loopback`
//! fills it with the mix, like a "stereo mix"; `raw:PATH:RATE:CH` with S16LE
//! frames read from a file or FIFO; `silence` never fills it. Each input stream
//! reads it through its own cursor at its own rate (linear resampling, channel
//! up/down-mix), so any capture format works and concurrent captures each get
//! the whole signal.

use std::fs::File;
use std::io::Read;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use std::collections::{HashMap, VecDeque};

pub type Frame = [f32; 2];

#[derive(Debug, Clone, PartialEq)]
pub enum InputSource {
    Loopback,
    Silence,
    Raw {
        path: String,
        rate: u32,
        channels: u32,
    },
}

impl FromStr for InputSource {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "loopback" => return Ok(InputSource::Loopback),
            "silence" => return Ok(InputSource::Silence),
            _ => {}
        }
        let bad = || format!("bad input {s:?} (loopback, silence, raw:PATH:RATE:CHANNELS)");
        let rest = s.strip_prefix("raw:").ok_or_else(bad)?;
        let mut it = rest.rsplitn(3, ':');
        let channels: u32 = it.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
        let rate: u32 = it.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
        let path = it
            .next()
            .filter(|p| !p.is_empty())
            .ok_or_else(bad)?
            .to_string();
        if rate == 0 || channels == 0 {
            return Err(bad());
        }
        Ok(InputSource::Raw {
            path,
            rate,
            channels,
        })
    }
}

/// The reader waits for this much buffered audio before it starts (and after an
/// underrun), so producer/consumer tick jitter does not crackle.
const PRIME: Duration = Duration::from_millis(20);
/// Older audio is dropped beyond this, bounding latency.
const MAX_BUFFER: Duration = Duration::from_millis(200);

/// Rate of the mix bus every output stream is resampled onto.
pub const BUS_RATE: u32 = 48_000;

fn frames_for(rate: u32, d: Duration) -> usize {
    (u128::from(rate) * d.as_micros() / 1_000_000) as usize
}

fn lerp(a: Frame, b: Frame, t: f32) -> Frame {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]
}

/// Single-consumer queue with a resampling reader: one per output stream, so
/// each stream's audio reaches the mix bus at the bus rate and timeline.
pub struct Fifo {
    frames: VecDeque<Frame>,
    rate: u32,
    pos: f64,
    primed: bool,
}

impl Default for Fifo {
    fn default() -> Self {
        Fifo {
            frames: VecDeque::new(),
            rate: BUS_RATE,
            pos: 0.0,
            primed: false,
        }
    }
}

impl Fifo {
    pub fn push(&mut self, rate: u32, frames: &[Frame]) {
        if rate != self.rate {
            *self = Fifo {
                rate,
                ..Default::default()
            };
        }
        self.frames.extend(frames.iter().copied());
        let max = frames_for(rate, MAX_BUFFER);
        while self.frames.len() > max {
            self.frames.pop_front();
        }
    }

    /// Returns `n` frames at `out_rate`; silence where the producer has not
    /// delivered (not primed, or underrun).
    pub fn pull(&mut self, out_rate: u32, n: usize) -> Vec<Frame> {
        let mut out = vec![[0.0; 2]; n];
        if !self.primed {
            if self.frames.len() < frames_for(self.rate, PRIME) {
                return out;
            }
            self.primed = true;
        }
        let step = f64::from(self.rate) / f64::from(out_rate.max(1));
        for o in out.iter_mut() {
            let i = self.pos as usize;
            if i + 1 >= self.frames.len() {
                self.primed = false;
                break;
            }
            *o = lerp(
                self.frames[i],
                self.frames[i + 1],
                (self.pos - i as f64) as f32,
            );
            self.pos += step;
        }
        let consumed = (self.pos as usize).min(self.frames.len());
        self.frames.drain(..consumed);
        self.pos -= consumed as f64;
        out
    }
}

/// Capture source shared by every input stream: frames carry absolute indices,
/// and each reader (one per running input stream) keeps its own cursor and
/// resampling position, so concurrent captures each get the whole signal and
/// starting one never disturbs another.
pub struct Bus {
    frames: VecDeque<Frame>,
    rate: u32,
    /// Absolute index of `frames[0]`.
    base: u64,
    readers: HashMap<usize, Reader>,
    /// Times any reader ran dry after starting (each costs PRIME of silence).
    pub underruns: u64,
}

#[derive(Clone, Copy)]
struct Reader {
    /// Absolute source position (fractional, for resampling).
    pos: f64,
    primed: bool,
}

impl Default for Bus {
    fn default() -> Self {
        Bus {
            frames: VecDeque::new(),
            rate: BUS_RATE,
            base: 0,
            readers: HashMap::new(),
            underruns: 0,
        }
    }
}

impl Bus {
    fn end(&self) -> u64 {
        self.base + self.frames.len() as u64
    }

    pub fn push(&mut self, rate: u32, frames: &[Frame]) {
        if rate != self.rate {
            // A new producer rate starts a new timeline; readers rejoin at its start.
            self.base = self.end();
            self.frames.clear();
            self.rate = rate;
            for r in self.readers.values_mut() {
                *r = Reader {
                    pos: self.base as f64,
                    primed: false,
                };
            }
        }
        self.frames.extend(frames.iter().copied());
        let max = frames_for(rate, MAX_BUFFER);
        while self.frames.len() > max {
            self.frames.pop_front();
            self.base += 1;
        }
    }

    /// Starts reader `id` at the current end, as its first `pull` does in
    /// production (readers are created lazily so that only consuming streams
    /// hold one).
    #[cfg(test)]
    pub fn open(&mut self, id: usize) {
        let pos = self.end() as f64;
        self.readers.insert(id, Reader { pos, primed: false });
    }

    pub fn close(&mut self, id: usize) {
        self.readers.remove(&id);
    }

    /// How far the producer is ahead of the slowest reader (all buffered audio
    /// when nobody reads); paces file sources.
    pub fn ahead(&self) -> Duration {
        let end = self.end() as f64;
        let behind = self
            .readers
            .values()
            .map(|r| end - r.pos.max(self.base as f64))
            // The slowest reader is the one with the most unread audio.
            .fold(None, |m: Option<f64>, v| Some(m.map_or(v, |m| m.max(v))))
            .unwrap_or(self.frames.len() as f64);
        Duration::from_micros((behind.max(0.0) * 1e6 / f64::from(self.rate.max(1))) as u64)
    }

    /// Returns `n` frames at `out_rate` for reader `id` (opened on first use);
    /// silence where the producer has not delivered.
    pub fn pull(&mut self, id: usize, out_rate: u32, n: usize) -> Vec<Frame> {
        let mut out = vec![[0.0; 2]; n];
        let end = self.end();
        let base = self.base;
        let mut r = *self.readers.entry(id).or_insert(Reader {
            pos: end as f64,
            primed: false,
        });
        // A reader that fell out of the window skips to its start.
        r.pos = r.pos.max(base as f64);
        if !r.primed {
            if (end as f64 - r.pos) < frames_for(self.rate, PRIME) as f64 {
                self.readers.insert(id, r);
                return out;
            }
            r.primed = true;
        }
        let step = f64::from(self.rate) / f64::from(out_rate.max(1));
        for o in out.iter_mut() {
            let i = r.pos as u64;
            if i + 1 >= end {
                r.primed = false;
                self.underruns += 1;
                break;
            }
            let k = (i - base) as usize;
            *o = lerp(
                self.frames[k],
                self.frames[k + 1],
                (r.pos - i as f64) as f32,
            );
            r.pos += step;
        }
        self.readers.insert(id, r);
        out
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    #[cfg(test)]
    pub fn has_reader(&self, id: usize) -> bool {
        self.readers.contains_key(&id)
    }

    #[cfg(test)]
    pub fn tail(&self, n: usize) -> Vec<Frame> {
        self.frames.iter().rev().take(n).copied().collect()
    }
}

/// S16LE interleaved -> stereo frames (mono duplicated, extra channels dropped).
pub fn s16_to_frames(bytes: &[u8], channels: usize) -> Vec<Frame> {
    bytes
        .chunks_exact(2 * channels)
        .map(|f| {
            let s = |c: usize| f32::from(i16::from_le_bytes([f[2 * c], f[2 * c + 1]])) / 32768.0;
            if channels == 1 {
                [s(0), s(0)]
            } else {
                [s(0), s(1)]
            }
        })
        .collect()
}

/// Stereo frames -> S16LE interleaved with `channels` channels (mono = average,
/// channels beyond two silent), applying per-channel gain.
pub fn frames_to_s16(frames: &[Frame], channels: usize, gain: (f32, f32), out: &mut Vec<u8>) {
    let q = |v: f32| ((v * 32768.0).round().clamp(-32768.0, 32767.0) as i16).to_le_bytes();
    for f in frames {
        let (l, r) = (f[0] * gain.0, f[1] * gain.1);
        if channels == 1 {
            out.extend_from_slice(&q((l + r) / 2.0));
            continue;
        }
        out.extend_from_slice(&q(l));
        out.extend_from_slice(&q(r));
        for _ in 2..channels {
            out.extend_from_slice(&[0, 0]);
        }
    }
}

/// Applies gain to S16LE samples in place (channel 0 = left, 1 = right, the
/// rest use the right gain).
pub fn apply_gain_s16(buf: &mut [u8], channels: usize, gain: (f32, f32)) {
    if gain == (1.0, 1.0) {
        return;
    }
    for (i, s) in buf.chunks_exact_mut(2).enumerate() {
        let g = if i % channels == 0 { gain.0 } else { gain.1 };
        let v = f32::from(i16::from_le_bytes([s[0], s[1]])) * g;
        s.copy_from_slice(&(v.round().clamp(-32768.0, 32767.0) as i16).to_le_bytes());
    }
}

/// Feeds a raw S16LE file or FIFO into the bus, staying about `MAX_BUFFER/2`
/// ahead of the slowest reader so a regular file plays in real time rather than
/// all at once.
pub fn spawn_raw_reader(bus: Arc<Mutex<Bus>>, path: String, rate: u32, channels: u32) {
    thread::spawn(move || {
        let mut f = match File::open(&path) {
            Ok(f) => f,
            Err(e) => {
                log::error!("input {path}: {e}");
                return;
            }
        };
        log::info!("capture source: {path} ({rate} Hz, {channels} ch, S16LE)");
        let frame = 2 * channels as usize;
        let mut buf = vec![0u8; frame * (rate as usize / 100)]; // 10 ms
        let mut pending = Vec::new();
        loop {
            while bus.lock().unwrap().ahead() > MAX_BUFFER / 2 {
                thread::sleep(Duration::from_millis(5));
            }
            match f.read(&mut buf) {
                Ok(0) => {
                    log::info!("input {path}: end of data");
                    return;
                }
                Ok(n) => {
                    pending.extend_from_slice(&buf[..n]);
                    let whole = pending.len() - pending.len() % frame;
                    let frames = s16_to_frames(&pending[..whole], channels as usize);
                    pending.drain(..whole);
                    bus.lock().unwrap().push(rate, &frames);
                }
                Err(e) => {
                    log::error!("input {path}: {e}");
                    return;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sources() {
        assert_eq!("loopback".parse::<InputSource>(), Ok(InputSource::Loopback));
        assert_eq!(
            "raw:/tmp/a:b.pcm:44100:1".parse::<InputSource>(),
            Ok(InputSource::Raw {
                path: "/tmp/a:b.pcm".into(),
                rate: 44_100,
                channels: 1
            })
        );
        assert!("raw:/x:0:2".parse::<InputSource>().is_err());
        assert!("mic".parse::<InputSource>().is_err());
    }

    #[test]
    fn fifo_primes_then_resamples_and_reports_underrun_as_silence() {
        let mut r = Fifo::default();
        assert_eq!(r.pull(48_000, 10), vec![[0.0; 2]; 10], "empty -> silence");
        let ramp: Vec<Frame> = (0..4800).map(|i| [i as f32, -(i as f32)]).collect();
        r.push(48_000, &ramp);
        assert_eq!(
            r.pull(48_000, 3),
            vec![[0.0, -0.0], [1.0, -1.0], [2.0, -2.0]]
        );
        assert_eq!(
            r.pull(24_000, 3),
            vec![[3.0, -3.0], [5.0, -5.0], [7.0, -7.0]],
            "half rate"
        );
        let rest = r.pull(48_000, 5000);
        assert_eq!(rest[4999], [0.0; 2], "underrun pads with silence");
        assert_eq!(
            r.pull(48_000, 1),
            vec![[0.0; 2]],
            "re-primes after underrun"
        );
    }

    #[test]
    fn bus_bounds_latency() {
        let mut b = Bus::default();
        b.push(48_000, &vec![[0.5; 2]; 48_000]);
        assert_eq!(b.len(), frames_for(48_000, MAX_BUFFER));
    }

    #[test]
    fn bus_readers_are_independent() {
        let mut b = Bus::default();
        b.open(0);
        let ramp = |from: usize, n: usize| -> Vec<Frame> {
            (from..from + n).map(|i| [i as f32; 2]).collect()
        };
        b.push(48_000, &ramp(0, 2000));
        // Reader 0 gets every frame in order...
        let a = b.pull(0, 48_000, 1000);
        assert_eq!((a[0][0], a[999][0]), (0.0, 999.0));
        // ...and a second reader opened now hears nothing from before it began,
        b.open(1);
        assert_eq!(b.pull(1, 48_000, 10), vec![[0.0; 2]; 10]);
        b.push(48_000, &ramp(2000, 2000));
        let c = b.pull(1, 48_000, 3);
        assert_eq!(c[0][0], 2000.0, "reader 1 starts at its open point");
        // ...without disturbing reader 0, which continues where it was.
        let d = b.pull(0, 48_000, 3);
        assert_eq!(d[0][0], 1000.0);
        assert_eq!(
            b.pull(1, 48_000, 2)[0][0],
            2003.0,
            "reader 1 continues independently"
        );
    }

    #[test]
    fn a_late_reader_does_not_make_the_producer_trim_an_earlier_readers_audio() {
        // Raw-file pacing: the producer tops up while ahead() <= MAX_BUFFER/2.
        let mut b = Bus::default();
        b.open(0);
        let ramp = |from: usize, n: usize| -> Vec<Frame> {
            (from..from + n).map(|i| [i as f32; 2]).collect()
        };
        b.push(48_000, &ramp(0, 4800)); // reader 0 has 100 ms unread
        b.open(1); // starts at the end: nothing unread
        assert_eq!(
            b.ahead(),
            Duration::from_millis(100),
            "pacing follows reader 0, the slowest"
        );
        // Feed exactly as spawn_raw_reader does, 10 ms at a time.
        let mut next = 4800;
        while b.ahead() <= MAX_BUFFER / 2 {
            b.push(48_000, &ramp(next, 480));
            next += 480;
        }
        // Reader 0 still gets every frame from where it was, none trimmed.
        let got = b.pull(0, 48_000, 4800);
        assert!(
            got.iter().enumerate().all(|(i, f)| f[0] == i as f32),
            "reader 0 lost frames: starts at {}",
            got[0][0]
        );
        assert_eq!(b.underruns, 0);
    }

    #[test]
    fn a_closed_reader_no_longer_paces_the_producer() {
        let mut b = Bus::default();
        b.open(0);
        b.open(1);
        b.push(48_000, &vec![[0.0; 2]; 5280]); // 110 ms unread for both
        assert!(b.ahead() > MAX_BUFFER / 2, "producer would wait");
        b.pull(0, 48_000, 5280); // reader 0 consumes everything
        b.close(1); // reader 1 stops consuming and is closed
        assert!(
            b.ahead() < Duration::from_millis(1),
            "producer resumes for reader 0: {:?}",
            b.ahead()
        );
    }

    #[test]
    fn bus_pacing_follows_the_slowest_reader() {
        let mut b = Bus::default();
        b.push(48_000, &vec![[0.0; 2]; 4800]); // 100 ms
        assert_eq!(
            b.ahead(),
            Duration::from_millis(100),
            "no reader: everything is ahead"
        );
        b.open(0);
        assert_eq!(b.ahead(), Duration::ZERO);
        b.push(48_000, &vec![[0.0; 2]; 2400]);
        assert_eq!(b.ahead(), Duration::from_millis(50));
    }

    #[test]
    fn s16_round_trip_with_channel_mapping_and_gain() {
        let src: Vec<u8> = [1000i16, -2000, 3000, -4000]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let frames = s16_to_frames(&src, 2);
        let mut stereo = Vec::new();
        frames_to_s16(&frames, 2, (1.0, 1.0), &mut stereo);
        assert_eq!(stereo, src);
        let mut mono = Vec::new();
        frames_to_s16(&frames, 1, (1.0, 1.0), &mut mono);
        assert_eq!(i16::from_le_bytes([mono[0], mono[1]]), -500);
        let mut halved = src.clone();
        apply_gain_s16(&mut halved, 2, (0.5, 0.0));
        let v: Vec<i16> = halved
            .chunks(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(v, vec![500, 0, 1500, 0]);
    }
}
