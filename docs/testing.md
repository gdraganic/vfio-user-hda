# Testing on a guest

Unit tests (`cargo test`) cover the device model against an in-memory guest RAM. This
page describes the end-to-end check on a real Windows guest: the guest's own
drivers, its audio engine, and real-time playback and capture through the device.

## 1. Attach the device

On the host, start the device and attach it to a running Cloud Hypervisor VM whose
memory is shared (`--memory ...,shared=on`):

```sh
RUST_LOG=vfio_user_hda=info vfio-user-hda --socket /tmp/hda.sock --dump /tmp/hda-mix.pcm
ch-remote --api-socket /path/to/api.sock add-user-device socket=/tmp/hda.sock
```

The log should show `INTx enabled` (or `MSI enabled`), two `dma_map` lines and
`controller out of reset; 1 codec(s) present`.

## 2. Check the guest sees it

Copy `tools/windows/audiotest.ps1` into the guest and run in PowerShell:

```powershell
Get-PnpDevice -PresentOnly | ? { $_.InstanceId -like 'PCI\VEN_8086&DEV_293E*' -or $_.InstanceId -like 'HDAUDIO*' }
. .\audiotest.ps1
Get-Endpoints | ? State -eq 1
```

Expected:

- a *High Definition Audio Controller* (`PCI\VEN_8086&DEV_293E`) with status `OK`;
- a *High Definition Audio Device* for each codec (`HDAUDIO\FUNC_01&VEN_1AF4&DEV_0022`
  for the default `duplex` codec);
- active *Speakers* and *Line In* endpoints.

## 3. Prove the checker, then record

`Record()` can count sample-level breaks in a recorded sine. Run the self-test first,
because it proves the detector catches skipped and repeated frames at every phase:

```powershell
[AudioTest]::SelfTest(440, 44100, 0.366)
```

Expected: `clean evals=... breaks=0`, and every injected fault `caught at N/N phases`.

Then play a tone to the device's speakers and record its *Line In*. With the default
`--input loopback`, the device feeds its own output mix to its capture streams:

```powershell
$ep  = Get-Endpoints | ? { $_.State -eq 1 -and $_.Device -eq 'High Definition Audio Device' }
$spk = ($ep | ? Flow -eq Render | Select -First 1).Id
$in  = ($ep | ? Name -eq 'Line In' | Select -First 1).Id
[void][AudioTest]::SetVolume($spk, 1.0); [void][AudioTest]::SetVolumeDb($in, 0.0)
$t = [AudioTest]::PlayTone($spk, 440, 0.366, 6000)
[AudioTest]::Record($in, $false, 5000, 440); $t.Join()
```

A healthy result looks like this:

```
44100 Hz x2 32-bit; 5.00 s captured, 0.00 s silent-flagged, 4.51 s above -26 dBFS, peak 0.366, discontinuities 1, sine breaks 0 in 215612 checked samples
```

- **Captured** time equals the recording time.
- **Peak** matches the played amplitude: 0.366 is 12000/32768.
- **Discontinuities** is 1. Windows flags the start of every capture stream.
- **Sine breaks** is 0, with a large checked-sample count.

The `--dump` file holds the output mix as 48 kHz S16LE stereo, for host-side analysis.

## Other scenarios worth covering

- **Mixing:** play two tones of the same frequency at different levels to two
  speakers of a two-codec device (`--codec duplex --codec duplex`). The recording
  should be one continuous sine with a peak between the difference and the sum of
  the two amplitudes, and 0 breaks.
- **Concurrent capture:** record two *Line In* endpoints at once with
  `[AudioTest]::RecordMany(...)`, starting the second one later. Both should be
  continuous.
- **File input:** run `--input raw:PATH:48000:2` with a known tone, and record a
  *Microphone* (`--codec micro`) at 0 dB.
- **MSI:** set the `MSISupported` registry override for the controller instance and
  restart the device (`pnputil /restart-device <instance>`). The log should switch to
  `MSI enabled`.
- **Reboot:** restart the guest. The log shows `connection closed`, then a fresh
  `out of reset`, and audio works again.

## Notes on the helper

- **Keep each scenario in its own process.** Every call releases the WASAPI objects
  it created, but Windows' audio engine is sensitive to clients that linger. Running
  each scenario in a fresh PowerShell process keeps results independent.
- **Mixer-off endpoints have no hardware volume.** Windows applies software gain,
  where scalar 1.0 can mean +30 dB. Use `SetVolumeDb(id, 0.0)` for unity gain.
