//! Running a call on real sound hardware: the microphone and speaker
//! through cpal, around the device-independent [`Core`].
//!
//! One thread owns the audio streams (some platforms don't let them move
//! between threads) and every few milliseconds resamples what the microphone
//! captured to 48 kHz, feeds it through the core, and keeps the speaker's
//! queue topped up with the mix.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, SizedSample, StreamConfig};

use campfire_proto::ChannelId;

use crate::core::{Core, RATE, STEP};
use crate::crypto::MediaKey;

const TICK: Duration = Duration::from_millis(5);
/// How much mixed audio waits for the speaker.
const PLAYBACK_AHEAD: Duration = Duration::from_millis(60);

/// Linear resampling, enough for speech.
pub struct Resampler {
    /// Input samples per output sample.
    step: f64,
    position: f64,
    carry: Vec<f32>,
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Self {
        Self {
            step: f64::from(from) / f64::from(to),
            position: 0.0,
            carry: Vec::new(),
        }
    }

    pub fn process(&mut self, input: &[f32]) -> Vec<f32> {
        if (self.step - 1.0).abs() < f64::EPSILON {
            return input.to_vec();
        }
        let mut buffer = std::mem::take(&mut self.carry);
        buffer.extend_from_slice(input);
        let mut out = Vec::with_capacity((buffer.len() as f64 / self.step) as usize + 1);
        while self.position + 1.0 < buffer.len() as f64 {
            let index = self.position as usize;
            let fraction = (self.position - index as f64) as f32;
            out.push(buffer[index] * (1.0 - fraction) + buffer[index + 1] * fraction);
            self.position += self.step;
        }
        let consumed = (self.position as usize).min(buffer.len());
        self.carry = buffer[consumed..].to_vec();
        self.position -= consumed as f64;
        out
    }
}

type Queue = Arc<Mutex<VecDeque<f32>>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Changes for a running call, applied on its audio thread.
pub enum Control {
    /// Media forwarded by the server.
    Datagram(Vec<u8>),
    /// Encrypt what this device sends under a new key.
    SetKey(MediaKey),
    /// A key someone else sends under.
    AddKey(u16, MediaKey),
    /// Someone left.
    Forget(u16),
    Muted(bool),
    Deafened(bool),
}

/// A call's audio, running on its own thread.
pub struct Engine {
    controls: mpsc::Sender<Control>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    problem: Arc<Mutex<Option<String>>>,
    levels: Arc<Mutex<Vec<(u16, f32)>>>,
}

impl Engine {
    /// Start capturing and playing. `send` gets each datagram to send.
    pub fn start(
        channel: ChannelId,
        slot: u16,
        key: MediaKey,
        send: impl Fn(Vec<u8>) + Send + 'static,
    ) -> Self {
        let (controls, receiver) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let problem = Arc::new(Mutex::new(None));
        let levels = Arc::new(Mutex::new(Vec::new()));
        let worker = {
            let (stop, problem, levels) = (stop.clone(), problem.clone(), levels.clone());
            std::thread::Builder::new()
                .name("campfire-call".into())
                .spawn(move || {
                    // The echo canceller must stay on one thread, so the core
                    // is made here.
                    let core = Core::new(channel, slot, key);
                    run(core, receiver, stop, problem, levels, send);
                })
                .ok()
        };
        Self {
            controls,
            stop,
            worker,
            problem,
            levels,
        }
    }

    pub fn control(&self, control: Control) {
        let _ = self.controls.send(control);
    }

    /// A handle for sending controls from another thread.
    pub fn controls(&self) -> mpsc::Sender<Control> {
        self.controls.clone()
    }

    /// How loud each slot is right now, 0 to 1.
    pub fn levels(&self) -> Vec<(u16, f32)> {
        lock(&self.levels).clone()
    }

    /// Something that keeps the call from working fully, such as a missing
    /// microphone.
    pub fn problem(&self) -> Option<String> {
        lock(&self.problem).clone()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn input_stream<T: SizedSample + Send + 'static>(
    device: &cpal::Device,
    config: StreamConfig,
    queue: Queue,
    to_f32: fn(T) -> f32,
) -> Result<cpal::Stream, cpal::Error> {
    let channels = usize::from(config.channels).max(1);
    device.build_input_stream(
        config,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            let mut queue = lock(&queue);
            for frame in data.chunks(channels) {
                let sum: f32 = frame.iter().map(|s| to_f32(*s)).sum();
                queue.push_back(sum / frame.len() as f32);
            }
            // Never let a stalled worker grow this without bound.
            let excess = queue.len().saturating_sub(RATE as usize);
            queue.drain(..excess);
        },
        |error| eprintln!("microphone: {error}"),
        None,
    )
}

fn output_stream<T: SizedSample + Send + 'static>(
    device: &cpal::Device,
    config: StreamConfig,
    queue: Queue,
    from_f32: fn(f32) -> T,
) -> Result<cpal::Stream, cpal::Error> {
    let channels = usize::from(config.channels).max(1);
    device.build_output_stream(
        config,
        move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
            let mut queue = lock(&queue);
            for frame in data.chunks_mut(channels) {
                let sample = queue.pop_front().unwrap_or(0.0);
                frame.fill(from_f32(sample));
            }
        },
        |error| eprintln!("speaker: {error}"),
        None,
    )
}

fn open_input(queue: &Queue) -> Result<(cpal::Stream, u32), String> {
    let device = cpal::default_host()
        .default_input_device()
        .ok_or("No microphone found; others can't hear you.")?;
    let supported = device
        .default_input_config()
        .map_err(|error| format!("The microphone can't be used: {error}"))?;
    let rate = supported.sample_rate();
    let config = supported.config();
    let stream = match supported.sample_format() {
        SampleFormat::F32 => input_stream::<f32>(&device, config, queue.clone(), |s| s),
        SampleFormat::I16 => {
            input_stream::<i16>(&device, config, queue.clone(), |s| f32::from(s) / 32768.0)
        }
        SampleFormat::U16 => input_stream::<u16>(&device, config, queue.clone(), |s| {
            (f32::from(s) - 32768.0) / 32768.0
        }),
        other => {
            return Err(format!(
                "The microphone's format ({other}) isn't supported."
            ));
        }
    }
    .map_err(|error| format!("The microphone can't be used: {error}"))?;
    stream
        .play()
        .map_err(|error| format!("The microphone can't be started: {error}"))?;
    Ok((stream, rate))
}

fn open_output(queue: &Queue) -> Result<(cpal::Stream, u32), String> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or("No speaker or headphones found; you can't hear the others.")?;
    let supported = device
        .default_output_config()
        .map_err(|error| format!("The speaker can't be used: {error}"))?;
    let rate = supported.sample_rate();
    let config = supported.config();
    let stream = match supported.sample_format() {
        SampleFormat::F32 => output_stream::<f32>(&device, config, queue.clone(), |s| s),
        SampleFormat::I16 => output_stream::<i16>(&device, config, queue.clone(), |s| {
            (s.clamp(-1.0, 1.0) * 32767.0) as i16
        }),
        SampleFormat::U16 => output_stream::<u16>(&device, config, queue.clone(), |s| {
            ((s.clamp(-1.0, 1.0) * 32767.0) + 32768.0) as u16
        }),
        other => return Err(format!("The speaker's format ({other}) isn't supported.")),
    }
    .map_err(|error| format!("The speaker can't be used: {error}"))?;
    stream
        .play()
        .map_err(|error| format!("The speaker can't be started: {error}"))?;
    Ok((stream, rate))
}

fn apply(core: &mut Core, control: Control) {
    match control {
        Control::Datagram(datagram) => core.receive(&datagram),
        Control::SetKey(key) => core.set_key(key),
        Control::AddKey(slot, key) => core.add_key(slot, key),
        Control::Forget(slot) => core.forget(slot),
        Control::Muted(muted) => core.muted = muted,
        Control::Deafened(deafened) => core.deafened = deafened,
    }
}

fn run(
    mut core: Core,
    controls: mpsc::Receiver<Control>,
    stop: Arc<AtomicBool>,
    problem: Arc<Mutex<Option<String>>>,
    levels: Arc<Mutex<Vec<(u16, f32)>>>,
    send: impl Fn(Vec<u8>),
) {
    let captured: Queue = Arc::default();
    let playback: Queue = Arc::default();
    let mut problems = Vec::new();
    // For trying the app out without touching the real microphone.
    let devices = std::env::var_os("CAMPFIRE_CALL_NO_DEVICES").is_none();
    let input = devices
        .then(|| {
            open_input(&captured)
                .map_err(|error| problems.push(error))
                .ok()
        })
        .flatten();
    let output = devices
        .then(|| {
            open_output(&playback)
                .map_err(|error| problems.push(error))
                .ok()
        })
        .flatten();
    if !problems.is_empty() {
        *lock(&problem) = Some(problems.join(" "));
    }
    let mut upsample = input.as_ref().map(|(_, rate)| Resampler::new(*rate, RATE));
    let out_rate = output.as_ref().map(|(_, rate)| *rate);
    let mut downsample = out_rate.map(|rate| Resampler::new(RATE, rate));
    let ahead = out_rate.map(|rate| (f64::from(rate) * PLAYBACK_AHEAD.as_secs_f64()) as usize);
    let mut pending: Vec<f32> = Vec::with_capacity(STEP * 4);
    // Without a speaker, keep time by the clock instead.
    let started = Instant::now();
    let mut frames_played: u64 = 0;

    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(TICK);
        while let Ok(control) = controls.try_recv() {
            apply(&mut core, control);
        }
        if let Some(upsample) = upsample.as_mut() {
            let raw: Vec<f32> = lock(&captured).drain(..).collect();
            pending.extend(upsample.process(&raw));
            while pending.len() >= STEP {
                let frame: Vec<f32> = pending.drain(..STEP).collect();
                if let Some(datagram) = core.capture(&frame) {
                    send(datagram);
                }
            }
        }
        match (downsample.as_mut(), ahead) {
            (Some(downsample), Some(ahead)) => {
                while lock(&playback).len() < ahead {
                    let mixed = core.playout();
                    let samples = downsample.process(&mixed);
                    lock(&playback).extend(samples);
                }
            }
            _ => {
                let due = started.elapsed().as_millis() as u64 / 20;
                while frames_played < due {
                    let _ = core.playout();
                    frames_played += 1;
                }
            }
        }
        *lock(&levels) = core.levels();
    }
    drop(input);
    drop(output);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampling_keeps_the_rate() {
        let mut up = Resampler::new(44_100, 48_000);
        let mut produced = 0;
        for _ in 0..100 {
            produced += up.process(&[0.5; 441]).len();
        }
        // 44,100 samples in should give very nearly 48,000 out.
        assert!((47_900..=48_000).contains(&produced), "{produced}");
        let mut same = Resampler::new(48_000, 48_000);
        assert_eq!(same.process(&[1.0, 2.0]), vec![1.0, 2.0]);
    }
}
