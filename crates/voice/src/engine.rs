//! Running a call on real sound hardware: the microphone and speaker
//! through cpal, around the device-independent [`Core`].
//!
//! One thread owns the audio streams (some platforms don't let them move
//! between threads) and every few milliseconds resamples what the microphone
//! captured to 48 kHz, feeds it through the core, and keeps the speaker's
//! queue topped up with the mix, in stereo for a watched screen's sound.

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
    Cue(crate::core::Cue),
    /// Play the sound of the screen shared from this slot, or of none.
    Watch(Option<u16>),
    /// How loud to play a watched screen's sound, from 0 (silent) to 1 (as
    /// sent).
    ShareVolume(f32),
}

/// Which microphone and speaker to use, by cpal device id; `None` is the
/// system's default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Devices {
    pub microphone: Option<String>,
    pub speaker: Option<String>,
}

/// A device to offer: its id and a name for people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceChoice {
    pub id: String,
    pub name: String,
}

/// The microphones and speakers present, each list without repeated names.
pub fn devices() -> (Vec<DeviceChoice>, Vec<DeviceChoice>) {
    let host = cpal::default_host();
    let list = |devices: Option<Vec<cpal::Device>>| {
        let mut out: Vec<DeviceChoice> = Vec::new();
        for device in devices.unwrap_or_default() {
            let (Ok(id), Ok(description)) = (device.id(), device.description()) else {
                continue;
            };
            let name = description.name().to_string();
            if !out.iter().any(|d| d.name == name) {
                out.push(DeviceChoice {
                    id: id.to_string(),
                    name,
                });
            }
        }
        out
    };
    (
        list(host.input_devices().ok().map(Iterator::collect)),
        list(host.output_devices().ok().map(Iterator::collect)),
    )
}

/// The chosen device if it's still there, or the default.
fn pick(choice: Option<&str>, input: bool) -> Option<cpal::Device> {
    let host = cpal::default_host();
    choice
        .and_then(|id| id.parse::<cpal::DeviceId>().ok())
        .and_then(|id| host.device_by_id(&id))
        .or_else(|| {
            if input {
                host.default_input_device()
            } else {
                host.default_output_device()
            }
        })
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
        devices: Devices,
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
                    run(core, &devices, receiver, stop, problem, levels, send);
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

/// `queue` holds interleaved stereo. A mono device gets both sides mixed;
/// on a device with more than two channels, the rest get the mix as well.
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
                let left = queue.pop_front().unwrap_or(0.0);
                let right = queue.pop_front().unwrap_or(0.0);
                let both = from_f32((left + right) / 2.0);
                frame.fill(both);
                if let [first, second, ..] = frame {
                    *first = from_f32(left);
                    *second = from_f32(right);
                }
            }
        },
        |error| eprintln!("speaker: {error}"),
        None,
    )
}

fn open_input(queue: &Queue, choice: Option<&str>) -> Result<(cpal::Stream, u32), String> {
    let device = pick(choice, true).ok_or("No microphone found; others can't hear you.")?;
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

fn open_output(queue: &Queue, choice: Option<&str>) -> Result<(cpal::Stream, u32), String> {
    let device =
        pick(choice, false).ok_or("No speaker or headphones found; you can't hear the others.")?;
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
        Control::Cue(cue) => core.cue(cue),
        Control::Watch(slot) => core.watch(slot),
        Control::ShareVolume(volume) => core.set_share_volume(volume),
    }
}

fn run(
    mut core: Core,
    choice: &Devices,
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
            open_input(&captured, choice.microphone.as_deref())
                .map_err(|error| problems.push(error))
                .ok()
        })
        .flatten();
    let output = devices
        .then(|| {
            open_output(&playback, choice.speaker.as_deref())
                .map_err(|error| problems.push(error))
                .ok()
        })
        .flatten();
    if !problems.is_empty() {
        *lock(&problem) = Some(problems.join(" "));
    }
    let mut upsample = input.as_ref().map(|(_, rate)| Resampler::new(*rate, RATE));
    let out_rate = output.as_ref().map(|(_, rate)| *rate);
    let mut downsample =
        out_rate.map(|rate| (Resampler::new(RATE, rate), Resampler::new(RATE, rate)));
    // Samples of both sides together.
    let ahead = out_rate.map(|rate| 2 * (f64::from(rate) * PLAYBACK_AHEAD.as_secs_f64()) as usize);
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
            (Some((left, right)), Some(ahead)) => {
                while lock(&playback).len() < ahead {
                    let mixed = core.playout_stereo();
                    let (l, r): (Vec<f32>, Vec<f32>) = mixed
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|p| (p[0], p[1]))
                        .unzip();
                    // Both sides resample alike, so they stay the same length.
                    let (l, r) = (left.process(&l), right.process(&r));
                    lock(&playback).extend(l.into_iter().zip(r).flat_map(|(l, r)| [l, r]));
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

/// Listening to the microphone to show how loud it is, for checking it
/// works before a call.
pub struct MicTest {
    stop: Arc<AtomicBool>,
    level: Arc<Mutex<f32>>,
    problem: Arc<Mutex<Option<String>>>,
    worker: Option<JoinHandle<()>>,
}

impl MicTest {
    pub fn start(microphone: Option<String>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let level = Arc::new(Mutex::new(0.0));
        let problem = Arc::new(Mutex::new(None));
        let worker = {
            let (stop, level, problem) = (stop.clone(), level.clone(), problem.clone());
            std::thread::Builder::new()
                .name("campfire-mic-test".into())
                .spawn(move || {
                    let captured: Queue = Arc::default();
                    let input = match open_input(&captured, microphone.as_deref()) {
                        Ok(input) => input,
                        Err(error) => {
                            *lock(&problem) = Some(error);
                            return;
                        }
                    };
                    let mut shown = 0.0f32;
                    while !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(50));
                        let samples: Vec<f32> = lock(&captured).drain(..).collect();
                        let peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
                        // Rise at once, fall gently, like a meter.
                        shown = peak.max(shown * 0.8);
                        *lock(&level) = shown;
                    }
                    drop(input);
                })
                .ok()
        };
        Self {
            stop,
            level,
            problem,
            worker,
        }
    }

    /// How loud, 0 to 1.
    pub fn level(&self) -> f32 {
        *lock(&self.level)
    }

    pub fn problem(&self) -> Option<String> {
        lock(&self.problem).clone()
    }
}

impl Drop for MicTest {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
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
