# AGENTS.md — vfio-user-hda

Guidance for coding agents and contributors working in this repository. Read it before
changing code. Human-facing docs: [README.md](README.md),
[CONTRIBUTING.md](CONTRIBUTING.md), [docs/testing.md](docs/testing.md).

**What this is:** an Intel HD Audio controller and codecs served over **vfio-user**,
so Cloud Hypervisor guests get playback and capture through their built-in HD Audio
drivers. It is a Rust binary crate with one process per VM. Behaviour follows QEMU's
`intel-hda` and `hda-codec` and the Intel HDA specification, reimplemented with no
QEMU code.

## Commands

```sh
cargo fmt --check                          # CI gate
cargo clippy --all-targets -- -D warnings  # CI gate
cargo test                                 # CI gate (unit tests, in-memory guest RAM)
cargo build --release                      # target/release/vfio-user-hda

# run, then attach to a VM started with --memory ...,shared=on
RUST_LOG=vfio_user_hda=debug target/release/vfio-user-hda --socket /tmp/hda.sock --dump /tmp/mix.pcm
ch-remote --api-socket <api.sock> add-user-device socket=/tmp/hda.sock
```

CI (`.github/workflows/ci.yml`) runs exactly the first four commands.

## Layout

| File | Responsibility |
|---|---|
| `src/main.rs` | CLI parsing, vfio-user `ServerBackend` (config space, BAR0, DMA map/unmap, IRQ setup), ticker thread, reconnect loop |
| `src/pci.rs` | Type-0 config space: ICH9/ICH6 identity, 64-bit BAR0 sizing, HDCTL, optional MSI capability at 0x60 |
| `src/hda.rs` | Controller: register file (mirrored at +0x2000), CORB/RIRB, immediate commands, 8 stream descriptors, wall-clock DMA pacing, output mix, interrupts; most unit tests |
| `src/codec.rs` | `output` / `duplex` / `micro` codecs: parameters, verbs, converters, mixer amps |
| `src/audio.rs` | `Fifo` (per output stream → mix bus), `Bus` (capture source with per-reader cursors), S16 conversion, raw file reader thread |
| `src/mem.rs` | Guest RAM: `DMA_MAP` fds mapped `MAP_SHARED`; bounds-checked read/write |
| `src/sink.rs` | Non-blocking writer threads (PCM dump, log) |
| `tools/windows/audiotest.ps1` | Windows guest WASAPI harness (play, record, sine-continuity checker with self-test) |

## Invariants: never break these

**Never block the audio clock.** The ticker holds the device mutex while streams
advance, and the vfio-user server thread needs the same mutex for every register
access. Any blocking call on that path stops both the audio and the guest's MMIO:
file or socket writes, waiting on a channel, sleeping, or logging straight to a slow
stderr. Under host disk pressure a synchronous dump write once blocked for 660 ms and
the guest lost seconds of capture. Everything that writes to a file goes through
`sink::Sink` (bounded queue, drop on full). The logger is wired to a `Sink` too.

**The guest is hostile.** Every value the guest programs is untrusted: registers,
DMA addresses, CBL, LVI, BDL entries, verbs.
- Compute guest addresses with `at(base, off)` (`checked_add`). A wrap means
  unmapped memory, never a panic; debug builds panic on overflow.
- `GuestMem` accesses must stay inside one mapped region.
- Every loop must be bounded by something the device controls (e.g. the BDL walk's
  `guard`, CORB processing bounded by pointer equality and RINTCNT).
- Allocations must be bounded by device-controlled values: per-tick transfer sizes
  are capped by `MAX_CATCHUP`, and BDL length by LVI ≤ 255.

**INTx fires on state changes and ticks, never inside the unmask.** Cloud Hypervisor
unmasks INTx after every BAR access. That access is usually the ISR reading INTSTS
before it clears the source, so firing on unmask causes spurious interrupts.
`update_irq` fires only when the line is asserted *and* armed. The unmask only
re-arms, and a pending assertion fires on the next state change or tick (≤ 1 ms).

**MSI is edge-triggered.** Fire when the level rises or when a newly *enabled*
source appears (`prev_sources`). Never fire on every update while the level stays
high.

**Only consuming capture streams hold a `Bus` reader.** `Bus::ahead()` follows the
slowest reader (`max` backlog) so the raw file producer never overruns an unread
cursor. A parked reader therefore stalls the producer forever.
- Readers are created lazily on the stream's first `Bus::pull`, positioned at the
  bus end, so a new capture hears nothing from before it started.
- `step_stream` closes the reader on **every** step where the stream does not
  consume: not running, no BDL, CBL 0, unbound, or not 16-bit.
- Stop, SRST and controller reset close it too.
- A new early-return path in `advance_stream` must keep returning `false`; never
  bypass the `step_stream` wrapper.
- Regression tests: `a_late_reader_does_not_make_the_producer_trim_an_earlier_readers_audio`,
  `a_capture_that_stops_consuming_drops_its_reader_on_every_path`,
  `an_unbound_capture_never_gates_the_raw_producer`.

**Outputs are mixed, never concatenated.**
- Each bound output stream feeds its own `Fifo`.
- Once per tick, `Controller::mix` pulls the *same* number of `BUS_RATE` (48 kHz)
  frames from every running bound output, on one bus clock (`bus_last`,
  `bus_carry`), and sums them.
- The mix is pushed once to the loopback `Bus` and once to the dump, so the dump is
  always the 48 kHz S16LE stereo mix.

**Each capture reader is independent.** One capture must never consume, clear or
reposition another's cursor (`bus_readers_are_independent`,
`concurrent_captures_each_get_the_whole_signal`).

**The converter format drives pacing (as QEMU).**
- A stream bound to a converter with a non-zero format is paced and interpreted by
  the converter's format.
- `SDnFMT` is the fallback only when no converter is bound or its format is 0.

**Deliberate behaviours that look like bugs but are not:**
- *Matching QEMU:*
  - an absent codec address gets **no** response (ICS stays busy);
  - the RIRB overrun status is set only when RIRBCTL.OIC (bit 2) is set.
- *Deviating from QEMU on purpose (follows the HDA spec):*
  - STATESTS reports the codecs when CRST goes 0 → 1, not during reset;
  - SRST resets the whole stream descriptor, not just CTL;
  - the stream status bits are write-1-to-clear in a 32-bit CTL write as well as in
    a byte write.
- Any new deviation needs a comment saying why.

**One VMM connection at a time; reconnect resets everything.** After a disconnect
(guest reboot, VMM restart) `main` rebuilds the config space, drops all guest
mappings, clears both IRQ eventfds and resets the controller before accepting again.

**`unsafe` is limited to `mem.rs` (mmap and copies) and tests,** and every block has
a `// SAFETY:` comment.

**Lock order.** Device mutex → `Bus` mutex. The raw reader thread takes only the
`Bus` mutex, and the `Sink` threads take neither. Never take the device mutex while
holding the `Bus` mutex.

## Anti-patterns

```rust
// WRONG: blocking I/O with the device lock held: stalls audio and guest MMIO
self.dump_file.write_all(&buf)?;
// RIGHT
self.dump.send(buf);            // Sink: bounded queue, drop on full

// WRONG: guest-controlled address arithmetic
mem.read(base + 16 * i, &mut e);
// RIGHT
at(base, 16 * i).is_some_and(|gpa| mem.read(gpa, &mut e))

// WRONG: each output stream pushes its own frames into the capture bus
self.capture.bus.lock().unwrap().push(f.rate, &frames);   // interleaves outputs
// RIGHT: push into the stream's Fifo; Controller::mix sums all streams once per tick

// WRONG: open a capture reader at RUN, or return early without closing it
bus.open(n);        // a stream that never pulls now gates the file producer forever
```

## Tests

- **Unit tests** live next to the code, and most controller tests are at the bottom
  of `src/hda.rs`. Helpers: `ctl`, `w32` / `w16` / `w8`, `r32`, `verb` (immediate
  command), `program` (sets up a two-entry BDL stream), `fill`, `run_for`,
  `bus_tail`.
- **A behaviour change needs a test that fails without it.** Prove it by temporarily
  reverting the fix.
- **No timing luck.** Real-time tests assert byte counts and positions with
  tolerances wide enough for a loaded CI runner; there are no fixed sleeps that
  assume an exact schedule.
- **Never pin prose or log text in tests.**

## End-to-end checks (Windows guest)

Follow [docs/testing.md](docs/testing.md). Things that cost time before:

- **Prove the checker first.** Run `[AudioTest]::SelfTest(...)` before trusting any
  "sine breaks 0". An earlier checker never evaluated a single sample and reported
  0 regardless. Always look at the "checked samples" count.
- **Run each scenario in a fresh PowerShell process.** A long-lived recorder that
  leaked WASAPI clients produced extra Windows `DATA_DISCONTINUITY` flags that looked
  like a device timing bug. The harness now releases its COM objects.
- **Windows uses INTx by default** (`hdaudbus.inf` sets `MSISupported=0`). Test MSI
  with the per-instance registry override and `pnputil /restart-device`.
- **With `--mixer off` there is no hardware volume**, and Windows' scalar 1.0 on a
  microphone is **+30 dB**. That gain amplifies interpolation error past the
  checker's threshold, so record at `SetVolumeDb(id, 0.0)`.
- **Endpoint IDs change** when the device lands on a different PCI slot (after a
  reboot, or after other devices are added or removed). Find endpoints through the
  PnP tree (`DEVPKEY_Device_Parent` → `HDAUDIO\FUNC_01...\<controller>&0&<cad>`), not
  by hard-coded IDs. Filter endpoints by `State -eq 1`: stale entries of removed
  devices stay in the registry.
- **Phase changes the mixed level.** Two tones of the same frequency mixed give a
  peak anywhere between the difference and the sum of their amplitudes, so judge
  mixing by continuity (0 breaks), not by the peak.
- **Use the dump to place a fault.** It holds the device's copy of the output mix: a
  gap there happened before capture, a gap only in the recording happened after.

## Host-side gotchas

- **Shared guest memory is required.** Cloud Hypervisor passes `DMA_MAP` fds only
  for shared guest RAM (`--memory ...,shared=on`); without them the device cannot
  reach guest memory.
- **BAR0 is deliberately not mmappable** (`ServerRegion { mmap_fd: None }`), so every
  register access traps to the process. Do not "optimise" this:
  - the wall clock and INTSTS are computed when read, and stream positions
    (maintained by the ticker) are only visible through trapped reads;
  - writes trigger command processing and stream starts;
  - Cloud Hypervisor re-arms INTx only on a trapped access.
- **vfio_user 0.1.8 API:**
  - `Server::new(path, resettable, irqs, Vec<ServerRegion>)`.
  - `Server::run` serves one connection and returns, which is why `main` loops.
  - `Server::new` fails if the socket path exists, so `main` removes it first.
- **Logging uses prefix matching.** `env_logger` matches log targets by prefix, so
  `RUST_LOG=vfio_user=warn`, meant for the `vfio_user` library, also silences this
  crate (`vfio_user_hda`). Use `vfio_user=warn,vfio_user_hda=info`. An empty
  `RUST_LOG=` is treated as set and logs errors only; leave it unset to get the
  `info` default.
- **When killing processes in scripts, match on the command name, not `pkill -f`.**
  `pkill -f` patterns also match the shell running them.
