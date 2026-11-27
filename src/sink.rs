// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Goran Draganić

//! Off-thread writers. The device lock is held while streams advance, so any
//! blocking write there stalls the audio clock: under host I/O pressure a plain
//! file write (the PCM dump, a log line) blocked for up to 660 ms and the guest
//! lost seconds of capture. Everything that touches a file therefore goes
//! through a bounded channel to its own thread and is dropped, never waited
//! for, when that thread falls behind.

use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::Arc;
use std::thread;

#[derive(Clone)]
pub struct Sink {
    tx: SyncSender<Vec<u8>>,
    dropped: Arc<AtomicU64>,
}

impl Sink {
    /// Spawns a thread writing everything sent to `out`, buffering up to
    /// `depth` messages.
    pub fn spawn(name: &str, mut out: Box<dyn Write + Send>, depth: usize) -> Sink {
        let (tx, rx) = sync_channel::<Vec<u8>>(depth);
        thread::Builder::new()
            .name(name.into())
            .spawn({
                let name = name.to_string();
                move || {
                    for buf in rx {
                        if let Err(e) = out.write_all(&buf).and_then(|()| out.flush()) {
                            // Not through `log`: the logger may be this very sink.
                            eprintln!("vfio-user-hda: {name} stopped: {e}");
                            return;
                        }
                    }
                }
            })
            .expect("spawn writer thread");
        Sink {
            tx,
            dropped: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Queues `buf`; drops (and counts) it if the writer is behind or gone.
    pub fn send(&self, buf: Vec<u8>) {
        if self.tx.try_send(buf).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// `Write` adapter for env_logger: each formatted record becomes one message.
pub struct SinkWriter(pub Sink);

impl Write for SinkWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.send(buf.to_vec());
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A writer that blocks until released, standing in for a stalled disk.
    struct Stalled(Arc<Mutex<()>>, Arc<Mutex<Vec<u8>>>);
    impl Write for Stalled {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let _gate = self.0.lock().unwrap();
            self.1.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn send_never_blocks_on_a_stalled_writer() {
        let gate = Arc::new(Mutex::new(()));
        let out = Arc::new(Mutex::new(Vec::new()));
        let held = gate.lock().unwrap();
        let sink = Sink::spawn("test", Box::new(Stalled(gate.clone(), out.clone())), 4);
        let t = std::time::Instant::now();
        for i in 0..100u8 {
            sink.send(vec![i]);
        }
        assert!(
            t.elapsed() < std::time::Duration::from_millis(100),
            "send must not wait"
        );
        assert!(
            sink.dropped() >= 90,
            "overflow is dropped, got {}",
            sink.dropped()
        );
        drop(held);
    }
}
