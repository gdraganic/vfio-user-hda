// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Goran Draganić

//! vfio-user-hda: an Intel HD Audio controller with QEMU-compatible codecs, served
//! to a Cloud Hypervisor guest over vfio-user (`--user-device socket=<path>` or
//! `vm.add-user-device`). Windows and Linux drive it with their inbox HD Audio
//! drivers, so a guest without a sound card gets playback and capture devices.
//!
//! Output is consumed in real time (optionally dumped as raw PCM); capture is
//! fed from the device's own output (`loopback`, the default: a "stereo mix"),
//! a raw S16LE file or FIFO, or silence. The process keeps listening after a
//! disconnect, so the device survives guest reboots.

mod audio;
mod codec;
mod hda;
mod mem;
mod pci;
mod sink;

use std::fs::{self, File, OpenOptions};
use std::io;
use std::mem::size_of;
use std::path::PathBuf;
use std::process::exit;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use vfio_bindings::bindings::vfio::{
    vfio_region_info, VFIO_IRQ_INFO_AUTOMASKED, VFIO_IRQ_INFO_EVENTFD, VFIO_IRQ_INFO_MASKABLE,
    VFIO_IRQ_INFO_NORESIZE, VFIO_IRQ_SET_ACTION_MASK, VFIO_IRQ_SET_ACTION_TRIGGER,
    VFIO_IRQ_SET_ACTION_UNMASK, VFIO_IRQ_SET_DATA_EVENTFD, VFIO_PCI_BAR0_REGION_INDEX,
    VFIO_PCI_CONFIG_REGION_INDEX, VFIO_PCI_INTX_IRQ_INDEX, VFIO_PCI_MSI_IRQ_INDEX,
    VFIO_PCI_NUM_IRQS, VFIO_PCI_NUM_REGIONS, VFIO_REGION_INFO_FLAG_READ,
    VFIO_REGION_INFO_FLAG_WRITE,
};
use vfio_user::{DmaMapFlags, DmaUnmapFlags, IrqInfo, Server, ServerBackend, ServerRegion};

use audio::InputSource;
use codec::{Codec, Kind};
use pci::Model;

const USAGE: &str = "usage: vfio-user-hda --socket <path>
    [--model ich9|ich6]            controller (default ich9)
    [--codec output|duplex|micro]  repeatable, one per codec address (default duplex)
    [--mixer on|off]               amp emulation, gain/mute applied (default on)
    [--msi on|off]                 offer an MSI capability (default on)
    [--input loopback|silence|raw:PATH:RATE:CHANNELS]  capture source (default loopback)
    [--dump PATH]                  append the output mix (48 kHz S16LE stereo) as raw PCM";

struct Options {
    socket: PathBuf,
    model: Model,
    codecs: Vec<Kind>,
    mixer: bool,
    msi: bool,
    input: InputSource,
    dump: Option<PathBuf>,
}

fn fail(msg: &str) -> ! {
    eprintln!("{msg}\n{USAGE}");
    exit(2)
}

fn on_off(v: Option<String>) -> bool {
    match v.as_deref() {
        Some("on") => true,
        Some("off") => false,
        _ => fail("expected on|off"),
    }
}

fn parse_args() -> Options {
    let mut socket = None;
    let mut o = Options {
        socket: PathBuf::new(),
        model: Model::Ich9,
        codecs: Vec::new(),
        mixer: true,
        msi: true,
        input: InputSource::Loopback,
        dump: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut val = || {
            args.next()
                .unwrap_or_else(|| fail(&format!("{a} needs a value")))
        };
        match a.as_str() {
            "--socket" => socket = Some(PathBuf::from(val())),
            "--model" => o.model = val().parse().unwrap_or_else(|e: String| fail(&e)),
            "--codec" => o
                .codecs
                .push(val().parse().unwrap_or_else(|e: String| fail(&e))),
            "--mixer" => o.mixer = on_off(Some(val())),
            "--msi" => o.msi = on_off(Some(val())),
            "--input" => o.input = val().parse().unwrap_or_else(|e: String| fail(&e)),
            "--dump" => o.dump = Some(PathBuf::from(val())),
            "-h" | "--help" => {
                println!("{USAGE}");
                exit(0)
            }
            _ => fail(&format!("unknown argument {a}")),
        }
    }
    o.socket = socket.unwrap_or_else(|| fail("--socket is required"));
    if o.codecs.is_empty() {
        o.codecs.push(Kind::Duplex);
    }
    if o.codecs.len() > 15 {
        fail("at most 15 codecs");
    }
    o
}

struct Device {
    config: pci::ConfigSpace,
    hda: hda::Controller,
    mem: mem::GuestMem,
    /// BAR accesses since the last report (each one is a VM exit plus a socket
    /// round trip).
    mmio_reads: u64,
    mmio_writes: u64,
}

struct Backend(Arc<Mutex<Device>>);

impl ServerBackend for Backend {
    fn region_read(&mut self, region: u32, offset: u64, data: &mut [u8]) -> io::Result<()> {
        let dev = &mut *self.0.lock().unwrap();
        match region {
            VFIO_PCI_CONFIG_REGION_INDEX => dev.config.read(offset, data),
            VFIO_PCI_BAR0_REGION_INDEX => {
                dev.mmio_reads += 1;
                dev.hda.mmio_read(offset, data)
            }
            _ => data.fill(0),
        }
        Ok(())
    }

    fn region_write(&mut self, region: u32, offset: u64, data: &[u8]) -> io::Result<()> {
        let dev = &mut *self.0.lock().unwrap();
        match region {
            VFIO_PCI_CONFIG_REGION_INDEX => dev.config.write(offset, data),
            VFIO_PCI_BAR0_REGION_INDEX => {
                dev.mmio_writes += 1;
                dev.hda.mmio_write(&dev.mem, offset, data)
            }
            _ => {}
        }
        Ok(())
    }

    fn dma_map(
        &mut self,
        _flags: DmaMapFlags,
        offset: u64,
        address: u64,
        size: u64,
        fd: Option<File>,
    ) -> io::Result<()> {
        self.0.lock().unwrap().mem.map(address, size, offset, fd)
    }

    fn dma_unmap(&mut self, flags: DmaUnmapFlags, address: u64, size: u64) -> io::Result<()> {
        let mut dev = self.0.lock().unwrap();
        if flags.contains(DmaUnmapFlags::UNMAP_ALL) {
            dev.mem = mem::GuestMem::default();
        } else {
            dev.mem.unmap(address, size);
        }
        Ok(())
    }

    fn reset(&mut self) -> io::Result<()> {
        log::info!("device reset");
        self.0.lock().unwrap().hda.reset();
        Ok(())
    }

    fn set_irqs(
        &mut self,
        index: u32,
        flags: u32,
        start: u32,
        count: u32,
        fds: Vec<File>,
    ) -> io::Result<()> {
        log::debug!(
            "set_irqs index={index} flags={flags:#x} start={start} count={count} fds={}",
            fds.len()
        );
        let mut dev = self.0.lock().unwrap();
        if flags & VFIO_IRQ_SET_ACTION_TRIGGER != 0 {
            // count 0 (any data type) disables the index; an eventfd enables it.
            let fd = if count > 0 && flags & VFIO_IRQ_SET_DATA_EVENTFD != 0 {
                fds.into_iter().next()
            } else {
                None
            };
            let state = if fd.is_some() { "enabled" } else { "disabled" };
            match index {
                VFIO_PCI_INTX_IRQ_INDEX => {
                    log::info!("INTx {state}");
                    dev.hda.set_intx_fd(fd);
                }
                VFIO_PCI_MSI_IRQ_INDEX => {
                    log::info!("MSI {state}");
                    dev.hda.set_msi_fd(fd);
                }
                _ => {}
            }
        } else if index == VFIO_PCI_INTX_IRQ_INDEX && flags & VFIO_IRQ_SET_ACTION_UNMASK != 0 {
            dev.hda.unmask();
        } else if index == VFIO_PCI_INTX_IRQ_INDEX && flags & VFIO_IRQ_SET_ACTION_MASK != 0 {
            dev.hda.mask();
        }
        Ok(())
    }
}

fn regions() -> Vec<ServerRegion> {
    (0..VFIO_PCI_NUM_REGIONS)
        .map(|index| {
            let mut r = vfio_region_info {
                argsz: size_of::<vfio_region_info>() as u32,
                index,
                ..Default::default()
            };
            let size = match index {
                VFIO_PCI_BAR0_REGION_INDEX => u64::from(pci::BAR0_SIZE),
                VFIO_PCI_CONFIG_REGION_INDEX => pci::CONFIG_SIZE,
                _ => 0,
            };
            if size > 0 {
                r.size = size;
                r.flags = VFIO_REGION_INFO_FLAG_READ | VFIO_REGION_INFO_FLAG_WRITE;
            }
            // Not mmappable: every BAR access traps to this process.
            ServerRegion {
                region_info: r,
                sparse_areas: Vec::new(),
                mmap_fd: None,
            }
        })
        .collect()
}

fn irqs(msi: bool) -> Vec<IrqInfo> {
    (0..VFIO_PCI_NUM_IRQS)
        .map(|index| match index {
            VFIO_PCI_INTX_IRQ_INDEX => IrqInfo {
                index,
                count: 1,
                flags: VFIO_IRQ_INFO_EVENTFD | VFIO_IRQ_INFO_MASKABLE | VFIO_IRQ_INFO_AUTOMASKED,
            },
            VFIO_PCI_MSI_IRQ_INDEX if msi => IrqInfo {
                index,
                count: 1,
                flags: VFIO_IRQ_INFO_EVENTFD | VFIO_IRQ_INFO_NORESIZE,
            },
            _ => IrqInfo {
                index,
                count: 0,
                flags: 0,
            },
        })
        .collect()
}

fn main() {
    // Log records are written by their own thread: some are emitted with the
    // device lock held, and a blocked stderr must not stall the audio clock.
    let log_sink = sink::Sink::spawn("log-writer", Box::new(io::stderr()), 4096);
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format_timestamp_millis()
        .target(env_logger::Target::Pipe(Box::new(sink::SinkWriter(
            log_sink,
        ))))
        .init();
    let o = parse_args();

    let capture = hda::Capture {
        loopback: o.input == InputSource::Loopback,
        ..Default::default()
    };
    if let InputSource::Raw {
        path,
        rate,
        channels,
    } = &o.input
    {
        audio::spawn_raw_reader(Arc::clone(&capture.bus), path.clone(), *rate, *channels);
    }
    let dump = o.dump.as_ref().map(|p| {
        let f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
            .unwrap_or_else(|e| {
                eprintln!("open {}: {e}", p.display());
                exit(1)
            });
        // ~2 s of 1 ms chunks at 48 kHz stereo before data is dropped.
        sink::Sink::spawn("dump-writer", Box::new(f), 2048)
    });

    let _ = fs::remove_file(&o.socket);
    let server = Server::new(&o.socket, true, irqs(o.msi), regions()).unwrap_or_else(|e| {
        eprintln!("listen on {}: {e:?}", o.socket.display());
        exit(1)
    });
    log::info!(
        "listening on {}: {:?}, codecs {:?}, mixer {}, msi {}, input {:?}",
        o.socket.display(),
        o.model,
        o.codecs,
        o.mixer,
        o.msi,
        o.input
    );

    let codecs = || {
        o.codecs
            .iter()
            .map(|&k| Codec::new(k, o.mixer))
            .collect::<Vec<_>>()
    };
    let dev = Arc::new(Mutex::new(Device {
        config: pci::ConfigSpace::new(o.model, o.msi),
        hda: hda::Controller::new(codecs(), capture.clone(), dump),
        mem: mem::GuestMem::default(),
        mmio_reads: 0,
        mmio_writes: 0,
    }));

    let ticker = Arc::clone(&dev);
    thread::spawn(move || {
        let mut report = std::time::Instant::now();
        let (mut max_wake, mut max_lock, mut max_tick) =
            (Duration::ZERO, Duration::ZERO, Duration::ZERO);
        loop {
            let t0 = std::time::Instant::now();
            thread::sleep(Duration::from_millis(1));
            let t1 = std::time::Instant::now();
            let d = &mut *ticker.lock().unwrap();
            let t2 = std::time::Instant::now();
            d.hda.tick(&d.mem);
            let t3 = std::time::Instant::now();
            max_wake = max_wake.max(t1 - t0);
            max_lock = max_lock.max(t2 - t1);
            max_tick = max_tick.max(t3 - t2);
            let secs = report.elapsed().as_secs_f64();
            if secs >= 10.0 {
                if d.mmio_reads + d.mmio_writes > 0 {
                    log::info!(
                        "register access: {:.0} reads/s, {:.0} writes/s; {} interrupts, {} dump chunks dropped so far; ticker max sleep {:?}, lock wait {:?}, tick {:?}",
                        d.mmio_reads as f64 / secs,
                        d.mmio_writes as f64 / secs,
                        d.hda.irq_count,
                        d.hda.dump_dropped(),
                        max_wake,
                        max_lock,
                        max_tick
                    );
                }
                (max_wake, max_lock, max_tick) = (Duration::ZERO, Duration::ZERO, Duration::ZERO);
                d.mmio_reads = 0;
                d.mmio_writes = 0;
                report = std::time::Instant::now();
            }
        }
    });

    // One VMM connection at a time; a guest reboot or VMM restart reconnects
    // and gets a freshly reset device.
    loop {
        let result = server.run(&mut Backend(Arc::clone(&dev)));
        let mut d = dev.lock().unwrap();
        log::info!(
            "connection closed ({result:?}); {} interrupts delivered",
            d.hda.irq_count
        );
        d.config = pci::ConfigSpace::new(o.model, o.msi);
        d.mem = mem::GuestMem::default();
        d.hda.set_intx_fd(None);
        d.hda.set_msi_fd(None);
        d.hda.reset();
    }
}
