//! CoreAudio (helper) and WASAPI (in process). The device callback never waits for the network.

use tokio::sync::mpsc::{Receiver, error::TryRecvError};

struct Pcm {
    rx: Receiver<Vec<u8>>,
    bytes: std::vec::IntoIter<u8>,
    low: Option<u8>,
    previous: i32,
    current: i32,
    phase: u32,
    ended: bool,
}

impl Pcm {
    fn new(rx: Receiver<Vec<u8>>) -> Self {
        Self {
            rx,
            bytes: Vec::new().into_iter(),
            low: None,
            previous: 0,
            current: 0,
            phase: 0,
            ended: false,
        }
    }

    fn sample(&mut self) -> Result<i16, TryRecvError> {
        loop {
            for byte in &mut self.bytes {
                if let Some(low) = self.low.take() {
                    return Ok(i16::from_le_bytes([low, byte]));
                }
                self.low = Some(byte);
            }
            self.bytes = self.rx.try_recv()?.into_iter();
        }
    }

    // Carry fractional position across callbacks and pause it during network underruns.
    fn frame(&mut self, rate: u32) -> Result<i16, TryRecvError> {
        while self.phase >= rate {
            let next = match self.sample() {
                // Interpolation lags one input sample. Flush that sample at EOF.
                Err(TryRecvError::Disconnected) if !self.ended => {
                    self.ended = true;
                    0
                }
                sample => sample?,
            };
            self.previous = self.current;
            self.current = i32::from(next);
            self.phase -= rate;
        }
        let delta =
            i64::from(self.current - self.previous) * i64::from(self.phase) / i64::from(rate);
        self.phase += 24000;
        Ok((i64::from(self.previous) + delta) as i16)
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) use device::open;

#[cfg(not(target_os = "linux"))]
mod device {
    use super::*;
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{FromSample, SampleFormat, SizedSample};
    use std::io;
    use std::sync::mpsc;
    use std::time::Duration;
    use tokio::sync::{mpsc as channel, oneshot};

    type Completion = oneshot::Receiver<io::Result<()>>;

    pub(crate) fn open() -> io::Result<(channel::Sender<Vec<u8>>, Completion)> {
        let (tx, rx) = channel::channel(4);
        let (done, result) = oneshot::channel();
        // cpal::Stream is not Send. Dropping the completion receiver cancels the device thread.
        std::thread::Builder::new()
            .name("voice-playback".into())
            .spawn(move || {
                let outcome = run(Pcm::new(rx), &done);
                let _ = done.send(outcome);
            })?;
        Ok((tx, result))
    }

    fn run(pcm: Pcm, done: &oneshot::Sender<io::Result<()>>) -> io::Result<()> {
        let device = cpal::default_host()
            .default_output_device()
            .ok_or_else(|| io::Error::other("no speaker available"))?;
        let supported = device.default_output_config().map_err(io::Error::other)?;
        let config = supported.config();
        let (tx, rx) = mpsc::channel();
        let stream = match supported.sample_format() {
            SampleFormat::F32 => build::<f32>(&device, &config, pcm, tx),
            SampleFormat::F64 => build::<f64>(&device, &config, pcm, tx),
            SampleFormat::I16 => build::<i16>(&device, &config, pcm, tx),
            SampleFormat::I32 => build::<i32>(&device, &config, pcm, tx),
            SampleFormat::U16 => build::<u16>(&device, &config, pcm, tx),
            format => {
                return Err(io::Error::other(format!(
                    "unsupported speaker format {format}"
                )));
            }
        }?;
        stream.play().map_err(io::Error::other)?;
        while !done.is_closed() {
            match rx.recv_timeout(Duration::from_millis(10)) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("speaker disconnected"));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        Ok(())
    }

    fn build<T: SizedSample + FromSample<i16>>(
        device: &cpal::Device,
        config: &cpal::StreamConfig,
        mut pcm: Pcm,
        tx: mpsc::Sender<io::Result<()>>,
    ) -> io::Result<cpal::Stream> {
        let rate = config.sample_rate.0;
        let channels = usize::from(config.channels);
        let error = tx.clone();
        let mut drain_until = None;
        device
            .build_output_stream(
                config,
                move |output: &mut [T], info: &cpal::OutputCallbackInfo| {
                    output.fill(T::EQUILIBRIUM);
                    let time = info.timestamp();
                    if let Some(end) = drain_until {
                        if time.callback >= end {
                            let _ = tx.send(Ok(()));
                        }
                        return;
                    }
                    let frames = output.len() / channels;
                    for frame in output.chunks_exact_mut(channels) {
                        match pcm.frame(rate) {
                            Ok(sample) => frame.fill(T::from_sample(sample)),
                            Err(TryRecvError::Empty) => break,
                            Err(TryRecvError::Disconnected) => {
                                // The last buffer is still scheduled for playback when this callback returns.
                                drain_until = time
                                    .playback
                                    .add(Duration::from_secs_f64(frames as f64 / rate as f64));
                                break;
                            }
                        }
                    }
                },
                move |e| {
                    let _ = error.send(Err(io::Error::other(e)));
                },
                None,
            )
            .map_err(io::Error::other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_rate_flushes_the_last_sample() {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(vec![1, 0, 2, 0]).unwrap();
        drop(tx);
        let mut pcm = Pcm::new(rx);
        let output: Vec<_> = std::iter::from_fn(|| pcm.frame(24000).ok()).collect();
        assert!(output.ends_with(&[1, 2]));
    }

    #[test]
    fn split_samples_and_underrun_preserve_phase_at_48khz() {
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        let mut pcm = Pcm::new(rx);
        tx.try_send(vec![0]).unwrap();
        assert_eq!(pcm.frame(48000), Ok(0));
        assert_eq!(pcm.frame(48000), Ok(0));
        assert_eq!(pcm.frame(48000), Err(TryRecvError::Empty));
        tx.try_send(vec![1, 0, 255, 0, 0]).unwrap();
        drop(tx);
        for sample in [0, 128, 256, 0, -256, -128, 0, 0] {
            assert_eq!(pcm.frame(48000), Ok(sample));
        }
        assert_eq!(pcm.frame(48000), Err(TryRecvError::Disconnected));
    }
}
