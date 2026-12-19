use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::CoreError;

/// Audio output sink abstraction so playback can target real hardware or a headless test sink.
pub trait Sink: Send + Sync {
    /// Prepares the sink for a new stream with the given sample rate and channel count.
    fn configure(&self, sample_rate: u32, channels: u16) -> Result<(), CoreError>;

    /// Writes interleaved `f32` PCM samples to the sink.
    fn write_samples(
        &self,
        samples: &[f32],
        sample_rate: u32,
        channels: u16,
    ) -> Result<(), CoreError>;

    /// Pauses audio output.
    fn pause(&self);

    /// Resumes audio output.
    fn resume(&self);

    /// Stops audio output and discards buffered audio.
    fn stop(&self);

    /// How much audio handed to the sink has not been heard yet.
    ///
    /// The player calls a track finished only when this is zero, and decodes no more than a
    /// short way ahead of it. A sink whose `write_samples` waits until the audio has played
    /// (like [`NullSink`]) never has any and keeps this default.
    fn pending(&self) -> Duration {
        Duration::ZERO
    }
}

/// Counts the audio an output has been given and the part of it the output has taken to play.
///
/// A sink with its own playback thread (the device sink) feeds this from two sides: the writer
/// calls [`Backlog::queue`] and the output callback calls [`Backlog::played`] as it takes
/// samples. A test sink can call `played` itself to act as the speaker.
#[derive(Debug, Default)]
pub struct Backlog {
    queued: AtomicU64,
    played: AtomicU64,
    samples_per_second: AtomicU64,
}

impl Backlog {
    /// Records `samples` interleaved samples handed to the output.
    pub fn queue(&self, samples: usize, sample_rate: u32, channels: u16) {
        self.samples_per_second.store(
            u64::from(sample_rate) * u64::from(channels),
            Ordering::Relaxed,
        );
        self.queued.fetch_add(samples as u64, Ordering::Relaxed);
    }

    /// Records `samples` interleaved samples the output has played.
    pub fn played(&self, samples: u64) {
        self.played.fetch_add(samples, Ordering::Relaxed);
    }

    /// The audio queued but not played yet.
    pub fn pending(&self) -> Duration {
        let rate = self.samples_per_second.load(Ordering::Relaxed);
        if rate == 0 {
            return Duration::ZERO;
        }
        let queued = self.queued.load(Ordering::Relaxed);
        let played = self.played.load(Ordering::Relaxed);
        Duration::from_secs_f64(queued.saturating_sub(played) as f64 / rate as f64)
    }
}

#[derive(Debug, Default)]
struct NullSinkState {
    paused: bool,
    stop_epoch: u64,
}

/// Silent headless audio sink for tests, CI, and `--headless` daemon mode.
///
/// Paces incoming PCM chunks at real-time speed using a condvar wait so `now-playing`
/// position advances naturally while never opening any audio device. Calling `stop`
/// or `pause` wakes any active wait immediately.
pub struct NullSink {
    state: Mutex<NullSinkState>,
    cond: Condvar,
    paced: bool,
}

impl Default for NullSink {
    fn default() -> Self {
        Self::new()
    }
}

impl NullSink {
    /// Creates a real-time paced headless sink.
    pub fn new() -> Self {
        Self {
            state: Mutex::new(NullSinkState::default()),
            cond: Condvar::new(),
            paced: true,
        }
    }

    /// Creates an unpaced headless sink that consumes samples without waiting.
    pub fn unpaced() -> Self {
        Self {
            state: Mutex::new(NullSinkState::default()),
            cond: Condvar::new(),
            paced: false,
        }
    }
}

impl Sink for NullSink {
    fn configure(&self, _sample_rate: u32, _channels: u16) -> Result<(), CoreError> {
        Ok(())
    }

    fn write_samples(
        &self,
        samples: &[f32],
        sample_rate: u32,
        channels: u16,
    ) -> Result<(), CoreError> {
        if !self.paced || samples.is_empty() || sample_rate == 0 || channels == 0 {
            return Ok(());
        }

        let frames = samples.len() / channels as usize;
        if frames == 0 {
            return Ok(());
        }

        let mut remaining = Duration::from_secs_f64(frames as f64 / sample_rate as f64);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let entry_epoch = guard.stop_epoch;

        while !remaining.is_zero() {
            if guard.stop_epoch != entry_epoch {
                return Ok(());
            }

            if guard.paused {
                guard = self.cond.wait(guard).unwrap_or_else(|e| e.into_inner());
                continue;
            }

            let started = Instant::now();
            let (next_guard, _) = self
                .cond
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
            remaining = remaining.saturating_sub(started.elapsed());
        }

        Ok(())
    }

    fn pause(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.paused = true;
        self.cond.notify_all();
    }

    fn resume(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.paused = false;
        self.cond.notify_all();
    }

    fn stop(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.paused = false;
        guard.stop_epoch = guard.stop_epoch.wrapping_add(1);
        self.cond.notify_all();
    }
}

#[cfg(feature = "device")]
mod device {
    use std::sync::mpsc::{self, Sender};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use rodio::{buffer::SamplesBuffer, OutputStream, Sink as RodioSink, Source};

    use super::{Backlog, Sink};
    use crate::CoreError;

    /// Samples the output callback takes before it reports them as played.
    const REPORT_EVERY: u64 = 1024;

    /// A buffer of samples that tells its [`Backlog`] how much of it the output has taken.
    /// Samples dropped unplayed (a cleared sink) are never reported.
    struct Counted {
        inner: SamplesBuffer<f32>,
        backlog: Arc<Backlog>,
        unreported: u64,
    }

    impl Counted {
        fn report(&mut self) {
            if self.unreported > 0 {
                self.backlog.played(self.unreported);
                self.unreported = 0;
            }
        }
    }

    impl Iterator for Counted {
        type Item = f32;

        fn next(&mut self) -> Option<f32> {
            let sample = self.inner.next();
            if sample.is_some() {
                self.unreported += 1;
                if self.unreported >= REPORT_EVERY {
                    self.report();
                }
            } else {
                self.report();
            }
            sample
        }

        fn size_hint(&self) -> (usize, Option<usize>) {
            self.inner.size_hint()
        }
    }

    impl Source for Counted {
        fn current_frame_len(&self) -> Option<usize> {
            self.inner.current_frame_len()
        }

        fn channels(&self) -> u16 {
            self.inner.channels()
        }

        fn sample_rate(&self) -> u32 {
            self.inner.sample_rate()
        }

        fn total_duration(&self) -> Option<Duration> {
            self.inner.total_duration()
        }
    }

    enum DeviceCmd {
        Configure(mpsc::Sender<Result<(), String>>),
        Samples {
            samples: Vec<f32>,
            sample_rate: u32,
            channels: u16,
            backlog: Arc<Backlog>,
        },
        Pause,
        Resume,
        Stop,
        Shutdown,
    }

    /// Audio output sink backed by `rodio`.
    ///
    /// Lazily opens the default audio output device on a dedicated thread when
    /// playback starts. Only compiled when the `device` Cargo feature is enabled.
    pub struct DeviceSink {
        tx: Sender<DeviceCmd>,
        thread: Option<JoinHandle<()>>,
        /// Replaced whenever the queue is discarded, so unplayed audio never counts again.
        backlog: Mutex<Arc<Backlog>>,
    }

    impl DeviceSink {
        /// Creates a new [`DeviceSink`] without opening the audio device until configured.
        pub fn new() -> Self {
            let (tx, rx) = mpsc::channel::<DeviceCmd>();
            let handle = thread::Builder::new()
                .name("riff-device-sink".to_string())
                .spawn(move || {
                    let mut stream_holder: Option<(OutputStream, RodioSink)> = None;

                    while let Ok(cmd) = rx.recv() {
                        match cmd {
                            DeviceCmd::Configure(reply) => {
                                if stream_holder.is_none() {
                                    match OutputStream::try_default() {
                                        Ok((stream, handle)) => match RodioSink::try_new(&handle) {
                                            Ok(sink) => {
                                                stream_holder = Some((stream, sink));
                                                let _ = reply.send(Ok(()));
                                            }
                                            Err(err) => {
                                                let _ = reply.send(Err(err.to_string()));
                                            }
                                        },
                                        Err(err) => {
                                            let _ = reply.send(Err(err.to_string()));
                                        }
                                    }
                                } else {
                                    if let Some((_, ref sink)) = stream_holder {
                                        sink.clear();
                                        sink.play();
                                    }
                                    let _ = reply.send(Ok(()));
                                }
                            }
                            DeviceCmd::Samples {
                                samples,
                                sample_rate,
                                channels,
                                backlog,
                            } => {
                                // The player decodes no further ahead than `Sink::pending` lets it,
                                // so the queue stays short without a wait here.
                                if let Some((_, ref sink)) = stream_holder {
                                    sink.append(Counted {
                                        inner: SamplesBuffer::new(channels, sample_rate, samples),
                                        backlog,
                                        unreported: 0,
                                    });
                                    sink.play();
                                }
                            }
                            DeviceCmd::Pause => {
                                if let Some((_, ref sink)) = stream_holder {
                                    sink.pause();
                                }
                            }
                            DeviceCmd::Resume => {
                                if let Some((_, ref sink)) = stream_holder {
                                    sink.play();
                                }
                            }
                            DeviceCmd::Stop => {
                                if let Some((_, ref sink)) = stream_holder {
                                    sink.clear();
                                }
                            }
                            DeviceCmd::Shutdown => break,
                        }
                    }
                })
                .expect("failed to spawn device sink thread");

            Self {
                tx,
                thread: Some(handle),
                backlog: Mutex::default(),
            }
        }
    }

    impl Default for DeviceSink {
        fn default() -> Self {
            Self::new()
        }
    }

    impl Sink for DeviceSink {
        fn configure(&self, _sample_rate: u32, _channels: u16) -> Result<(), CoreError> {
            self.discard_backlog();
            let (reply_tx, reply_rx) = mpsc::channel();
            self.tx
                .send(DeviceCmd::Configure(reply_tx))
                .map_err(|_| CoreError::Sink("device sink thread exited".to_string()))?;
            reply_rx
                .recv()
                .map_err(|_| CoreError::Sink("device sink thread exited".to_string()))?
                .map_err(CoreError::Sink)
        }

        fn write_samples(
            &self,
            samples: &[f32],
            sample_rate: u32,
            channels: u16,
        ) -> Result<(), CoreError> {
            let backlog = Arc::clone(&self.backlog.lock().unwrap_or_else(|e| e.into_inner()));
            backlog.queue(samples.len(), sample_rate, channels);
            self.tx
                .send(DeviceCmd::Samples {
                    samples: samples.to_vec(),
                    sample_rate,
                    channels,
                    backlog,
                })
                .map_err(|_| CoreError::Sink("device sink thread exited".to_string()))
        }

        fn pause(&self) {
            let _ = self.tx.send(DeviceCmd::Pause);
        }

        fn resume(&self) {
            let _ = self.tx.send(DeviceCmd::Resume);
        }

        fn stop(&self) {
            self.discard_backlog();
            let _ = self.tx.send(DeviceCmd::Stop);
        }

        fn pending(&self) -> Duration {
            self.backlog
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pending()
        }
    }

    impl DeviceSink {
        fn discard_backlog(&self) {
            *self.backlog.lock().unwrap_or_else(|e| e.into_inner()) = Arc::default();
        }
    }

    impl Drop for DeviceSink {
        fn drop(&mut self) {
            let _ = self.tx.send(DeviceCmd::Shutdown);
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(feature = "device")]
pub use device::DeviceSink;
