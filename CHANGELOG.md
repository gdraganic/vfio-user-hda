# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/).

## Unreleased

## 0.1.0

First release.

### Added

- Intel HD Audio controller served over vfio-user: ICH9 (`8086:293e`) and ICH6
  (`8086:2668`) models, CORB/RIRB, the immediate command interface, four output and
  four input streams, a DMA position buffer, and the register mirror at `0x2000`.
- `output`, `duplex` and `micro` codecs (one to fifteen per controller), with
  optional mixer emulation.
- Playback with all output streams mixed on a 48 kHz bus.
- Capture from the device's own output (`loopback`), a raw S16LE file or FIFO, or
  silence, with an independent cursor per capture stream.
- INTx and MSI interrupts.
- Reconnects after the guest reboots.
- Optional raw PCM dump of the output mix.
- Windows guest test helper (`tools/windows/audiotest.ps1`).
