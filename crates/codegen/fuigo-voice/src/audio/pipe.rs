//! PCM-over-pipe code shared by the subprocess capture backends (Linux system recorder, macOS `__mic-capture` helper).
//! This module holds the capture child's stop handle, a reader loop that forwards the child's stdout to the async STT sender, and a stderr drain.

use std::io::Read;
use std::process::Child;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};

use tokio::sync::mpsc as async_mpsc;

/// Stop handle for a capture child process (recorder or self-exec helper) and its PCM reader thread.
pub struct ChildCaptureHandle {
    /// `Some` until `stop()` or `Drop` consumes it (kill and reap).
    child: Option<Child>,
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    shed: Arc<AtomicUsize>,
}

impl ChildCaptureHandle {
    pub(super) fn new(
        child: Child,
        stop: Arc<AtomicBool>,
        reader: JoinHandle<()>,
        shed: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            child: Some(child),
            stop,
            reader: Some(reader),
            shed,
        }
    }

    /// PCM chunks dropped because the consumer was behind.
    pub fn shed_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.shed)
    }

    /// Stop capture: kill the child, reap it, and join the reader thread so the input device is released before returning.
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for ChildCaptureHandle {
    fn drop(&mut self) {
        // Always kill the child so the mic is released even when `stop()` was never called (e.g. the STT session ended on its own).
        // Killing closes the child's stdout, so the reader thread's blocking `read` returns 0 and it exits
        // `Drop` must never block (it may run on an async executor), so the reap happens on a detached thread
        // Without it, a teardown that comes through `Drop` would leave a zombie until the pager exits
        self.stop.store(true, Ordering::Release);
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            // `Builder::spawn` so spawn failure under thread exhaustion degrades to a kill without a reap instead of a panicking `Drop`
            let _ = thread::Builder::new()
                .name("voice-capture-reap".into())
                .spawn(move || {
                    let _ = child.wait();
                });
        }
    }
}

/// PCM read size from the child's stdout (bytes), ~64 ms at 16 kHz mono PCM16.
/// Small enough to stream responsively, large enough to avoid syscall churn on the reader thread.
pub(super) const READ_CHUNK: usize = 2048;

/// Forward raw PCM from the child's stdout to the async STT sender until the child stops (EOF on kill), the consumer goes away, or `stop` is set.
/// Generic over the reader for tests; production passes the child's stdout.
pub(super) fn forward_pcm(
    mut stdout: impl Read,
    pcm_tx: async_mpsc::Sender<Vec<u8>>,
    stop: Arc<AtomicBool>,
    device: &'static str,
    shed: Arc<AtomicUsize>,
) {
    let mut buf = vec![0u8; READ_CHUNK];
    // A pipe read can end mid-sample; the odd byte waits for the next read, so every chunk holds whole 16-bit
    // samples and a shed chunk never shifts the samples after it by one byte
    let mut carry: Option<u8> = None;
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        match stdout.read(&mut buf) {
            // EOF: the child closed stdout (killed by teardown or exited).
            Ok(0) => break,
            Ok(n) => {
                // Never park this thread on the channel: `stop()` joins it
                // A send that waits on a stalled STT consumer would turn teardown into a hang. Shed load instead.
                // (`read` itself is unblocked by the kill-on-stop path: killing the child closes stdout, so a waiting `read` returns 0.)
                let mut chunk = Vec::with_capacity(n + 1);
                chunk.extend(carry.take());
                chunk.extend_from_slice(&buf[..n]);
                if chunk.len() % 2 == 1 {
                    carry = chunk.pop();
                }
                if chunk.is_empty() {
                    continue;
                }
                match pcm_tx.try_send(chunk) {
                    Ok(()) => {}
                    Err(async_mpsc::error::TrySendError::Full(_)) => {
                        shed.fetch_add(1, Ordering::Relaxed);
                    }
                    // Consumer is gone: the session ended; stop capturing.
                    Err(async_mpsc::error::TrySendError::Closed(_)) => break,
                }
            }
            Err(e) => {
                tracing::warn!(device, error = %e, "voice capture read error");
                break;
            }
        }
    }
    let dropped = shed.load(Ordering::Relaxed);
    if dropped > 0 {
        tracing::warn!(
            device,
            dropped,
            "voice capture dropped PCM chunks (slow consumer)"
        );
    }
}

/// Drain the child's stderr to EOF on a detached thread so a chatty child can't fill the pipe buffer and block its own writes.
/// The hot path never reads stderr; non-empty output is logged at debug.
/// The thread ends on its own when the child exits, so it is not joined.
pub(super) fn drain_stderr(child: &mut Child, device: &'static str) {
    let Some(mut stderr) = child.stderr.take() else {
        return;
    };
    thread::spawn(move || {
        let mut buf = String::new();
        if stderr.read_to_string(&mut buf).is_ok() {
            let msg = buf.trim();
            if !msg.is_empty() {
                tracing::debug!(device, stderr = msg, "voice capture child stderr");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forward_pcm_sheds_when_consumer_is_behind() {
        // Two reads into a capacity-1 channel: first forwarded, second shed.
        let pcm = vec![7u8; 2 * READ_CHUNK];
        let (tx, mut rx) = async_mpsc::channel::<Vec<u8>>(1);
        let shed = Arc::new(AtomicUsize::new(0));
        forward_pcm(
            std::io::Cursor::new(pcm),
            tx,
            Arc::new(AtomicBool::new(false)),
            "test",
            Arc::clone(&shed),
        );
        assert_eq!(shed.load(Ordering::Relaxed), 1);
        assert_eq!(rx.try_recv().expect("first chunk").len(), READ_CHUNK);
        assert!(rx.try_recv().is_err(), "second chunk shed (channel full)");
    }

    /// Odd-length reads are forwarded as whole samples, so shedding a chunk keeps the rest aligned.
    #[test]
    fn forward_pcm_forwards_whole_samples_from_odd_reads() {
        struct Odd(std::vec::IntoIter<Vec<u8>>);
        impl Read for Odd {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                let Some(next) = self.0.next() else {
                    return Ok(0);
                };
                out[..next.len()].copy_from_slice(&next);
                Ok(next.len())
            }
        }
        let reads = vec![vec![1, 2, 3], vec![4], vec![5, 6, 7], vec![8, 9]];
        let (tx, mut rx) = async_mpsc::channel::<Vec<u8>>(8);
        forward_pcm(
            Odd(reads.into_iter()),
            tx,
            Arc::new(AtomicBool::new(false)),
            "test",
            Arc::default(),
        );
        let mut chunks = Vec::new();
        while let Ok(chunk) = rx.try_recv() {
            assert_eq!(chunk.len() % 2, 0, "{chunk:?}");
            chunks.push(chunk);
        }
        assert_eq!(chunks.concat(), [1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn forward_pcm_stops_when_consumer_closes() {
        let (tx, rx) = async_mpsc::channel::<Vec<u8>>(1);
        drop(rx);
        // Endless reader: must exit via the Closed arm, not spin forever.
        forward_pcm(
            std::io::repeat(0),
            tx,
            Arc::new(AtomicBool::new(false)),
            "test",
            Arc::default(),
        );
    }
}
