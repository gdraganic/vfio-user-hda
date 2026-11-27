# vfio-user-hda

An emulated **Intel High Definition Audio** controller with playback and capture,
served to [Cloud Hypervisor](https://github.com/cloud-hypervisor/cloud-hypervisor)
guests over [vfio-user](https://www.qemu.org/docs/master/interop/vfio-user.html).

Cloud Hypervisor has no sound device. `vfio-user-hda` runs next to it as a separate
process and appears in the guest as an ordinary Intel HD Audio PCI controller, so the
guest's **built-in** HD Audio drivers bind to it: no guest driver to install, sign or
license. A Windows guest gets working *Speakers* and *Line In* (or *Microphone*)
endpoints. A screen-streaming or recording tool inside the guest can then capture
system audio.

The device model follows QEMU's `ich9-intel-hda` / `intel-hda` controllers and its
`hda-output`, `hda-duplex` and `hda-micro` codecs, reimplemented in Rust. No QEMU
code is included.

## Features

- **Controllers:** Intel ICH9 (`8086:293e`, the default) or ICH6 (`8086:2668`).
- **Codecs:** one to fifteen per controller. Each is `output` (line out), `duplex`
  (line out and line in) or `micro` (speaker and microphone).
- **Playback and capture:** four output and four input stream descriptors, with
  CORB/RIRB command rings, the immediate command interface and a DMA position
  buffer. The whole register file is also mirrored at offset `0x2000`.
- **Mixer emulation:** amplifier capabilities are advertised and the guest's volume
  and mute are applied to the audio. It can be turned off.
- **Mixing:** all running output streams are resampled onto one 48 kHz bus and
  summed.
- **Capture sources:** the device's own output (`loopback`, like a "stereo mix"), a
  raw S16LE file or FIFO, or silence. Each capture stream reads through its own
  cursor and resamples to its own rate, so concurrent captures each get the whole
  signal.
- **Interrupts:** legacy INTx, or MSI (one vector, 64-bit addresses).
- **Real-time pacing:** streams advance with the wall clock, so the guest's audio
  engine sees a device that runs in real time.
- **Robustness:** the process survives guest reboots by accepting the VMM's
  reconnect. It never blocks the audio clock on disk I/O: the PCM dump and log
  writes go through bounded queues and are dropped rather than waited for. Every
  guest-programmed DMA address is bounds- and overflow-checked.

## Requirements

- A Linux host.
- Cloud Hypervisor with vfio-user support, started with **shared guest memory**
  (`--memory ...,shared=on`). The device needs the memory file descriptors that
  Cloud Hypervisor only passes when guest RAM is shared. Tested with Cloud
  Hypervisor v55.
- Rust (stable) to build.

## Build

```sh
cargo build --release
# binary: target/release/vfio-user-hda
```

## Quick start

Start the device. It listens on a Unix socket, and the socket path is removed and
recreated at startup.

```sh
target/release/vfio-user-hda --socket /run/vfio-user-hda/vm1.sock
```

Attach it when the VM is created:

```sh
cloud-hypervisor \
    --memory size=8G,shared=on \
    --user-device socket=/run/vfio-user-hda/vm1.sock \
    ...
```

Or hot-plug it into a running VM, and remove it again:

```sh
ch-remote --api-socket /path/to/api.sock add-user-device socket=/run/vfio-user-hda/vm1.sock
ch-remote --api-socket /path/to/api.sock remove-device <id returned by add-user-device>
```

Use one `vfio-user-hda` process per VM. The process keeps listening after a disconnect,
so the device comes back after a guest reboot. Stop the process when the VM is gone.

## Options

| Option | Default | Meaning |
|---|---|---|
| `--socket PATH` | required | vfio-user socket to listen on |
| `--model ich9\|ich6` | `ich9` | Controller identity |
| `--codec output\|duplex\|micro` | `duplex` | Codec at the next codec address. Repeat for more codecs (up to 15) |
| `--mixer on\|off` | `on` | Advertise amplifiers and apply the guest's gain and mute |
| `--msi on\|off` | `on` | Offer an MSI capability. INTx is always available |
| `--input loopback\|silence\|raw:PATH:RATE:CHANNELS` | `loopback` | Source for capture streams. `raw` reads S16LE frames from a file or FIFO, in real time |
| `--dump PATH` | none | Append the output mix to `PATH` as raw 48 kHz S16LE stereo |

Logging uses [`env_logger`](https://docs.rs/env_logger), and the default level is
`info`, e.g. `RUST_LOG=vfio_user_hda=debug`. `env_logger` matches targets by prefix,
so a directive for the `vfio_user` library also covers this crate. To quieten only
the library, use `RUST_LOG=vfio_user=warn,vfio_user_hda=info`. At `info` the process
reports stream start/stop, per-stream statistics every 2 s (level, buffer
interrupts, the largest gap between DMA steps, capture underruns) and
register-access rates.

## Guests

**Windows.** Verified on Windows Server 2025:
- **Drivers:** the built-in drivers (`hdaudbus.sys`, `HdAudio.sys`) bind the
  controller and the codecs automatically, with no reboot.
- **Endpoints:** the `duplex` codec gives *Speakers* and *Line In*, and `micro`
  gives *Speakers* and *Microphone*.
- **Interrupts:** Windows' HD Audio bus driver uses INTx unless MSI is enabled for
  the device instance with the standard registry override
  (`...\Device Parameters\Interrupt Management\MessageSignaledInterruptProperties\MSISupported = 1`).
  Both modes work.
- **Volume:** with `--mixer off` the endpoints have no hardware volume. Windows
  then applies software gain, and its scalar 1.0 means +30 dB on a microphone. Set
  the level in dB when you need unity gain.

**Linux.** Linux's `snd-hda-intel` driver binds the same controllers and is expected
to work (using MSI), but it has not been tested yet.

## How it works

```
 guest ── MMIO / config space ──► Cloud Hypervisor ── vfio-user socket ──► vfio-user-hda
       ◄── INTx / MSI (eventfd) ───                                              │
       ◄─────────── DMA: shared guest-memory fds, mapped by vfio-user-hda ───────┘
```

- **Device process:** `vfio-user-hda` is a vfio-user server. It serves the PCI
  configuration space and one 16 KiB memory BAR. The BAR is not mmapped, so every
  register access reaches the process.
- **Guest memory:** guest RAM arrives as `DMA_MAP` file descriptors and is mapped
  `MAP_SHARED`.
- **Pacing:** a 1 ms ticker advances every running stream by exactly the bytes its
  format moves in the elapsed time, carrying the sub-frame remainder.
- **Playback:** output data goes through the DAC bound to the stream's tag, with
  mixer gain applied, into a per-stream FIFO. Once per tick all output FIFOs are
  resampled to 48 kHz and summed into one mix, which feeds the dump and the
  loopback capture source.
- **Capture:** each input stream reads the capture bus through its own cursor and
  resamples to its own rate.
- **Interrupts:** a buffer completion sets the stream's status bit and raises the
  interrupt. INTx is level-like: it is re-armed by the VMM's unmask after a register
  access and fires on the next state change. MSI is edge-triggered: it fires when
  the line rises or a new enabled source appears.

Source layout:

| File | Contents |
|---|---|
| `src/main.rs` | Command line, vfio-user backend, ticker thread, reconnect loop |
| `src/pci.rs` | PCI configuration space, controller models, MSI capability |
| `src/hda.rs` | Controller registers, command rings, streams, DMA pacing, mixing, interrupts |
| `src/codec.rs` | `output`, `duplex` and `micro` codecs, verbs, mixer |
| `src/audio.rs` | Output FIFOs, capture bus with per-reader cursors, sample conversion, raw file source |
| `src/mem.rs` | Guest memory regions from `DMA_MAP` |
| `src/sink.rs` | Non-blocking writer threads for the dump and the log |

## Limitations

- **No device state in snapshots:** the device's state is not saved in Cloud
  Hypervisor snapshots, and Cloud Hypervisor does not save vfio-user device state.
  Restoring a memory snapshot of a guest that was using the device is not supported.
  A brief pause and resume works.
- **16-bit only:** sample handling covers 16-bit PCM, which is what the codecs
  advertise.
- **One connection:** one VMM connection at a time, so one process per VM.
- **Device identity:** the device borrows other vendors' identifiers, as QEMU's
  emulated devices do:
  - the controller reports Intel's PCI IDs (`8086:293e` / `8086:2668`);
  - the PCI subsystem ID is `1af4:1100`;
  - the codecs report QEMU's codec IDs (`1af4:0011`–`0032`).

  `0x1af4` is the PCI vendor ID allocated to Red Hat, Inc. and used by QEMU. It is
  kept here only so guests treat the device exactly like QEMU's. Guests bind their
  generic HD Audio drivers by class, so the IDs matter only for display and quirks.
- **Untested:** a cold-plugged device (`--user-device` at VM creation) has not been
  tested; the tests used hot-plug. Linux guests have not been tested yet.

## Security

The guest is untrusted. Everything it programs (register values, DMA addresses,
buffer lengths, BDL entries) is validated before use; out-of-range or wrapping
addresses are treated as unmapped memory. The socket, `--dump` and `--input` paths
come from whoever starts the process and are trusted, so put the socket in a
directory only the VMM can reach. See [SECURITY.md](SECURITY.md) for reporting
vulnerabilities.

## Testing

```sh
cargo test
```

The unit tests drive the controller through its registers against an in-memory guest
RAM. They cover:
- the codec verbs;
- CORB/RIRB and the immediate command interface;
- real-time stream pacing;
- mixing and concurrent captures;
- the converter format;
- overflow-checked DMA.

[docs/testing.md](docs/testing.md) describes the end-to-end check on a Windows guest
with `tools/windows/audiotest.ps1`, a WASAPI helper that plays tones and records
endpoints. It also counts sample-level breaks in a recorded sine, and proves its own
detector first.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
