// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Goran Draganić

//! Intel HD Audio controller (HDA spec 1.0a register set, ICH6/ICH9 layout):
//! CORB/RIRB command rings, immediate command interface, up to 15 codecs,
//! 4 input + 4 output stream descriptors, DMA position buffer, INTx or MSI.
//! Register semantics follow QEMU's intel-hda; the whole register file is also
//! visible at +0x2000 as on QEMU.
//!
//! Streams are paced by the wall clock: a running stream advances by exactly
//! the bytes its converter's format moves per elapsed time (the stream
//! descriptor's format when no converter is bound, as on QEMU, where the codec
//! voice drives the transfer). Output data goes through the DAC bound to the
//! stream's tag (mixer gain applied) into that stream's FIFO; once per tick all
//! output FIFOs are resampled onto one bus timeline and summed into a single
//! mix, which feeds the raw dump and, with the loopback source, the capture
//! bus. Each input stream reads the capture bus through its own cursor, via the
//! ADC bound to its tag.

use std::fs::File;
use std::io::Write;
use std::sync::{Arc, Mutex};

use crate::sink::Sink;
use std::time::{Duration, Instant};

use crate::audio::{apply_gain_s16, frames_to_s16, s16_to_frames, Bus, Fifo, Frame, BUS_RATE};
use crate::codec::Codec;
use crate::mem::GuestMem;

const GCAP: u32 = 0x4401; // 4 output, 4 input, 0 bidirectional streams, 64-bit OK
const NUM_STREAMS: usize = 8;
const FIRST_OUTPUT: usize = 4;
const STREAM_BASE: u64 = 0x80;
const STREAM_STRIDE: u64 = 0x20;
const ALIAS_BASE: u64 = 0x2000;
const RING_SIZE_REG: u32 = 0x42; // 256 entries supported and selected

const GCTL_CRST: u32 = 1 << 0;
const CORBCTL_RUN: u32 = 1 << 1;
const RIRBCTL_IRQ_EN: u32 = 1 << 0;
const RIRBCTL_DMA_EN: u32 = 1 << 1;
const RIRBCTL_OVERRUN_EN: u32 = 1 << 2;
const RIRBSTS_IRQ: u32 = 1 << 0;
const RIRBSTS_OVERRUN: u32 = 1 << 2;
const ICS_BUSY: u32 = 1 << 0;
const ICS_VALID: u32 = 1 << 1;

const SD_CTL_SRST: u32 = 1 << 0;
const SD_CTL_RUN: u32 = 1 << 1;
const SD_STS_BCIS: u32 = 1 << 26;
const SD_STS_FIFORDY: u32 = 1 << 29;

/// Upper bound of one catch-up step, so a stalled tick does not make a stream
/// jump through its whole buffer at once.
const MAX_CATCHUP: Duration = Duration::from_millis(40);

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Format {
    pub rate: u32,
    pub bits: u32,
    pub channels: u32,
}

impl Format {
    pub fn decode(fmt: u16) -> Format {
        let fmt = u32::from(fmt);
        let base = if fmt & (1 << 14) != 0 { 44_100 } else { 48_000 };
        let mult = ((fmt >> 11) & 7) + 1;
        let div = ((fmt >> 8) & 7) + 1;
        let bits = match (fmt >> 4) & 7 {
            0 => 8,
            1 => 16,
            2 => 20,
            3 => 24,
            _ => 32,
        };
        Format {
            rate: base * mult / div,
            bits,
            channels: (fmt & 0xf) + 1,
        }
    }

    pub fn container_bytes(&self) -> u32 {
        match self.bits {
            8 => 1,
            16 => 2,
            _ => 4,
        }
    }

    pub fn frame_bytes(&self) -> u32 {
        self.container_bytes() * self.channels
    }

    pub fn bytes_per_sec(&self) -> u64 {
        u64::from(self.rate) * u64::from(self.frame_bytes())
    }
}

/// Where capture data comes from and whether the output mix feeds it.
#[derive(Clone)]
pub struct Capture {
    pub bus: Arc<Mutex<Bus>>,
    pub loopback: bool,
}

impl Default for Capture {
    fn default() -> Self {
        Capture {
            bus: Arc::new(Mutex::new(Bus::default())),
            loopback: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct BdlEntry {
    addr: u64,
    len: u32,
    ioc: bool,
}

#[derive(Default)]
struct Stats {
    bytes: u64,
    peak: u32,
    nonzero_samples: u64,
    samples: u64,
    irqs: u64,
    /// Longest gap between two DMA steps since the last log line.
    max_gap: Duration,
    last_log: Option<Instant>,
}

impl Stats {
    fn inspect(&mut self, buf: &[u8], f: Format) {
        let cb = f.container_bytes() as usize;
        for chunk in buf.chunks_exact(cb) {
            let v: i64 = match cb {
                1 => i64::from(chunk[0] as i8),
                2 => i64::from(i16::from_le_bytes([chunk[0], chunk[1]])),
                _ => i64::from(i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) >> 16),
            };
            self.samples += 1;
            if v != 0 {
                self.nonzero_samples += 1;
            }
            self.peak = self.peak.max(v.unsigned_abs() as u32);
        }
    }
}

#[derive(Default)]
struct Stream {
    /// SDnCTL (bits 0..23) and SDnSTS (bits 24..31) as one dword.
    ctl: u32,
    lpib: u32,
    cbl: u32,
    lvi: u32,
    fmt: u32,
    bdpl: u32,
    bdpu: u32,
    bdl: Vec<BdlEntry>,
    be: usize,
    bp: u32,
    last: Option<Instant>,
    carry: u128,
    /// Output streams: frames on their way to the mix bus.
    out_fifo: Fifo,
    /// Bound to a converter at the last step (contributes to the mix).
    bound: bool,
    stats: Stats,
}

impl Stream {
    fn running(&self) -> bool {
        self.ctl & SD_CTL_RUN != 0
    }

    fn tag(&self) -> u8 {
        ((self.ctl >> 20) & 0xf) as u8
    }
}

pub struct Controller {
    gctl: u32,
    wakeen: u32,
    statests: u32,
    intctl: u32,
    corb_lbase: u32,
    corb_ubase: u32,
    corb_wp: u32,
    corb_rp: u32,
    corb_ctl: u32,
    corb_sts: u32,
    rirb_lbase: u32,
    rirb_ubase: u32,
    rirb_wp: u32,
    rirb_cnt: u32,
    rirb_ctl: u32,
    rirb_sts: u32,
    rirb_count: u32,
    icw: u32,
    irr: u32,
    ics: u32,
    dp_lbase: u32,
    dp_ubase: u32,
    streams: [Stream; NUM_STREAMS],
    /// Codec at address (cad) = index.
    pub codecs: Vec<Codec>,
    wall_base: Instant,

    /// INTx: fired when the line is asserted and armed. The VMM unmasks after
    /// every BAR access; a still-pending assertion then fires on the next state
    /// change or tick, never inside the unmask itself (that access is usually
    /// the ISR reading INTSTS before it clears the source).
    intx_fd: Option<File>,
    intx_armed: bool,
    /// MSI: edge-triggered, fired when the line rises or a new source appears.
    msi_fd: Option<File>,
    /// Enabled interrupt sources at the last update (MSI edge detection).
    prev_sources: u32,
    prev_level: bool,
    pub irq_count: u64,

    capture: Capture,
    dump: Option<Sink>,
    /// Mix bus clock: last step and sub-frame remainder.
    bus_last: Option<Instant>,
    bus_carry: u128,
}

fn merge(old: u32, val: u32, bytes: u32, wmask: u32) -> u32 {
    let m = bytes & wmask;
    (old & !m) | (val & m)
}

fn addr64(lo: u32, hi: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

/// Guest address `base + off`, or None when a guest-programmed base would wrap
/// past the end of the address space (treated like unmapped memory).
fn at(base: u64, off: u64) -> Option<u64> {
    base.checked_add(off)
}

impl Controller {
    pub fn new(codecs: Vec<Codec>, capture: Capture, dump: Option<Sink>) -> Self {
        assert!((1..=15).contains(&codecs.len()), "1..15 codecs");
        Controller {
            gctl: 0,
            wakeen: 0,
            statests: 0,
            intctl: 0,
            corb_lbase: 0,
            corb_ubase: 0,
            corb_wp: 0,
            corb_rp: 0,
            corb_ctl: 0,
            corb_sts: 0,
            rirb_lbase: 0,
            rirb_ubase: 0,
            rirb_wp: 0,
            rirb_cnt: 0,
            rirb_ctl: 0,
            rirb_sts: 0,
            rirb_count: 0,
            icw: 0,
            irr: 0,
            ics: 0,
            dp_lbase: 0,
            dp_ubase: 0,
            streams: std::array::from_fn(|_| Stream {
                ctl: SD_STS_FIFORDY,
                ..Default::default()
            }),
            codecs,
            wall_base: Instant::now(),
            intx_fd: None,
            intx_armed: true,
            msi_fd: None,
            prev_sources: 0,
            prev_level: false,
            irq_count: 0,
            capture,
            dump,
            bus_last: None,
            bus_carry: 0,
        }
    }

    /// Controller reset (GCTL.CRST cleared or vfio-user DEVICE_RESET): every
    /// register but GCTL returns to its reset value; codecs are reset too.
    pub fn reset(&mut self) {
        {
            let mut bus = self.capture.bus.lock().unwrap();
            (0..FIRST_OUTPUT).for_each(|n| bus.close(n));
        }
        let codecs = self
            .codecs
            .iter()
            .map(|c| Codec::new(c.kind, c.mixer))
            .collect();
        let mut fresh = Controller::new(codecs, self.capture.clone(), self.dump.take());
        fresh.gctl = self.gctl;
        fresh.intx_fd = self.intx_fd.take();
        fresh.msi_fd = self.msi_fd.take();
        fresh.irq_count = self.irq_count;
        *self = fresh;
    }

    /// Dump chunks dropped because the dump writer fell behind.
    pub fn dump_dropped(&self) -> u64 {
        self.dump.as_ref().map_or(0, Sink::dropped)
    }

    pub fn set_intx_fd(&mut self, fd: Option<File>) {
        self.intx_fd = fd;
        self.intx_armed = true;
    }

    pub fn set_msi_fd(&mut self, fd: Option<File>) {
        self.msi_fd = fd;
        self.prev_level = false;
    }

    pub fn unmask(&mut self) {
        self.intx_armed = true;
    }

    pub fn mask(&mut self) {
        self.intx_armed = false;
    }

    fn codec_mask(&self) -> u32 {
        (1 << self.codecs.len()) - 1
    }

    fn int_sts(&self) -> u32 {
        let mut sts = 0;
        if self.rirb_sts & (RIRBSTS_IRQ | RIRBSTS_OVERRUN) != 0 || self.statests & self.wakeen != 0
        {
            sts |= 1 << 30;
        }
        for (i, s) in self.streams.iter().enumerate() {
            if s.ctl & SD_STS_BCIS != 0 {
                sts |= 1 << i;
            }
        }
        if sts & self.intctl != 0 {
            sts |= 1 << 31;
        }
        sts
    }

    pub fn irq_level(&self) -> bool {
        self.int_sts() & (1 << 31) != 0 && self.intctl & (1 << 31) != 0
    }

    fn fire(fd: &mut File) -> bool {
        match fd.write_all(&1u64.to_le_bytes()) {
            Ok(()) => true,
            Err(e) => {
                log::error!("interrupt eventfd write: {e}");
                false
            }
        }
    }

    pub fn update_irq(&mut self) {
        let sources = self.int_sts() & self.intctl & 0x4000_00ff;
        let level = self.irq_level();
        if let Some(fd) = &mut self.msi_fd {
            let new_source = sources & !self.prev_sources != 0;
            if level && (!self.prev_level || new_source) && Self::fire(fd) {
                self.irq_count += 1;
            }
        } else if level && self.intx_armed {
            if let Some(fd) = &mut self.intx_fd {
                if Self::fire(fd) {
                    self.intx_armed = false;
                    self.irq_count += 1;
                }
            }
        }
        self.prev_sources = sources;
        self.prev_level = level;
    }

    fn wall_clock(&self) -> u32 {
        (self.wall_base.elapsed().as_nanos() * 24 / 1000) as u32 // 24 MHz
    }

    // ---- MMIO ------------------------------------------------------------

    pub fn mmio_read(&self, offset: u64, data: &mut [u8]) {
        for (i, b) in data.iter_mut().enumerate() {
            let off = (offset + i as u64) % ALIAS_BASE;
            *b = (self.read_dword(off & !3) >> ((off & 3) * 8)) as u8;
        }
    }

    pub fn mmio_write(&mut self, mem: &GuestMem, offset: u64, data: &[u8]) {
        // Split into per-dword writes with a byte-enable mask.
        let mut i = 0;
        while i < data.len() {
            let base = ((offset + i as u64) % ALIAS_BASE) & !3;
            let mut val = 0u32;
            let mut bytes = 0u32;
            while i < data.len() && ((offset + i as u64) % ALIAS_BASE) & !3 == base {
                let shift = ((offset + i as u64) & 3) * 8;
                val |= u32::from(data[i]) << shift;
                bytes |= 0xff << shift;
                i += 1;
            }
            self.write_dword(mem, base, val, bytes);
        }
        self.update_irq();
    }

    fn read_dword(&self, d: u64) -> u32 {
        match d {
            0x00 => GCAP | (1 << 24), // VMIN 0, VMAJ 1
            0x04 => 0x3c | (0x1d << 16),
            0x08 => self.gctl,
            0x0c => self.wakeen | (self.statests << 16),
            0x20 => self.intctl,
            0x24 => self.int_sts(),
            0x30 => self.wall_clock(),
            0x40 => self.corb_lbase,
            0x44 => self.corb_ubase,
            0x48 => self.corb_wp | (self.corb_rp << 16),
            0x4c => self.corb_ctl | (self.corb_sts << 8) | (RING_SIZE_REG << 16),
            0x50 => self.rirb_lbase,
            0x54 => self.rirb_ubase,
            0x58 => self.rirb_wp | (self.rirb_cnt << 16),
            0x5c => self.rirb_ctl | (self.rirb_sts << 8) | (RING_SIZE_REG << 16),
            0x60 => self.icw,
            0x64 => self.irr,
            0x68 => self.ics,
            0x70 => self.dp_lbase,
            0x74 => self.dp_ubase,
            d if (STREAM_BASE..STREAM_BASE + STREAM_STRIDE * NUM_STREAMS as u64).contains(&d) => {
                let s = &self.streams[((d - STREAM_BASE) / STREAM_STRIDE) as usize];
                match (d - STREAM_BASE) % STREAM_STRIDE {
                    0x00 => s.ctl,
                    0x04 => s.lpib,
                    0x08 => s.cbl,
                    0x0c => s.lvi,
                    0x10 => 0x100 | (s.fmt << 16), // FIFOS | FMT
                    0x18 => s.bdpl,
                    0x1c => s.bdpu,
                    _ => 0,
                }
            }
            _ => 0,
        }
    }

    fn write_dword(&mut self, mem: &GuestMem, d: u64, val: u32, bytes: u32) {
        log::trace!("mmio write {d:#05x} = {val:#010x} (bytes {bytes:#010x})");
        match d {
            0x08 => {
                let old = self.gctl;
                self.gctl = merge(old, val, bytes, 0x0103);
                if self.gctl & GCTL_CRST == 0 {
                    if old & GCTL_CRST != 0 {
                        log::info!("controller reset");
                    }
                    self.reset();
                } else if old & GCTL_CRST == 0 {
                    log::info!(
                        "controller out of reset; {} codec(s) present",
                        self.codecs.len()
                    );
                    self.statests |= self.codec_mask();
                }
            }
            0x0c => {
                self.wakeen = merge(self.wakeen, val, bytes, 0x7fff);
                self.statests &= !((val & bytes) >> 16 & 0x7fff);
            }
            0x20 => self.intctl = merge(self.intctl, val, bytes, 0xc000_00ff),
            0x40 => self.corb_lbase = merge(self.corb_lbase, val, bytes, 0xffff_ff80),
            0x44 => self.corb_ubase = merge(self.corb_ubase, val, bytes, 0xffff_ffff),
            0x48 => {
                if bytes & 0xffff != 0 {
                    self.corb_wp = merge(self.corb_wp, val, bytes, 0xff);
                }
                if bytes & 0xffff_0000 != 0 {
                    let rp = (val >> 16) & 0x80ff;
                    if rp & 0x8000 != 0 {
                        self.corb_rp = 0x8000; // reset in progress, read back as set
                    } else if self.corb_rp & 0x8000 != 0 {
                        self.corb_rp = 0;
                    }
                }
                if bytes & 0xffff != 0 {
                    self.corb_run(mem);
                }
            }
            0x4c => {
                self.corb_ctl = merge(self.corb_ctl, val, bytes, 0x3);
                self.corb_sts &= !((val & bytes) >> 8 & 0x1);
                self.corb_run(mem);
            }
            0x50 => self.rirb_lbase = merge(self.rirb_lbase, val, bytes, 0xffff_ff80),
            0x54 => self.rirb_ubase = merge(self.rirb_ubase, val, bytes, 0xffff_ffff),
            0x58 => {
                if val & bytes & 0x8000 != 0 {
                    self.rirb_wp = 0;
                }
                self.rirb_cnt = merge(self.rirb_cnt << 16, val, bytes, 0x00ff_0000) >> 16;
            }
            0x5c => {
                let old_sts = self.rirb_sts;
                self.rirb_ctl = merge(self.rirb_ctl, val, bytes, 0x7);
                self.rirb_sts &= !((val & bytes) >> 8 & (RIRBSTS_IRQ | RIRBSTS_OVERRUN));
                if old_sts & RIRBSTS_IRQ != 0 && self.rirb_sts & RIRBSTS_IRQ == 0 {
                    self.rirb_count = 0;
                    self.corb_run(mem);
                }
            }
            0x60 => self.icw = merge(self.icw, val, bytes, 0xffff_ffff),
            0x68 => {
                self.ics &= !(val & bytes & ICS_VALID);
                if val & bytes & ICS_BUSY != 0 {
                    // Busy until the codec answers; an absent codec never does.
                    self.ics |= ICS_BUSY;
                    let cad = self.icw >> 28;
                    if let Some(resp) = self.send_command(self.icw) {
                        self.irr = resp;
                        self.ics = (self.ics & !(ICS_BUSY | 0xf0)) | ICS_VALID | (cad << 4);
                    }
                }
            }
            0x70 => self.dp_lbase = merge(self.dp_lbase, val, bytes, 0xffff_ff81),
            0x74 => self.dp_ubase = merge(self.dp_ubase, val, bytes, 0xffff_ffff),
            d if (STREAM_BASE..STREAM_BASE + STREAM_STRIDE * NUM_STREAMS as u64).contains(&d) => {
                let n = ((d - STREAM_BASE) / STREAM_STRIDE) as usize;
                let reg = (d - STREAM_BASE) % STREAM_STRIDE;
                if reg == 0 {
                    self.write_stream_ctl(mem, n, val, bytes);
                    return;
                }
                let s = &mut self.streams[n];
                match reg {
                    0x08 => s.cbl = merge(s.cbl, val, bytes, 0xffff_ffff),
                    0x0c => s.lvi = merge(s.lvi, val, bytes, 0xff),
                    0x10 => s.fmt = merge(s.fmt << 16, val, bytes, 0x7f7f_0000) >> 16,
                    0x18 => s.bdpl = merge(s.bdpl, val, bytes, 0xffff_ff80),
                    0x1c => s.bdpu = merge(s.bdpu, val, bytes, 0xffff_ffff),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn write_stream_ctl(&mut self, mem: &GuestMem, n: usize, val: u32, bytes: u32) {
        let s = &mut self.streams[n];
        let old = s.ctl;
        s.ctl = merge(old, val, bytes, 0x00ff_001f);
        s.ctl &= !(val & bytes & 0x1c00_0000); // SDnSTS: write 1 to clear
        if s.ctl & SD_CTL_SRST != 0 {
            *s = Stream {
                ctl: SD_STS_FIFORDY | SD_CTL_SRST,
                stats: std::mem::take(&mut s.stats),
                ..Default::default()
            };
            if n < FIRST_OUTPUT {
                self.capture.bus.lock().unwrap().close(n);
            }
            return;
        }
        let dir = if n >= FIRST_OUTPUT { "out" } else { "in" };
        if s.ctl & SD_CTL_RUN != 0 && old & SD_CTL_RUN == 0 {
            let base = addr64(s.bdpl, s.bdpu);
            s.bdl = (0..=u64::from(s.lvi))
                .map(|i| {
                    let mut e = [0u8; 16];
                    if !at(base, 16 * i).is_some_and(|gpa| mem.read(gpa, &mut e)) {
                        log::warn!("stream {n}: BDL entry {i} (base {base:#x}) unmapped");
                    }
                    BdlEntry {
                        addr: u64::from_le_bytes(e[0..8].try_into().unwrap()),
                        len: u32::from_le_bytes(e[8..12].try_into().unwrap()),
                        ioc: e[12] & 1 != 0,
                    }
                })
                .collect();
            s.lpib = 0;
            s.be = 0;
            s.bp = 0;
            s.last = Some(Instant::now());
            s.carry = 0;
            s.stats = Stats::default();
            s.out_fifo = Fifo::default();
            if n < FIRST_OUTPUT {
                // A fresh capture starts at the current end of the bus; its
                // reader is created on the first pull (Bus::pull), so a stream
                // that never consumes never holds a reader.
                self.capture.bus.lock().unwrap().close(n);
            }
            let f = Format::decode(s.fmt as u16);
            log::info!(
                "stream {n} ({dir}) start: tag {} fmt {:#06x} = {} Hz {}-bit x{} ch, cbl {} bytes in {} BDL entries",
                s.tag(),
                s.fmt,
                f.rate,
                f.bits,
                f.channels,
                s.cbl,
                s.bdl.len()
            );
        }
        if s.ctl & SD_CTL_RUN == 0 && old & SD_CTL_RUN != 0 {
            s.last = None;
            s.bound = false;
            if n < FIRST_OUTPUT {
                self.capture.bus.lock().unwrap().close(n);
            }
            log::info!(
                "stream {n} ({dir}) stop: {} bytes, peak {}, non-zero samples {}/{}, {} buffer IRQs",
                s.stats.bytes,
                s.stats.peak,
                s.stats.nonzero_samples,
                s.stats.samples,
                s.stats.irqs
            );
        }
    }

    // ---- codec command path --------------------------------------------

    /// Routes a verb to the codec at its address; None (no response at all,
    /// as on QEMU) for an absent codec or indirect addressing.
    fn send_command(&mut self, verb: u32) -> Option<u32> {
        if verb & (1 << 27) != 0 {
            return None;
        }
        let codec = self.codecs.get_mut((verb >> 28) as usize)?;
        Some(codec.command(((verb >> 20) & 0x7f) as u8, verb & 0xfffff))
    }

    fn corb_run(&mut self, mem: &GuestMem) {
        let rintcnt = if self.rirb_cnt == 0 {
            256
        } else {
            self.rirb_cnt
        };
        loop {
            if self.corb_ctl & CORBCTL_RUN == 0 || self.corb_rp & 0xff == self.corb_wp {
                return;
            }
            if self.rirb_count >= rintcnt {
                return; // wait for the driver to drain the RIRB
            }
            let rp = (self.corb_rp + 1) & 0xff;
            let corb = addr64(self.corb_lbase, self.corb_ubase);
            let Some(verb) = at(corb, 4 * u64::from(rp)).and_then(|gpa| mem.read_u32(gpa)) else {
                log::warn!("CORB at {corb:#x} unmapped");
                return;
            };
            self.corb_rp = rp;
            if let Some(resp) = self.send_command(verb) {
                self.response(mem, verb >> 28, resp, rintcnt);
            }
        }
    }

    fn response(&mut self, mem: &GuestMem, cad: u32, resp: u32, rintcnt: u32) {
        if self.rirb_ctl & RIRBCTL_DMA_EN == 0 {
            return;
        }
        let wp = (self.rirb_wp + 1) & 0xff;
        let base = addr64(self.rirb_lbase, self.rirb_ubase);
        let written = at(base, 8 * u64::from(wp)).is_some_and(|gpa| {
            mem.write_u32(gpa, resp) && at(gpa, 4).is_some_and(|g| mem.write_u32(g, cad))
        });
        if !written {
            log::warn!("RIRB at {base:#x} unmapped");
            // As QEMU: the overrun status (and its interrupt) only when enabled.
            if self.rirb_ctl & RIRBCTL_OVERRUN_EN != 0 {
                self.rirb_sts |= RIRBSTS_OVERRUN;
            }
        }
        self.rirb_wp = wp;
        self.rirb_count += 1;
        let corb_empty = self.corb_rp & 0xff == self.corb_wp;
        if (self.rirb_count >= rintcnt || corb_empty) && self.rirb_ctl & RIRBCTL_IRQ_EN != 0 {
            self.rirb_sts |= RIRBSTS_IRQ;
        }
    }

    // ---- stream DMA, paced by the wall clock --------------------------------

    pub fn tick(&mut self, mem: &GuestMem) {
        let now = Instant::now();
        let dp = (self.dp_lbase & 1 != 0).then(|| addr64(self.dp_lbase & !0x7f, self.dp_ubase));
        for n in 0..NUM_STREAMS {
            self.step_stream(mem, n, now, dp);
        }
        self.mix(now);
        self.update_irq();
    }

    /// Advances one running stream by the bytes its format moves since its
    /// last step.
    fn step_stream(&mut self, mem: &GuestMem, n: usize, now: Instant, dp: Option<u64>) {
        let consumer = self.advance_stream(mem, n, now, dp);
        // Only a capture stream that is actually consuming may hold a capture
        // bus reader: a parked cursor would stall the file producer, which
        // paces on the slowest reader. Every non-consuming exit lands here.
        if n < FIRST_OUTPUT && !consumer {
            self.capture.bus.lock().unwrap().close(n);
        }
    }

    /// Advances one stream; returns true when it is a capture stream reading
    /// the capture bus (running, with a bound 16-bit ADC).
    fn advance_stream(&mut self, mem: &GuestMem, n: usize, now: Instant, dp: Option<u64>) -> bool {
        let output = n >= FIRST_OUTPUT;
        let s = &mut self.streams[n];
        let Some(last) = s.last else { return false };
        if !s.running() || s.bdl.is_empty() || s.cbl == 0 {
            return false;
        }
        // The converter bound to this stream's tag: its mixer gain and format.
        let tag = s.tag();
        let bound = self.codecs.iter().find_map(|c| {
            let conv = if output { Some(&c.dac) } else { c.adc.as_ref() }?;
            (conv.stream_tag == tag && tag != 0).then(|| (c.factors(conv), conv.format))
        });
        let gain = bound.map(|(g, _)| g);
        let fmt = match bound {
            Some((_, conv_fmt)) if conv_fmt != 0 => conv_fmt,
            _ => s.fmt as u16,
        };
        s.bound = bound.is_some();
        let f = Format::decode(fmt);
        let consumer = !output && gain.is_some() && f.bits == 16;
        let frame = u64::from(f.frame_bytes());
        let gap = now.saturating_duration_since(last);
        s.stats.max_gap = s.stats.max_gap.max(gap);
        let elapsed = gap.min(MAX_CATCHUP);
        s.last = Some(now);
        // bytes = elapsed * rate; the sub-frame remainder carries over in ns*B/s.
        let total = elapsed.as_nanos() * u128::from(f.bytes_per_sec()) + s.carry;
        let mut bytes = (total / 1_000_000_000) as u64;
        bytes -= bytes % frame;
        s.carry = total - u128::from(bytes) * 1_000_000_000;

        let mut irq = false;
        let mut left = bytes as u32;
        let mut guard = s.bdl.len() * 2 + 2;
        let mut buf = Vec::new();
        while left > 0 && guard > 0 {
            guard -= 1;
            let e = s.bdl[s.be];
            if e.len == 0 {
                s.be = (s.be + 1) % s.bdl.len();
                continue;
            }
            let copy = left
                .min(e.len - s.bp)
                .min(s.cbl.saturating_sub(s.lpib).max(1));
            let gpa = at(e.addr, u64::from(s.bp));
            buf.clear();
            if output {
                buf.resize(copy as usize, 0);
                if gpa.is_some_and(|g| mem.read(g, &mut buf)) {
                    s.stats.inspect(&buf, f);
                    if let Some(g) = gain {
                        if f.bits == 16 {
                            apply_gain_s16(&mut buf, f.channels as usize, g);
                            s.out_fifo
                                .push(f.rate, &s16_to_frames(&buf, f.channels as usize));
                        }
                    }
                }
            } else {
                match gain {
                    Some(g) if f.bits == 16 => {
                        let frames = self.capture.bus.lock().unwrap().pull(
                            n,
                            f.rate,
                            (copy as u64 / frame) as usize,
                        );
                        frames_to_s16(&frames, f.channels as usize, g, &mut buf);
                    }
                    _ => buf.resize(copy as usize, 0),
                }
                s.stats.inspect(&buf, f);
                if !gpa.is_some_and(|g| mem.write(g, &buf)) {
                    log::warn!(
                        "stream {n}: capture buffer at {:#x}+{:#x} unmapped",
                        e.addr,
                        s.bp
                    );
                }
            }
            s.stats.bytes += u64::from(copy);
            s.lpib += copy;
            s.bp += copy;
            left -= copy;
            if s.bp >= e.len {
                irq |= e.ioc;
                s.bp = 0;
                s.be += 1;
                if s.be == s.bdl.len() {
                    s.be = 0;
                    s.lpib = 0;
                }
            }
            if s.lpib >= s.cbl {
                s.lpib = 0;
            }
        }
        if let Some(gpa) = dp.and_then(|dp| at(dp, 8 * n as u64)) {
            mem.write_u32(gpa, s.lpib);
        }
        if irq {
            s.ctl |= SD_STS_BCIS;
            s.stats.irqs += 1;
        }
        if s.stats
            .last_log
            .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(2))
        {
            s.stats.last_log = Some(now);
            log::info!(
                "stream {n} ({}): {} Hz x{} {}-bit, codec bound: {}, {} bytes, peak {}, non-zero {}/{} samples, {} buffer IRQs, max step gap {:?}, capture underruns {}",
                if output { "out" } else { "in" },
                f.rate,
                f.channels,
                f.bits,
                gain.is_some(),
                s.stats.bytes,
                s.stats.peak,
                s.stats.nonzero_samples,
                s.stats.samples,
                s.stats.irqs,
                s.stats.max_gap,
                self.capture.bus.lock().unwrap().underruns
            );
            s.stats.max_gap = Duration::ZERO;
        }
        consumer
    }

    /// Sums every bound output stream onto the bus timeline: the same number of
    /// bus-rate frames from each, once per step, so simultaneous outputs mix
    /// instead of interleaving. The mix feeds the dump and the loopback source.
    fn mix(&mut self, now: Instant) {
        let last = self.bus_last.replace(now).unwrap_or(now);
        let total = now
            .saturating_duration_since(last)
            .min(MAX_CATCHUP)
            .as_nanos()
            * u128::from(BUS_RATE)
            + self.bus_carry;
        let n = (total / 1_000_000_000) as usize;
        self.bus_carry = total - n as u128 * 1_000_000_000;
        if n == 0 {
            return;
        }
        let mut mix: Vec<Frame> = vec![[0.0; 2]; n];
        let mut any = false;
        for s in self.streams[FIRST_OUTPUT..]
            .iter_mut()
            .filter(|s| s.running() && s.bound)
        {
            any = true;
            for (m, f) in mix.iter_mut().zip(s.out_fifo.pull(BUS_RATE, n)) {
                m[0] += f[0];
                m[1] += f[1];
            }
        }
        if !any {
            return;
        }
        if self.capture.loopback {
            self.capture.bus.lock().unwrap().push(BUS_RATE, &mix);
        }
        if let Some(d) = &self.dump {
            let mut pcm = Vec::with_capacity(n * 4);
            frames_to_s16(&mix, 2, (1.0, 1.0), &mut pcm);
            d.send(pcm);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::Kind;
    use std::thread::sleep;

    const RAM: u64 = 0x10_0000;

    fn ctl(kinds: &[Kind], loopback: bool) -> Controller {
        let codecs = kinds.iter().map(|&k| Codec::new(k, true)).collect();
        Controller::new(
            codecs,
            Capture {
                loopback,
                ..Default::default()
            },
            None,
        )
    }
    fn w32(c: &mut Controller, m: &GuestMem, off: u64, v: u32) {
        c.mmio_write(m, off, &v.to_le_bytes());
    }
    fn w16(c: &mut Controller, m: &GuestMem, off: u64, v: u16) {
        c.mmio_write(m, off, &v.to_le_bytes());
    }
    fn w8(c: &mut Controller, m: &GuestMem, off: u64, v: u8) {
        c.mmio_write(m, off, &[v]);
    }
    fn r32(c: &Controller, off: u64) -> u32 {
        let mut b = [0u8; 4];
        c.mmio_read(off, &mut b);
        u32::from_le_bytes(b)
    }
    /// Sends one verb through the immediate command interface.
    fn verb(c: &mut Controller, m: &GuestMem, cad: u32, nid: u32, data: u32) -> u32 {
        w32(c, m, 0x60, cad << 28 | nid << 20 | data);
        w16(c, m, 0x68, (ICS_BUSY | ICS_VALID) as u16); // clear IRV, start
        r32(c, 0x64)
    }
    fn sd(n: usize) -> u64 {
        STREAM_BASE + n as u64 * STREAM_STRIDE
    }
    /// Programs stream `n` with two `len`-byte buffers at `bufs` (BDL at `bdl`).
    fn program(
        c: &mut Controller,
        m: &GuestMem,
        n: usize,
        tag: u32,
        bdl: u64,
        bufs: [u64; 2],
        len: u32,
    ) {
        let mut e = [0u8; 32];
        for (i, a) in bufs.iter().enumerate() {
            e[i * 16..i * 16 + 8].copy_from_slice(&a.to_le_bytes());
            e[i * 16 + 8..i * 16 + 12].copy_from_slice(&len.to_le_bytes());
            e[i * 16 + 12] = 1;
        }
        assert!(m.write(bdl, &e));
        w32(c, m, sd(n) + 0x08, 2 * len);
        w16(c, m, sd(n) + 0x0c, 1);
        w16(c, m, sd(n) + 0x12, 0x0011); // 48 kHz 16-bit stereo
        w32(c, m, sd(n) + 0x18, bdl as u32);
        w32(c, m, sd(n), tag << 20 | SD_CTL_RUN | 1 << 2);
    }
    fn run_for(c: &mut Controller, m: &GuestMem, ms: u64) {
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_millis(ms) {
            sleep(Duration::from_millis(1));
            c.tick(m);
        }
    }

    #[test]
    fn decodes_formats() {
        assert_eq!(
            Format::decode(0x0011),
            Format {
                rate: 48_000,
                bits: 16,
                channels: 2
            }
        );
        assert_eq!(
            Format::decode(0x4011),
            Format {
                rate: 44_100,
                bits: 16,
                channels: 2
            }
        );
        assert_eq!(
            Format::decode(0x0811),
            Format {
                rate: 96_000,
                bits: 16,
                channels: 2
            }
        );
        assert_eq!(Format::decode(0x0011).bytes_per_sec(), 192_000);
    }

    #[test]
    fn reset_handshake_reports_every_codec() {
        let mut ram = vec![0u8; 0x10];
        let m = GuestMem::from_buffer(RAM, &mut ram);
        let mut c = ctl(&[Kind::Output, Kind::Micro], false);
        assert_eq!(r32(&c, 0) & 0xffff, GCAP);
        w32(&mut c, &m, 0x08, 1);
        assert_eq!(r32(&c, 0x0c) >> 16, 0b11, "STATESTS shows codecs 0 and 1");
        w16(&mut c, &m, 0x0e, 0b01); // W1C
        assert_eq!(r32(&c, 0x0c) >> 16, 0b10);
        w32(&mut c, &m, 0x08, 0);
        assert_eq!(r32(&c, 0x0c) >> 16, 0, "reset clears STATESTS");
    }

    #[test]
    fn verbs_are_routed_by_codec_address() {
        let mut ram = vec![0u8; 0x10];
        let m = GuestMem::from_buffer(RAM, &mut ram);
        let mut c = ctl(&[Kind::Output, Kind::Duplex], false);
        w32(&mut c, &m, 0x08, 1);
        assert_eq!(verb(&mut c, &m, 0, 0, 0xf0000), 0x1af4_0012);
        assert_eq!(r32(&c, 0x68) >> 4 & 0xf, 0, "ICS reports codec 0");
        assert_eq!(verb(&mut c, &m, 1, 0, 0xf0000), 0x1af4_0022);
        assert_eq!(r32(&c, 0x68) >> 4 & 0xf, 1, "ICS reports codec 1");
        // An absent codec never answers.
        w32(&mut c, &m, 0x60, 2 << 28 | 0xf0000);
        w16(&mut c, &m, 0x68, (ICS_BUSY | ICS_VALID) as u16);
        assert_eq!(r32(&c, 0x68) & 3, ICS_BUSY, "still busy, no response");
    }

    #[test]
    fn corb_rirb_round_trip_tags_the_codec() {
        let mut ram = vec![0u8; 0x2000];
        let corb = RAM;
        let rirb = RAM + 0x1000;
        ram[4..8].copy_from_slice(&(1u32 << 28 | 0x000f_0000).to_le_bytes()); // codec 1 vendor id
        let m = GuestMem::from_buffer(RAM, &mut ram);
        let mut c = ctl(&[Kind::Output, Kind::Micro], false);
        w32(&mut c, &m, 0x08, 1);
        w32(&mut c, &m, 0x40, corb as u32);
        w32(&mut c, &m, 0x50, rirb as u32);
        w16(&mut c, &m, 0x5a, 1); // RINTCNT
        w8(&mut c, &m, 0x5c, (RIRBCTL_DMA_EN | RIRBCTL_IRQ_EN) as u8);
        w8(&mut c, &m, 0x4c, CORBCTL_RUN as u8);
        w16(&mut c, &m, 0x48, 1); // CORBWP
        assert_eq!(r32(&c, 0x48) >> 16 & 0xff, 1, "CORBRP advanced");
        assert_eq!(m.read_u32(rirb + 8), Some(0x1af4_0032));
        assert_eq!(
            m.read_u32(rirb + 12),
            Some(1),
            "response tagged with codec 1"
        );
        w32(&mut c, &m, 0x20, 0xc000_0000);
        assert!(c.irq_level());
        w8(&mut c, &m, 0x5d, RIRBSTS_IRQ as u8);
        assert!(!c.irq_level());
    }

    #[test]
    fn registers_are_mirrored_at_0x2000() {
        let mut ram = vec![0u8; 0x10];
        let m = GuestMem::from_buffer(RAM, &mut ram);
        let mut c = ctl(&[Kind::Output], false);
        w32(&mut c, &m, ALIAS_BASE + 0x08, 1);
        assert_eq!(r32(&c, 0x08), 1, "write through the mirror");
        w32(&mut c, &m, 0x20, 0x8000_0010);
        assert_eq!(
            r32(&c, ALIAS_BASE + 0x20),
            0x8000_0010,
            "read through the mirror"
        );
    }

    /// Fills `len` bytes at `gpa` with a constant stereo frame.
    fn fill(m: &GuestMem, gpa: u64, len: usize, l: i16, r: i16) {
        let frame = [l.to_le_bytes(), r.to_le_bytes()].concat();
        assert!(m.write(gpa, &frame.repeat(len / 4)));
    }

    fn bus_tail(c: &Controller, n: usize) -> Vec<f32> {
        c.capture
            .bus
            .lock()
            .unwrap()
            .tail(n)
            .iter()
            .map(|f| f[0] * 32768.0)
            .collect()
    }

    #[test]
    fn output_plays_in_real_time_with_mixer_gain_and_ioc() {
        let mut ram = vec![0u8; 0x4000];
        let m = GuestMem::from_buffer(RAM, &mut ram);
        fill(&m, RAM + 0x1000, 960, 1000, 1000);
        fill(&m, RAM + 0x2000, 960, 1000, 1000);
        let mut c = ctl(&[Kind::Duplex], true);
        w32(&mut c, &m, 0x08, 1);
        w32(&mut c, &m, 0x20, 0x8000_0000 | 1 << 4);
        verb(&mut c, &m, 0, 2, 0x70610); // DAC on tag 1
        verb(&mut c, &m, 0, 2, 0x3b000 | 0x44); // DAC out L+R gain 0x44 = -6 dB
        program(&mut c, &m, 4, 1, RAM, [RAM + 0x1000, RAM + 0x2000], 960);
        run_for(&mut c, &m, 7);
        let lpib = r32(&c, sd(4) + 4);
        assert_eq!(lpib, r32(&c, ALIAS_BASE + sd(4) + 4));
        assert!((960..1920).contains(&lpib), "7 ms ~ 1344 bytes, got {lpib}");
        assert_eq!(lpib % 4, 0, "frame aligned");
        assert_ne!(r32(&c, sd(4)) & SD_STS_BCIS, 0, "first buffer completed");
        assert!(c.irq_level());
        assert_eq!(
            c.streams[4].stats.peak, 1000,
            "stats see the guest's samples"
        );
        w8(&mut c, &m, sd(4) + 3, (SD_STS_BCIS >> 24) as u8);
        assert!(!c.irq_level());
        // Past the FIFO prime, the loopback carries the attenuated mix.
        run_for(&mut c, &m, 40);
        let want = 1000.0 * 10f32.powf(-6.0 / 20.0);
        let tail = bus_tail(&c, 100);
        assert!(
            tail.iter().all(|v| (v - want).abs() < 2.0),
            "loopback {:?} vs {want}",
            &tail[..4]
        );
    }

    #[test]
    fn simultaneous_outputs_are_mixed_not_interleaved() {
        let mut ram = vec![0u8; 0x8000];
        let m = GuestMem::from_buffer(RAM, &mut ram);
        for (a, v) in [
            (0x1000, 1000),
            (0x2000, 1000),
            (0x3000, 3000),
            (0x4000, 3000),
        ] {
            fill(&m, RAM + a, 960, v, v);
        }
        let mut c = ctl(&[Kind::Duplex, Kind::Duplex], true);
        w32(&mut c, &m, 0x08, 1);
        verb(&mut c, &m, 0, 2, 0x70610); // codec 0 DAC: tag 1
        verb(&mut c, &m, 1, 2, 0x70620); // codec 1 DAC: tag 2
        program(&mut c, &m, 4, 1, RAM, [RAM + 0x1000, RAM + 0x2000], 960);
        program(
            &mut c,
            &m,
            5,
            2,
            RAM + 0x100,
            [RAM + 0x3000, RAM + 0x4000],
            960,
        );
        run_for(&mut c, &m, 60);
        let tail = bus_tail(&c, 480);
        assert!(
            tail.iter().all(|v| (v - 4000.0).abs() < 2.0),
            "every frame is 1000+3000: {:?}",
            &tail[..8]
        );
    }

    #[test]
    fn concurrent_captures_each_get_the_whole_signal() {
        let mut ram = vec![0u8; 0x10000];
        let m = GuestMem::from_buffer(RAM, &mut ram);
        fill(&m, RAM + 0x1000, 960, 1000, 1000);
        fill(&m, RAM + 0x2000, 960, 1000, 1000);
        let mut c = ctl(&[Kind::Duplex, Kind::Duplex], true);
        w32(&mut c, &m, 0x08, 1);
        verb(&mut c, &m, 0, 2, 0x70610); // DAC tag 1
        verb(&mut c, &m, 0, 4, 0x70630); // codec 0 ADC: tag 3
        verb(&mut c, &m, 1, 4, 0x70640); // codec 1 ADC: tag 4
        program(&mut c, &m, 4, 1, RAM, [RAM + 0x1000, RAM + 0x2000], 960);
        program(
            &mut c,
            &m,
            0,
            3,
            RAM + 0x100,
            [RAM + 0x4000, RAM + 0x5000],
            960,
        );
        run_for(&mut c, &m, 50);
        // A second capture starting late must not disturb the first.
        program(
            &mut c,
            &m,
            1,
            4,
            RAM + 0x200,
            [RAM + 0x6000, RAM + 0x7000],
            960,
        );
        run_for(&mut c, &m, 60);
        for (n, bufs) in [(0, [0x4000, 0x5000]), (1, [0x6000, 0x7000])] {
            let got: Vec<i16> = bufs
                .iter()
                .flat_map(|a| m_read(&m, RAM + a, 960))
                .collect::<Vec<u8>>()
                .chunks(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]]))
                .collect();
            assert!(
                got.iter().all(|&v| v == 1000),
                "capture {n} ring holds only signal: {:?}",
                &got[..8]
            );
        }
        assert_eq!(c.capture.bus.lock().unwrap().underruns, 0);
    }

    #[test]
    fn an_unbound_capture_never_gates_the_raw_producer() {
        let mut ram = vec![0u8; 0x8000];
        let m = GuestMem::from_buffer(RAM, &mut ram);
        let mut c = ctl(&[Kind::Duplex, Kind::Duplex], false);
        w32(&mut c, &m, 0x08, 1);
        verb(&mut c, &m, 0, 4, 0x70630); // codec 0 ADC: tag 3 (bound)
                                         // stream 1 runs with tag 4, which no ADC listens on (unbound)
        program(
            &mut c,
            &m,
            1,
            4,
            RAM + 0x200,
            [RAM + 0x6000, RAM + 0x7000],
            960,
        );
        program(
            &mut c,
            &m,
            0,
            3,
            RAM + 0x100,
            [RAM + 0x4000, RAM + 0x5000],
            960,
        );
        run_for(&mut c, &m, 5);
        let bus = c.capture.bus.lock().unwrap();
        assert!(!bus.has_reader(1), "the unbound stream holds no reader");
        assert!(bus.has_reader(0), "the consuming stream does");
    }

    #[test]
    fn a_capture_that_stops_consuming_drops_its_reader_on_every_path() {
        let mut ram = vec![0u8; 0x8000];
        let m = GuestMem::from_buffer(RAM, &mut ram);
        let mut c = ctl(&[Kind::Duplex, Kind::Duplex], false);
        w32(&mut c, &m, 0x08, 1);
        verb(&mut c, &m, 0, 4, 0x70630); // codec 0 ADC: tag 3
        verb(&mut c, &m, 1, 4, 0x70640); // codec 1 ADC: tag 4
        program(
            &mut c,
            &m,
            0,
            3,
            RAM + 0x100,
            [RAM + 0x4000, RAM + 0x5000],
            960,
        );
        program(
            &mut c,
            &m,
            1,
            4,
            RAM + 0x200,
            [RAM + 0x6000, RAM + 0x7000],
            960,
        );
        run_for(&mut c, &m, 5);
        assert!(
            c.capture.bus.lock().unwrap().has_reader(1),
            "both consume at first"
        );
        // Early-return path: CBL = 0 with RUN still set.
        w32(&mut c, &m, sd(1) + 0x08, 0);
        run_for(&mut c, &m, 3);
        assert!(
            !c.capture.bus.lock().unwrap().has_reader(1),
            "CBL=0 stream drops its reader"
        );
        assert!(
            c.capture.bus.lock().unwrap().has_reader(0),
            "the other keeps reading"
        );
        // Unbind path: retag codec 0's ADC away from stream 0's tag.
        verb(&mut c, &m, 0, 4, 0x70650);
        run_for(&mut c, &m, 3);
        assert!(
            !c.capture.bus.lock().unwrap().has_reader(0),
            "unbound stream drops its reader"
        );
    }

    #[test]
    fn converter_format_drives_pacing() {
        let mut ram = vec![0u8; 0x4000];
        let m = GuestMem::from_buffer(RAM, &mut ram);
        let mut c = ctl(&[Kind::Output], false);
        w32(&mut c, &m, 0x08, 1);
        verb(&mut c, &m, 0, 2, 0x70610);
        verb(&mut c, &m, 0, 2, 0x20811); // converter: 96 kHz 16-bit stereo
        program(&mut c, &m, 4, 1, RAM, [RAM + 0x1000, RAM + 0x2000], 0x1000); // SDnFMT says 48 kHz
        run_for(&mut c, &m, 10);
        let moved = c.streams[4].stats.bytes;
        // 10 ms at 96 kHz = 3840 bytes (48 kHz would be 1920).
        assert!((3000..5000).contains(&moved), "moved {moved} bytes");
    }

    #[test]
    fn rirb_overrun_status_only_when_enabled() {
        for (ctl_bits, want) in [
            (RIRBCTL_DMA_EN, 0),
            (RIRBCTL_DMA_EN | RIRBCTL_OVERRUN_EN, RIRBSTS_OVERRUN),
        ] {
            let mut ram = vec![0u8; 0x1000];
            ram[4..8].copy_from_slice(&0x000f_0000u32.to_le_bytes());
            let m = GuestMem::from_buffer(RAM, &mut ram);
            let mut c = ctl(&[Kind::Output], false);
            w32(&mut c, &m, 0x08, 1);
            w32(&mut c, &m, 0x40, RAM as u32);
            w32(&mut c, &m, 0x50, 0x0800_0000); // RIRB outside guest memory
            w8(&mut c, &m, 0x5c, ctl_bits as u8);
            w8(&mut c, &m, 0x4c, CORBCTL_RUN as u8);
            w16(&mut c, &m, 0x48, 1);
            assert_eq!(
                r32(&c, 0x5c) >> 8 & RIRBSTS_OVERRUN,
                want,
                "RIRBCTL {ctl_bits:#x}"
            );
        }
    }

    #[test]
    fn dma_addresses_that_wrap_are_rejected_not_panicking() {
        let mut ram = vec![0u8; 0x1000];
        let m = GuestMem::from_buffer(RAM, &mut ram);
        let mut c = ctl(&[Kind::Duplex], true);
        w32(&mut c, &m, 0x08, 1);
        verb(&mut c, &m, 0, 2, 0x70610);
        // BDL at the very top of the address space with 9 entries, and a DMA
        // position buffer there too.
        w32(&mut c, &m, sd(4) + 0x08, 4096);
        w16(&mut c, &m, sd(4) + 0x0c, 8);
        w16(&mut c, &m, sd(4) + 0x12, 0x0011);
        w32(&mut c, &m, sd(4) + 0x18, 0xffff_ff80);
        w32(&mut c, &m, sd(4) + 0x1c, 0xffff_ffff);
        w32(&mut c, &m, 0x70, 0xffff_ff81);
        w32(&mut c, &m, 0x74, 0xffff_ffff);
        w32(&mut c, &m, sd(4), 1 << 20 | SD_CTL_RUN);
        run_for(&mut c, &m, 5);
        // CORB/RIRB at the top too.
        w32(&mut c, &m, 0x40, 0xffff_ff80);
        w32(&mut c, &m, 0x44, 0xffff_ffff);
        w32(&mut c, &m, 0x50, 0xffff_ff80);
        w32(&mut c, &m, 0x54, 0xffff_ffff);
        w8(
            &mut c,
            &m,
            0x5c,
            (RIRBCTL_DMA_EN | RIRBCTL_OVERRUN_EN) as u8,
        );
        w8(&mut c, &m, 0x4c, CORBCTL_RUN as u8);
        w16(&mut c, &m, 0x48, 0xff);
        assert_eq!(
            r32(&c, 0x48) >> 16 & 0xff,
            0,
            "unreadable CORB is not consumed"
        );
    }

    #[test]
    fn capture_stream_writes_loopback_audio_into_guest_memory() {
        let mut ram = vec![0u8; 0x8000];
        for b in ram[0x1000..0x1000 + 1920].as_chunks_mut::<4>().0 {
            b[0..2].copy_from_slice(&3000i16.to_le_bytes());
            b[2..4].copy_from_slice(&(-3000i16).to_le_bytes());
        }
        let m = GuestMem::from_buffer(RAM, &mut ram);
        let mut c = ctl(&[Kind::Micro], true);
        w32(&mut c, &m, 0x08, 1);
        w32(&mut c, &m, 0x20, 0x8000_0000 | 1 << 0 | 1 << 4);
        verb(&mut c, &m, 0, 2, 0x70610); // DAC tag 1
        verb(&mut c, &m, 0, 4, 0x70620); // ADC tag 2
                                         // playback: both buffers hold the same pattern
        m.write(RAM + 0x2000, &m_read(&m, RAM + 0x1000, 1920));
        program(&mut c, &m, 4, 1, RAM, [RAM + 0x1000, RAM + 0x2000], 1920);
        // capture into two zeroed buffers
        program(
            &mut c,
            &m,
            0,
            2,
            RAM + 0x100,
            [RAM + 0x4000, RAM + 0x5000],
            960,
        );
        run_for(&mut c, &m, 60);
        let cap = m_read(&m, RAM + 0x4000, 960);
        let s: Vec<i16> = cap
            .chunks(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert!(
            s.chunks(2).any(|f| f == [3000, -3000]),
            "captured the played frames"
        );
        assert!(c.streams[0].stats.peak >= 3000);
        assert_ne!(r32(&c, sd(0)) & SD_STS_BCIS, 0, "capture buffer completed");
        // Muting the ADC input amp silences what the guest records.
        verb(&mut c, &m, 0, 4, 0x37080); // input, L+R, mute
        m.write(RAM + 0x4000, &[0x55; 960]);
        m.write(RAM + 0x5000, &[0x55; 960]);
        run_for(&mut c, &m, 30);
        let both = [m_read(&m, RAM + 0x4000, 960), m_read(&m, RAM + 0x5000, 960)].concat();
        assert!(both.iter().all(|&b| b == 0), "muted capture writes silence");
    }

    fn m_read(m: &GuestMem, gpa: u64, len: usize) -> Vec<u8> {
        let mut v = vec![0u8; len];
        assert!(m.read(gpa, &mut v));
        v
    }

    #[test]
    fn unbound_capture_stream_still_runs_with_silence() {
        let mut ram = vec![0x55u8; 0x4000];
        let m = GuestMem::from_buffer(RAM, &mut ram);
        let mut c = ctl(&[Kind::Output], true); // no ADC at all
        w32(&mut c, &m, 0x08, 1);
        program(&mut c, &m, 0, 3, RAM, [RAM + 0x1000, RAM + 0x2000], 192);
        run_for(&mut c, &m, 5);
        assert_ne!(r32(&c, sd(0) + 4), 0, "position advances");
        assert!(m_read(&m, RAM + 0x1000, 192).iter().all(|&b| b == 0));
    }

    #[test]
    fn msi_fires_on_rising_edge_and_new_sources_only() {
        use std::io::Read;
        use std::os::fd::FromRawFd;
        let mut ram = vec![0u8; 0x10];
        let m = GuestMem::from_buffer(RAM, &mut ram);
        let mut c = ctl(&[Kind::Output], false);
        // SAFETY: eventfd returns a fresh fd that File then owns.
        let efd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK) };
        let mut counter = unsafe { File::from_raw_fd(efd) };
        c.set_msi_fd(Some(counter.try_clone().unwrap()));
        w32(&mut c, &m, 0x08, 1);
        w16(&mut c, &m, 0x0c, 1); // WAKEEN codec 0: STATESTS now raises CIS
        w32(&mut c, &m, 0x20, 0xc000_0000);
        let mut n = [0u8; 8];
        counter.read_exact(&mut n).unwrap();
        assert_eq!(u64::from_le_bytes(n), 1, "rising edge");
        c.update_irq();
        c.update_irq();
        assert!(counter.read_exact(&mut n).is_err(), "level held: no repeat");
        c.streams[4].ctl |= SD_STS_BCIS;
        w32(&mut c, &m, 0x20, 0xc000_0010); // stream 4 enabled -> new source
        counter.read_exact(&mut n).unwrap();
        assert_eq!(u64::from_le_bytes(n), 1, "new source while asserted");
    }
}
