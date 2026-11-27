# SPDX-License-Identifier: Apache-2.0
# Copyright 2026 Goran Draganić
#
# Windows guest test helper for vfio-user-hda (see docs/testing.md). Dot-source it:
#
#   . .\audiotest.ps1
#   Get-Endpoints                                   # active/inactive endpoints and their IDs
#   [AudioTest]::SelfTest(440, 44100, 0.366)        # proves the continuity checker works
#   $t = [AudioTest]::PlayTone($speakerId, 440, 0.366, 6000)
#   [AudioTest]::Record($lineInId, $false, 5000, 440); $t.Join()
#
# Record() prints the captured duration, level, Windows' discontinuity flags and,
# for a known sine, the number of sample-level breaks found by SineCheck.
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;

[ComImport, Guid("BCDE0395-E52F-467C-8E3D-C4579291692E")] class MMDeviceEnumeratorCom {}

[ComImport, Guid("A95664D2-9614-4F35-A746-DE8DB63617E6"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IMMDeviceEnumerator {
    int EnumAudioEndpoints(int dataFlow, int stateMask, out IntPtr devices);
    int GetDefaultAudioEndpoint(int dataFlow, int role, out IMMDevice device);
    int GetDevice([MarshalAs(UnmanagedType.LPWStr)] string id, out IMMDevice device);
}

[ComImport, Guid("D666063F-1587-4E43-81F1-B948E807363F"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IMMDevice {
    int Activate(ref Guid iid, int clsCtx, IntPtr activationParams, [MarshalAs(UnmanagedType.IUnknown)] out object iface);
}

[ComImport, Guid("1CB9AD4C-DBFA-4c32-B178-C2F568A703B2"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IAudioClient {
    int Initialize(int shareMode, int streamFlags, long bufferDuration, long periodicity, IntPtr format, IntPtr sessionGuid);
    int GetBufferSize(out uint frames);
    int GetStreamLatency(out long latency);
    int GetCurrentPadding(out uint padding);
    int IsFormatSupported(int shareMode, IntPtr format, out IntPtr closest);
    int GetMixFormat(out IntPtr format);
    int GetDevicePeriod(out long defaultPeriod, out long minPeriod);
    int Start();
    int Stop();
    int Reset();
    int SetEventHandle(IntPtr handle);
    int GetService(ref Guid iid, [MarshalAs(UnmanagedType.IUnknown)] out object service);
}

[ComImport, Guid("C8ADBD64-E71E-48a0-A4DE-185C395CD317"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IAudioCaptureClient {
    int GetBuffer(out IntPtr data, out uint frames, out uint flags, out ulong devicePosition, out ulong qpcPosition);
    int ReleaseBuffer(uint frames);
    int GetNextPacketSize(out uint frames);
}

[ComImport, Guid("5CDF2C82-841E-4546-9722-0CF74078229A"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IAudioEndpointVolume {
    int RegisterControlChangeNotify(IntPtr notify);
    int UnregisterControlChangeNotify(IntPtr notify);
    int GetChannelCount(out uint count);
    int SetMasterVolumeLevel(float levelDb, IntPtr context);
    int SetMasterVolumeLevelScalar(float level, IntPtr context);
    int GetMasterVolumeLevel(out float levelDb);
    int GetMasterVolumeLevelScalar(out float level);
}

[ComImport, Guid("F294ACFC-3146-4483-A7BF-ADDCA7C260E2"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IAudioRenderClient {
    int GetBuffer(uint frames, out IntPtr data);
    int ReleaseBuffer(uint frames, uint flags);
}

// Sample-level continuity check for a captured sine of known frequency. Two
// exact sine predictors, x[n] = 2cos(mw)x[n-m] - x[n-2m] for m = 1 and m = L
// (about 1/8 period): a jump that cancels the one-sample error near a peak
// still breaks the lag-L prediction over many samples. Warm-up survives zero
// crossings and restarts only after 5 ms of real silence; Evals counts checked
// samples and Breaks counts break EVENTS (runs of failing samples).
// Resolution (simulated over every phase): any skip >= 2 frames and any repeat
// at amplitude >= 0.24, >= 5 frames at 0.18; no false positives on a clean sine.
public class SineCheck {
    readonly double k1, kL; readonly int L; readonly long warmup, quietLimit;
    readonly double[] h; long since, quiet; bool prev;
    public long Evals, Breaks;
    public SineCheck(double hz, int rate) {
        double w = 2 * Math.PI * hz / rate;
        L = Math.Max(1, (int)Math.Round(rate / (hz * 8)));
        k1 = 2 * Math.Cos(w); kL = 2 * Math.Cos(L * w);
        h = new double[2 * L + 1];
        warmup = rate / 20; quietLimit = rate / 200;
    }
    public void Reset() { since = 0; quiet = 0; prev = false; Array.Clear(h, 0, h.Length); }
    public void Feed(double x) {
        if (Math.Abs(x) < 0.02) { if (++quiet > quietLimit) since = 0; } else quiet = 0;
        bool bad = false;
        if (since > warmup && quiet <= quietLimit) {
            Evals++;
            double e1 = Math.Abs(k1 * h[0] - h[1] - x), eL = Math.Abs(kL * h[L - 1] - h[2 * L - 1] - x);
            bad = e1 > 0.02 || eL > 0.02;
            if (bad && !prev) Breaks++;
        }
        prev = bad; since++;
        Array.Copy(h, 0, h, 1, h.Length - 1); h[0] = x;
    }
}

public static class AudioTest {
    // Proves SineCheck detects what it must, with the same code Record uses:
    // a clean sine has zero breaks, and a 2- and 137-frame skip and a 10- and
    // 480-frame repeat are each caught at EVERY phase of one period.
    public static string SelfTest(double hz, int rate, double amp) {
        Func<int, int, long[]> run = (at, jump) => {
            var c = new SineCheck(hz, rate);
            long n = 0;
            for (int i = 0; i < rate * 6 / 5; i++, n++) {
                if (i == at) n += jump;
                c.Feed(amp * Math.Sin(2 * Math.PI * hz * n / rate));
            }
            return new long[] { c.Evals, c.Breaks };
        };
        var clean = run(-1, 0);
        var sb = new System.Text.StringBuilder();
        sb.AppendFormat("self-test {0} Hz @ {1} Hz amp {2}: clean evals={3} breaks={4};", hz, rate, amp, clean[0], clean[1]);
        foreach (int jump in new[] { 2, 137, -10, -480 }) {
            int period = (int)(rate / hz) + 1, caught = 0;
            for (int p = 0; p < period; p++) if (run(rate / 2 + p, jump)[1] > 0) caught++;
            sb.AppendFormat(" {0} {1}: caught at {2}/{3} phases;", jump > 0 ? "skip" : "repeat", Math.Abs(jump), caught, period);
        }
        return sb.ToString();
    }

    // Records several capture endpoints at once; capture i starts after
    // delays[i] ms and records millis[i] ms. Returns one summary per endpoint.
    public static string[] RecordMany(string[] ids, int[] delays, int[] millis, double hz) {
        var results = new string[ids.Length];
        var threads = new System.Threading.Thread[ids.Length];
        for (int i = 0; i < ids.Length; i++) {
            int k = i;
            threads[k] = new System.Threading.Thread(() => {
                System.Threading.Thread.Sleep(delays[k]);
                try { results[k] = Record(ids[k], false, millis[k], hz); }
                catch (Exception e) { results[k] = "failed: " + e.Message; }
            });
            threads[k].Start();
        }
        foreach (var t in threads) t.Join();
        return results;
    }

    // Plays a sine to one render endpoint (shared mode, float mix format) on a
    // background thread; returns the thread so the caller can Join it.
    public static System.Threading.Thread PlayTone(string id, double hz, float amp, int millis) {
        var t = new System.Threading.Thread(() => {
            var client = Activate<IAudioClient>(id, "1CB9AD4C-DBFA-4c32-B178-C2F568A703B2");
            IntPtr fmt;
            Marshal.ThrowExceptionForHR(client.GetMixFormat(out fmt));
            int channels = Marshal.ReadInt16(fmt, 2), rate = Marshal.ReadInt32(fmt, 4);
            Marshal.ThrowExceptionForHR(client.Initialize(0, 0, 1000000, 0, fmt, IntPtr.Zero)); // 100 ms
            uint size; client.GetBufferSize(out size);
            var iid = new Guid("F294ACFC-3146-4483-A7BF-ADDCA7C260E2");
            object o;
            Marshal.ThrowExceptionForHR(client.GetService(ref iid, out o));
            var render = (IAudioRenderClient)o;
            long n = 0, total = (long)rate * millis / 1000;
            bool started = false;
            while (n < total) {
                uint pad; client.GetCurrentPadding(out pad);
                uint free = size - pad;
                if (free > 0) {
                    IntPtr data;
                    Marshal.ThrowExceptionForHR(render.GetBuffer(free, out data));
                    float[] buf = new float[free * channels];
                    for (int i = 0; i < free; i++, n++) {
                        float v = n < total ? (float)(amp * Math.Sin(2 * Math.PI * hz * n / rate)) : 0f;
                        for (int c = 0; c < channels; c++) buf[i * channels + c] = v;
                    }
                    Marshal.Copy(buf, 0, data, buf.Length);
                    render.ReleaseBuffer(free, 0);
                }
                if (!started) { client.Start(); started = true; }
                System.Threading.Thread.Sleep(5);
            }
            System.Threading.Thread.Sleep(150);
            client.Stop();
            client.Reset();
            Marshal.ReleaseComObject(render);
            Marshal.ReleaseComObject(client);
            Marshal.FreeCoTaskMem(fmt);
        });
        t.Start();
        return t;
    }

    static IMMDevice Device(string id) {
        var en = (IMMDeviceEnumerator)new MMDeviceEnumeratorCom();
        IMMDevice dev;
        Marshal.ThrowExceptionForHR(en.GetDevice(id, out dev));
        Marshal.ReleaseComObject(en);
        return dev;
    }

    static T Activate<T>(string id, string iid) {
        var g = new Guid(iid);
        object o;
        var dev = Device(id);
        Marshal.ThrowExceptionForHR(dev.Activate(ref g, 23, IntPtr.Zero, out o));
        Marshal.ReleaseComObject(dev);
        return (T)o;
    }

    public static string SetVolumeDb(string id, float db) {
        var v = Activate<IAudioEndpointVolume>(id, "5CDF2C82-841E-4546-9722-0CF74078229A");
        Marshal.ThrowExceptionForHR(v.SetMasterVolumeLevel(db, IntPtr.Zero));
        float got; v.GetMasterVolumeLevel(out got);
        Marshal.ReleaseComObject(v);
        return String.Format("volume {0:F1} dB", got);
    }

    public static string SetVolume(string id, float scalar) {
        var v = Activate<IAudioEndpointVolume>(id, "5CDF2C82-841E-4546-9722-0CF74078229A");
        Marshal.ThrowExceptionForHR(v.SetMasterVolumeLevelScalar(scalar, IntPtr.Zero));
        float db, s;
        v.GetMasterVolumeLevel(out db);
        v.GetMasterVolumeLevelScalar(out s);
        Marshal.ReleaseComObject(v);
        return String.Format("volume {0:F2} = {1:F1} dB", s, db);
    }

    // Records `millis` ms from an endpoint (a capture endpoint, or a render
    // endpoint with loopback=true) and summarises level and continuity.
    public static string Record(string id, bool loopback, int millis) { return Record(id, loopback, millis, 0); }

    // With hz > 0, also counts real breaks in a captured sine of that frequency
    // (sample-level predictor on channel 0, after the first 50 ms of signal).
    public static string Record(string id, bool loopback, int millis, double hz) {
        var client = Activate<IAudioClient>(id, "1CB9AD4C-DBFA-4c32-B178-C2F568A703B2");
        IntPtr fmt;
        Marshal.ThrowExceptionForHR(client.GetMixFormat(out fmt));
        int channels = Marshal.ReadInt16(fmt, 2), rate = Marshal.ReadInt32(fmt, 4), bits = Marshal.ReadInt16(fmt, 14);
        Marshal.ThrowExceptionForHR(client.Initialize(0, loopback ? 0x00020000 : 0, 2000000, 0, fmt, IntPtr.Zero));
        var iidCap = new Guid("C8ADBD64-E71E-48a0-A4DE-185C395CD317");
        object o;
        Marshal.ThrowExceptionForHR(client.GetService(ref iidCap, out o));
        var cap = (IAudioCaptureClient)o;
        Marshal.ThrowExceptionForHR(client.Start());
        long frames = 0, silent = 0, loud = 0, discont = 0; double peak = 0;
        var check = new SineCheck(hz > 0 ? hz : 1, rate);
        var sw = System.Diagnostics.Stopwatch.StartNew();
        while (sw.ElapsedMilliseconds < millis) {
            System.Threading.Thread.Sleep(10);
            uint next;
            while (cap.GetNextPacketSize(out next) == 0 && next > 0) {
                IntPtr data; uint n, flags; ulong p1, p2;
                Marshal.ThrowExceptionForHR(cap.GetBuffer(out data, out n, out flags, out p1, out p2));
                if ((flags & 1) != 0) discont++;
                if ((flags & 2) != 0) silent += n;
                else if (bits == 32) {
                    float[] buf = new float[n * channels];
                    Marshal.Copy(data, buf, 0, buf.Length);
                    for (int i = 0; i < buf.Length; i += channels) {
                        double a = Math.Abs(buf[i]);
                        if (a > peak) peak = a;
                        if (a > 0.05) loud++;
                        if (hz > 0) check.Feed(buf[i]);
                    }
                } else { check.Reset(); }
                frames += n;
                cap.ReleaseBuffer(n);
            }
        }
        client.Stop();
        client.Reset();
        Marshal.ReleaseComObject(cap);
        Marshal.ReleaseComObject(client);
        Marshal.FreeCoTaskMem(fmt);
        return String.Format("{0} Hz x{1} {2}-bit; {3:F2} s captured, {4:F2} s silent-flagged, {5:F2} s above -26 dBFS, peak {6:F3}, discontinuities {7}{8}",
            rate, channels, bits, frames / (double)rate, silent / (double)rate, loud / (double)rate, peak, discont,
            hz > 0 ? String.Format(", sine breaks {0} in {1} checked samples", check.Breaks, check.Evals) : "");
    }
}
"@

function Get-Endpoints {
    foreach ($flow in @(@{ Key = 'Render'; Prefix = '{0.0.0.00000000}.' }, @{ Key = 'Capture'; Prefix = '{0.0.1.00000000}.' })) {
        Get-ChildItem "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\$($flow.Key)" | ForEach-Object {
            $p = Get-ItemProperty "$($_.PSPath)\Properties" -ErrorAction SilentlyContinue
            [pscustomobject]@{
                Flow   = $flow.Key
                State  = (Get-ItemProperty $_.PSPath).DeviceState   # 1 = active
                Name   = $p.'{a45c254e-df1c-4efd-8020-67d146a850e0},2'
                Device = $p.'{b3f8fa53-0004-438e-9003-51a46e139bfc},6'
                Id     = $flow.Prefix + $_.PSChildName
            }
        }
    }
}

function New-Tone([string]$Path, [int]$Seconds, [int]$Hz = 440, [int]$Amp = 12000) {
    $rate = 48000; $n = $rate * $Seconds
    $ms = New-Object IO.MemoryStream; $w = New-Object IO.BinaryWriter($ms)
    $w.Write([Text.Encoding]::ASCII.GetBytes("RIFF")); $w.Write([int](36 + $n * 4)); $w.Write([Text.Encoding]::ASCII.GetBytes("WAVEfmt "))
    $w.Write([int]16); $w.Write([int16]1); $w.Write([int16]2); $w.Write([int]$rate); $w.Write([int]($rate * 4)); $w.Write([int16]4); $w.Write([int16]16)
    $w.Write([Text.Encoding]::ASCII.GetBytes("data")); $w.Write([int]($n * 4))
    for ($i = 0; $i -lt $n; $i++) { $v = [int16]($Amp * [Math]::Sin(2 * [Math]::PI * $Hz * $i / $rate)); $w.Write($v); $w.Write($v) }
    $w.Flush(); [IO.File]::WriteAllBytes($Path, $ms.ToArray())
}
