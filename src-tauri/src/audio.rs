use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, SampleFormat, StreamConfig, SupportedBufferSize};
use hound::{SampleFormat as WavSampleFormat, WavSpec, WavWriter};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const TARGET_SAMPLE_RATE: u32 = 16_000;

/// Normalized f32 RMS threshold (0.0..=1.0) above which audio counts as speech.
pub const SPEECH_RMS_THRESHOLD: f32 = 0.010;
/// Cancel cleanly if no speech is detected within this many milliseconds of starting.
pub const NO_SPEECH_TIMEOUT_MS: u64 = 4_000;
/// Minimum accumulated speech above threshold before arming trailing-silence auto-stop.
pub const MIN_SPEECH_MS: u64 = 120;
/// Continuous silence after speech before automatically stopping and transcribing.
pub const TRAILING_SILENCE_MS: u64 = 1_400;
/// Hard cap on recording duration so a noisy room never records indefinitely.
pub const MAX_RECORDING_MS: u64 = 20_000;

fn resample_mono_i16(samples: &[i16], src_rate: u32, dst_rate: u32) -> Vec<i16> {
    if src_rate == dst_rate || samples.len() < 2 {
        return samples.to_vec();
    }

    let ratio = src_rate as f64 / dst_rate as f64;
    let out_len = ((samples.len() as f64) / ratio).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);

    for i in 0..out_len {
        let src_pos = i as f64 * ratio;
        let idx = (src_pos.floor() as usize).min(samples.len() - 1);
        let next_idx = (idx + 1).min(samples.len() - 1);
        let frac = src_pos - idx as f64;
        let interpolated =
            samples[idx] as f64 * (1.0 - frac) + samples[next_idx] as f64 * frac;
        out.push(interpolated.round().clamp(i16::MIN as f64, i16::MAX as f64) as i16);
    }

    out
}

#[derive(Clone)]
pub struct RecordingMonitor {
    stop_flag: Arc<AtomicBool>,
    latest_rms_bits: Arc<AtomicU32>,
}

impl RecordingMonitor {
    pub fn is_stopped(&self) -> bool {
        self.stop_flag.load(Ordering::Relaxed)
    }

    /// Returns the peak normalized RMS observed since the previous poll and resets it to 0.0.
    pub fn take_peak_rms(&self) -> f32 {
        f32::from_bits(self.latest_rms_bits.swap(0, Ordering::Relaxed))
    }
}

pub struct RecordingHandle {
    stop_flag: Arc<AtomicBool>,
    discard_flag: Arc<AtomicBool>,
    latest_rms_bits: Arc<AtomicU32>,
    join_handle: Option<JoinHandle<Result<Option<PathBuf>, String>>>,
}

impl RecordingHandle {
    pub fn monitor(&self) -> RecordingMonitor {
        RecordingMonitor {
            stop_flag: Arc::clone(&self.stop_flag),
            latest_rms_bits: Arc::clone(&self.latest_rms_bits),
        }
    }

    /// Stops recording, ensures the `cpal` input stream is fully dropped, and writes a 16 kHz WAV.
    pub fn stop(mut self) -> Result<PathBuf, String> {
        self.stop_flag.store(true, Ordering::Relaxed);
        match self.join_handle.take() {
            Some(handle) => match handle
                .join()
                .map_err(|_| "Recording thread panicked".to_string())??
            {
                Some(path) => Ok(path),
                None => Err("Recording was discarded".to_string()),
            },
            None => Err("Recording already stopped".to_string()),
        }
    }

    /// Stops recording, ensures the `cpal` input stream is fully dropped, and discards audio without writing a WAV.
    pub fn stop_and_discard(mut self) {
        self.discard_flag.store(true, Ordering::Relaxed);
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

pub fn start_recording() -> Result<RecordingHandle, String> {
    let stop_flag = Arc::new(AtomicBool::new(false));
    let discard_flag = Arc::new(AtomicBool::new(false));
    let latest_rms_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));

    let thread_stop = Arc::clone(&stop_flag);
    let thread_discard = Arc::clone(&discard_flag);
    let callback_rms = Arc::clone(&latest_rms_bits);
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

    let join_handle = thread::spawn(move || -> Result<Option<PathBuf>, String> {
        let host = cpal::default_host();
        let device = match host.default_input_device() {
            Some(dev) => dev,
            None => {
                let err = "No default input microphone found".to_string();
                let _ = ready_tx.send(Err(err.clone()));
                return Err(err);
            }
        };

        let supported_config = match device.default_input_config() {
            Ok(cfg) => cfg,
            Err(e) => {
                let err = format!("Failed to get default input config: {e}");
                let _ = ready_tx.send(Err(err.clone()));
                return Err(err);
            }
        };

        let sample_format = supported_config.sample_format();
        let buffer_size = match supported_config.buffer_size() {
            SupportedBufferSize::Range { min, max } => {
                // Request ~50ms buffer to avoid WASAPI startup discontinuity clipping.
                let desired = (supported_config.sample_rate() / 20).clamp(*min, *max);
                BufferSize::Fixed(desired)
            }
            SupportedBufferSize::Unknown => BufferSize::Default,
        };
        let mut config: StreamConfig = supported_config.into();
        config.buffer_size = buffer_size;
        let channels = config.channels as usize;
        let sample_rate = config.sample_rate;

        let samples: Arc<Mutex<Vec<i16>>> =
            Arc::new(Mutex::new(Vec::with_capacity(sample_rate as usize * 10)));
        let samples_writer = Arc::clone(&samples);

        let underrun_count = AtomicUsize::new(0);
        let err_fn = move |err| {
            let msg = format!("{err}");
            if msg.to_ascii_lowercase().contains("underrun")
                && underrun_count.fetch_add(1, Ordering::Relaxed) == 0
            {
                return;
            }
            eprintln!("Audio input stream error: {msg}");
        };

        let stream_result = match sample_format {
            SampleFormat::F32 => device.build_input_stream(
                config,
                move |data: &[f32], _| {
                    let mut sum_sq = 0.0f32;
                    let mut count = 0usize;
                    if let Ok(mut buf) = samples_writer.lock() {
                        for frame in data.chunks(channels.max(1)) {
                            let sum: f32 = frame.iter().copied().sum();
                            let mono = (sum / frame.len() as f32).clamp(-1.0, 1.0);
                            sum_sq += mono * mono;
                            count += 1;
                            buf.push((mono * i16::MAX as f32) as i16);
                        }
                    }
                    if count > 0 {
                        let rms = (sum_sq / count as f32).sqrt();
                        callback_rms.fetch_max(rms.to_bits(), Ordering::Relaxed);
                    }
                },
                err_fn,
                None,
            ),
            SampleFormat::I16 => device.build_input_stream(
                config,
                move |data: &[i16], _| {
                    let mut sum_sq = 0.0f32;
                    let mut count = 0usize;
                    if let Ok(mut buf) = samples_writer.lock() {
                        for frame in data.chunks(channels.max(1)) {
                            let sum: i32 = frame.iter().map(|&s| s as i32).sum();
                            let mono_i16 = (sum / frame.len() as i32) as i16;
                            let norm = (mono_i16 as f32) / 32768.0;
                            sum_sq += norm * norm;
                            count += 1;
                            buf.push(mono_i16);
                        }
                    }
                    if count > 0 {
                        let rms = (sum_sq / count as f32).sqrt();
                        callback_rms.fetch_max(rms.to_bits(), Ordering::Relaxed);
                    }
                },
                err_fn,
                None,
            ),
            SampleFormat::U16 => device.build_input_stream(
                config,
                move |data: &[u16], _| {
                    let mut sum_sq = 0.0f32;
                    let mut count = 0usize;
                    if let Ok(mut buf) = samples_writer.lock() {
                        for frame in data.chunks(channels.max(1)) {
                            let sum: i32 = frame.iter().map(|&s| s as i32 - 32768).sum();
                            let mono_i16 = (sum / frame.len() as i32) as i16;
                            let norm = (mono_i16 as f32) / 32768.0;
                            sum_sq += norm * norm;
                            count += 1;
                            buf.push(mono_i16);
                        }
                    }
                    if count > 0 {
                        let rms = (sum_sq / count as f32).sqrt();
                        callback_rms.fetch_max(rms.to_bits(), Ordering::Relaxed);
                    }
                },
                err_fn,
                None,
            ),
            SampleFormat::I32 => device.build_input_stream(
                config,
                move |data: &[i32], _| {
                    let mut sum_sq = 0.0f32;
                    let mut count = 0usize;
                    if let Ok(mut buf) = samples_writer.lock() {
                        for frame in data.chunks(channels.max(1)) {
                            let sum: i64 = frame.iter().map(|&s| (s >> 16) as i64).sum();
                            let mono_i16 = (sum / frame.len() as i64) as i16;
                            let norm = (mono_i16 as f32) / 32768.0;
                            sum_sq += norm * norm;
                            count += 1;
                            buf.push(mono_i16);
                        }
                    }
                    if count > 0 {
                        let rms = (sum_sq / count as f32).sqrt();
                        callback_rms.fetch_max(rms.to_bits(), Ordering::Relaxed);
                    }
                },
                err_fn,
                None,
            ),
            other => {
                let err = format!("Unsupported audio sample format: {other:?}");
                let _ = ready_tx.send(Err(err.clone()));
                return Err(err);
            }
        };

        let stream = match stream_result {
            Ok(s) => s,
            Err(e) => {
                let err = format!("Failed to build input stream: {e}");
                let _ = ready_tx.send(Err(err.clone()));
                return Err(err);
            }
        };

        if let Err(e) = stream.play() {
            let err = format!("Failed to start audio stream: {e}");
            let _ = ready_tx.send(Err(err.clone()));
            return Err(err);
        }

        let _ = ready_tx.send(Ok(()));

        while !thread_stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(20));
        }

        // Always drop the cpal stream before returning so the OS mic device is released.
        drop(stream);

        if thread_discard.load(Ordering::Relaxed) {
            return Ok(None);
        }

        let recorded = samples
            .lock()
            .map_err(|_| "Failed to lock recorded audio buffer".to_string())?;

        if recorded.is_empty() {
            return Err("No audio captured from microphone".to_string());
        }

        let pcm_16k = resample_mono_i16(&recorded, sample_rate, TARGET_SAMPLE_RATE);

        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let wav_path = std::env::temp_dir().join(format!("beck_{ts}.wav"));

        let spec = WavSpec {
            channels: 1,
            sample_rate: TARGET_SAMPLE_RATE,
            bits_per_sample: 16,
            sample_format: WavSampleFormat::Int,
        };

        let mut writer = WavWriter::create(&wav_path, spec)
            .map_err(|e| format!("Failed to create WAV file: {e}"))?;
        for &sample in pcm_16k.iter() {
            writer
                .write_sample(sample)
                .map_err(|e| format!("Failed to write WAV sample: {e}"))?;
        }
        writer
            .finalize()
            .map_err(|e| format!("Failed to finalize WAV file: {e}"))?;

        Ok(Some(wav_path))
    });

    match ready_rx.recv() {
        Ok(Ok(())) => Ok(RecordingHandle {
            stop_flag,
            discard_flag,
            latest_rms_bits,
            join_handle: Some(join_handle),
        }),
        Ok(Err(e)) => {
            let _ = join_handle.join();
            Err(e)
        }
        Err(_) => Err("Recording thread exited before starting".to_string()),
    }
}
