//! The computer's sound, for sharing along with the screen: everything it
//! plays except Campfire itself, so the call's voices aren't sent back into
//! the call.
//!
//! - Linux: a PipeWire stream linked to every other program's sound output,
//!   kept up to date as programs start and stop playing.
//! - Windows: WASAPI process loopback, leaving out this process (Windows 10
//!   version 2004 or later).
//! - macOS: ScreenCaptureKit, leaving out this process (macOS 13 or later).
//!
//! Whatever the system, sound arrives here as 48 kHz interleaved stereo.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use campfire_voice::share::SoundSource;

/// At most a second of sound waits to be sent.
const MAX_QUEUED: usize = 48_000 * 2;

type Queue = Arc<Mutex<VecDeque<f32>>>;

/// Add captured samples, dropping the oldest if nobody's taking them.
fn push(queue: &Queue, samples: impl IntoIterator<Item = f32>) {
    let mut queue = queue.lock().unwrap_or_else(|p| p.into_inner());
    queue.extend(samples);
    let excess = queue.len().saturating_sub(MAX_QUEUED);
    // Whole stereo pairs, so left and right never swap.
    queue.drain(..excess + excess % 2);
}

/// A running capture of the computer's sound; dropping it stops.
pub struct SoundCapture {
    queue: Queue,
    stop: Option<Box<dyn FnOnce() + Send>>,
}

impl SoundCapture {
    /// Start capturing, or say why it can't be done here.
    pub fn start() -> Result<Self, String> {
        let queue = Queue::default();
        let stop = system::start(queue.clone())?;
        Ok(Self {
            queue,
            stop: Some(stop),
        })
    }

    /// Takes what was captured since last time.
    pub fn source(&self) -> SoundSource {
        let queue = self.queue.clone();
        Box::new(move || {
            queue
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .drain(..)
                .collect()
        })
    }
}

impl Drop for SoundCapture {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop();
        }
    }
}

#[cfg(target_os = "linux")]
mod system {
    use std::cell::RefCell;
    use std::collections::{HashMap, HashSet};
    use std::rc::Rc;
    use std::sync::mpsc;

    use pipewire::context::ContextRc;
    use pipewire::core::CoreRc;
    use pipewire::link::Link;
    use pipewire::main_loop::MainLoopRc;
    use pipewire::properties::properties;
    use pipewire::spa;
    use pipewire::spa::param::ParamType;
    use pipewire::spa::param::audio::{AudioFormat, AudioInfoRaw};
    use pipewire::spa::pod::serialize::PodSerializer;
    use pipewire::spa::pod::{self, Pod};
    use pipewire::spa::utils::{Direction, SpaTypes};
    use pipewire::stream::{StreamFlags, StreamRc, StreamState};
    use pipewire::types::ObjectType;

    use super::{Queue, push};

    /// Which of our two inputs a program's output channel goes to.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Side {
        Left,
        Right,
        Both,
    }

    fn side(channel: &str) -> Option<Side> {
        match channel {
            // The bass channel is mostly felt, and muddies a stereo mix.
            "LFE" | "LFE2" => None,
            "MONO" | "FC" | "RC" | "TC" | "TFC" | "TRC" => Some(Side::Both),
            other if other.ends_with('L') => Some(Side::Left),
            other if other.ends_with('R') => Some(Side::Right),
            _ => Some(Side::Both),
        }
    }

    struct Port {
        node: u32,
        output: bool,
        channel: String,
    }

    /// What the registry has told us, and the links made.
    #[derive(Default)]
    struct Graph {
        /// Our own capture stream's node, once it has one.
        ours: Option<u32>,
        /// Programs connected to PipeWire, and their process ids.
        clients: HashMap<u32, String>,
        /// Sound outputs of programs, and the client each belongs to.
        outputs: HashMap<u32, u32>,
        ports: HashMap<u32, Port>,
        /// Output ports already linked to us.
        linked: HashSet<u32>,
        links: Vec<Link>,
    }

    impl Graph {
        /// Whether `node` is a sound output of a program other than this one.
        /// Until its program's details arrive, it isn't.
        fn other_program(&self, node: u32, me: &str) -> bool {
            self.outputs
                .get(&node)
                .and_then(|client| self.clients.get(client))
                .is_some_and(|pid| pid != me)
        }

        /// Link every program output port not yet linked to our inputs.
        fn connect(&mut self, core: &CoreRc, me: &str) {
            let Some(ours) = self.ours else { return };
            let inputs: Vec<(u32, Side)> = self
                .ports
                .iter()
                .filter(|(_, p)| p.node == ours && !p.output)
                .filter_map(|(id, p)| match p.channel.as_str() {
                    "FL" => Some((*id, Side::Left)),
                    "FR" => Some((*id, Side::Right)),
                    _ => None,
                })
                .collect();
            if inputs.len() < 2 {
                return;
            }
            let outputs: Vec<(u32, u32, Side)> = self
                .ports
                .iter()
                .filter(|(id, p)| {
                    p.output && !self.linked.contains(id) && self.other_program(p.node, me)
                })
                .filter_map(|(id, p)| Some((*id, p.node, side(&p.channel)?)))
                .collect();
            for (port, node, wanted) in outputs {
                self.linked.insert(port);
                for &(input, side) in &inputs {
                    if wanted != Side::Both && wanted != side {
                        continue;
                    }
                    let link = core.create_object::<Link>(
                        "link-factory",
                        &properties! {
                            "link.output.node" => node.to_string(),
                            "link.output.port" => port.to_string(),
                            "link.input.node" => ours.to_string(),
                            "link.input.port" => input.to_string(),
                        },
                    );
                    if let Ok(link) = link {
                        self.links.push(link);
                    }
                }
            }
        }
    }

    fn format() -> Result<Vec<u8>, String> {
        let mut info = AudioInfoRaw::new();
        info.set_format(AudioFormat::F32LE);
        info.set_rate(48_000);
        info.set_channels(2);
        let mut position = [0u32; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
        position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
        position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
        info.set_position(position);
        let object = pod::Object {
            type_: SpaTypes::ObjectParamFormat.as_raw(),
            id: ParamType::EnumFormat.as_raw(),
            properties: info.into(),
        };
        PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &pod::Value::Object(object),
        )
        .map(|(cursor, _)| cursor.into_inner())
        .map_err(|e| format!("{e:?}"))
    }

    fn run(
        queue: Queue,
        quit: pipewire::channel::Receiver<()>,
        ready: &mpsc::Sender<Result<(), String>>,
    ) -> Result<(), String> {
        pipewire::init();
        let problem = |e: pipewire::Error| e.to_string();
        let main_loop = MainLoopRc::new(None).map_err(problem)?;
        let context = ContextRc::new(&main_loop, None).map_err(problem)?;
        let core = context
            .connect_rc(None)
            .map_err(|_| "PipeWire isn't running, so sound can't be shared.".to_string())?;
        let registry = core.get_registry_rc().map_err(problem)?;
        let graph = Rc::new(RefCell::new(Graph::default()));
        let me = Rc::new(std::process::id().to_string());

        let stream = StreamRc::new(
            core.clone(),
            "Campfire shared sound",
            properties! {
                *pipewire::keys::MEDIA_TYPE => "Audio",
                *pipewire::keys::MEDIA_CATEGORY => "Capture",
                *pipewire::keys::MEDIA_ROLE => "Screen",
                *pipewire::keys::NODE_NAME => "campfire-shared-sound",
                // Linked by hand below, to everything but Campfire.
                "node.autoconnect" => "false",
            },
        )
        .map_err(problem)?;
        let _stream_listener = stream
            .add_local_listener_with_user_data(())
            .state_changed({
                let (graph, core, me) = (graph.clone(), core.clone(), me.clone());
                move |stream, _, _, state| {
                    if matches!(state, StreamState::Paused | StreamState::Streaming) {
                        let mut graph = graph.borrow_mut();
                        if graph.ours.is_none() {
                            graph.ours = Some(stream.node_id());
                            graph.connect(&core, &me);
                        }
                    }
                }
            })
            .process(move |stream, _| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let Some(data) = buffer.datas_mut().first_mut() else {
                    return;
                };
                let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
                let Some(bytes) = data.data() else { return };
                let Some(bytes) = bytes.get(offset..offset + size) else {
                    return;
                };
                push(
                    &queue,
                    bytes
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|b| f32::from_le_bytes(*b)),
                );
            })
            .register()
            .map_err(problem)?;

        let _registry_listener = registry
            .add_listener_local()
            .global({
                let (graph, core) = (graph.clone(), core.clone());
                move |global| {
                    let Some(props) = global.props else { return };
                    let mut graph = graph.borrow_mut();
                    match global.type_ {
                        ObjectType::Client => {
                            // The server's own record of the process, else
                            // what the program says.
                            let pid = props
                                .get("pipewire.sec.pid")
                                .or_else(|| props.get("application.process.id"));
                            if let Some(pid) = pid {
                                graph.clients.insert(global.id, pid.to_string());
                            }
                        }
                        ObjectType::Node => {
                            let playing = props.get("media.class") == Some("Stream/Output/Audio");
                            let client = props.get("client.id").and_then(|c| c.parse().ok());
                            if let (true, Some(client)) = (playing, client) {
                                graph.outputs.insert(global.id, client);
                            }
                        }
                        ObjectType::Port => {
                            let (Some(node), Some(direction)) = (
                                props.get("node.id").and_then(|n| n.parse().ok()),
                                props.get("port.direction"),
                            ) else {
                                return;
                            };
                            if props.get("port.monitor") == Some("true") {
                                return;
                            }
                            graph.ports.insert(
                                global.id,
                                Port {
                                    node,
                                    output: direction == "out",
                                    channel: props.get("audio.channel").unwrap_or("").to_string(),
                                },
                            );
                        }
                        _ => return,
                    }
                    graph.connect(&core, &me);
                }
            })
            .global_remove({
                let graph = graph.clone();
                move |id| {
                    let mut graph = graph.borrow_mut();
                    graph.clients.remove(&id);
                    graph.outputs.remove(&id);
                    graph.ports.remove(&id);
                    graph.linked.remove(&id);
                }
            })
            .register();

        let format = format()?;
        let mut params = [Pod::from_bytes(&format).ok_or("bad sound format")?];
        stream
            .connect(
                Direction::Input,
                None,
                StreamFlags::MAP_BUFFERS,
                &mut params,
            )
            .map_err(problem)?;
        let _quit = quit.attach(main_loop.loop_(), {
            let main_loop = main_loop.clone();
            move |()| main_loop.quit()
        });
        let _ = ready.send(Ok(()));
        main_loop.run();
        let _ = stream.disconnect();
        // Links made by this connection go with it.
        graph.borrow_mut().links.clear();
        Ok(())
    }

    pub fn start(queue: Queue) -> Result<Box<dyn FnOnce() + Send>, String> {
        let (ready, started) = mpsc::channel();
        let (quit, quit_receiver) = pipewire::channel::channel::<()>();
        std::thread::Builder::new()
            .name("campfire-sound-capture".into())
            .spawn(move || {
                if let Err(problem) = run(queue, quit_receiver, &ready) {
                    let _ = ready.send(Err(problem));
                }
            })
            .map_err(|e| e.to_string())?;
        started
            .recv()
            .unwrap_or_else(|_| Err("The sound capture stopped.".into()))?;
        Ok(Box::new(move || {
            let _ = quit.send(());
        }))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn channels_go_to_the_right_side() {
            assert_eq!(side("FL"), Some(Side::Left));
            assert_eq!(side("RR"), Some(Side::Right));
            assert_eq!(side("SL"), Some(Side::Left));
            assert_eq!(side("MONO"), Some(Side::Both));
            assert_eq!(side("FC"), Some(Side::Both));
            assert_eq!(side("LFE"), None);
            assert_eq!(side("AUX3"), Some(Side::Both));
        }

        /// Play a tone from this process until told to stop.
        fn play_tone(quit: pipewire::channel::Receiver<()>) {
            let main_loop = MainLoopRc::new(None).unwrap();
            let context = ContextRc::new(&main_loop, None).unwrap();
            let core = context.connect_rc(None).unwrap();
            let stream = StreamRc::new(
                core,
                "tone",
                properties! {
                    *pipewire::keys::MEDIA_TYPE => "Audio",
                    *pipewire::keys::MEDIA_CATEGORY => "Playback",
                },
            )
            .unwrap();
            let mut t = 0f32;
            let _listener = stream
                .add_local_listener_with_user_data(())
                .process(move |stream, _| {
                    let Some(mut buffer) = stream.dequeue_buffer() else {
                        return;
                    };
                    let data = &mut buffer.datas_mut()[0];
                    let mut written = 0;
                    if let Some(bytes) = data.data() {
                        for chunk in bytes.as_chunks_mut::<4>().0 {
                            t += 0.5 / 48_000.0;
                            let s = 0.5 * (t * 440.0 * std::f32::consts::TAU).sin();
                            chunk.copy_from_slice(&s.to_le_bytes());
                            written += 4;
                        }
                    }
                    let chunk = data.chunk_mut();
                    *chunk.offset_mut() = 0;
                    *chunk.stride_mut() = 8;
                    *chunk.size_mut() = written as u32;
                })
                .register()
                .unwrap();
            let format = format().unwrap();
            let mut params = [Pod::from_bytes(&format).unwrap()];
            stream
                .connect(
                    Direction::Output,
                    None,
                    StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
                    &mut params,
                )
                .unwrap();
            let _quit = quit.attach(main_loop.loop_(), {
                let main_loop = main_loop.clone();
                move |()| main_loop.quit()
            });
            main_loop.run();
        }

        fn loudness(samples: &[f32]) -> f32 {
            samples.iter().fold(0.0f32, |peak, s| peak.max(s.abs()))
        }

        /// Needs a running PipeWire with a session manager, and `pw-cat`.
        /// Run with `cargo test -p campfire-app other_programs -- --ignored
        /// --nocapture`.
        #[test]
        #[ignore = "needs a running PipeWire"]
        fn other_programs_are_heard_and_campfire_is_not() {
            let capture = super::super::SoundCapture::start().expect("capture starts");
            let mut take = capture.source();

            // This process plays a tone, as a call's voices would.
            let (quit, quit_receiver) = pipewire::channel::channel::<()>();
            let own = std::thread::spawn(move || play_tone(quit_receiver));
            let wait: u64 = std::env::var("CAMPFIRE_TEST_WAIT_MS")
                .ok()
                .and_then(|ms| ms.parse().ok())
                .unwrap_or(1500);
            std::thread::sleep(std::time::Duration::from_millis(wait));
            let heard_own = loudness(&take());
            println!("while only Campfire plays: peak {heard_own}");

            // Another program plays.
            let mut other = std::process::Command::new("pw-cat")
                .args([
                    "--playback",
                    "--rate",
                    "48000",
                    "--channels",
                    "2",
                    "--format",
                    "f32",
                    "-",
                ])
                .stdin(std::process::Stdio::piped())
                .spawn()
                .expect("pw-cat runs");
            let mut stdin = other.stdin.take().unwrap();
            std::thread::spawn(move || {
                use std::io::Write;
                let tone: Vec<u8> = (0..48_000 * 30)
                    .flat_map(|i| {
                        let s = 0.4 * (i as f32 / 48_000.0 * 660.0 * std::f32::consts::TAU).sin();
                        [s, s]
                    })
                    .flat_map(f32::to_le_bytes)
                    .collect();
                let _ = stdin.write_all(&tone);
            });
            std::thread::sleep(std::time::Duration::from_millis(wait));
            let heard_other = loudness(&take());
            println!("while another program plays too: peak {heard_other}");
            let _ = other.kill();
            let _ = other.wait();
            let _ = quit.send(());
            let _ = own.join();
            assert!(heard_other > 0.2, "the other program is heard");
            assert!(heard_own < 0.01, "Campfire's own sound is left out");
        }
    }
}

#[cfg(target_os = "windows")]
mod system {
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    use wasapi::{
        AudioCaptureClient, AudioClient, Direction, Handle, SampleType, StreamMode, WaveFormat,
    };

    use super::{Queue, push};

    type Opened = (AudioClient, AudioCaptureClient, Handle);

    /// Everything playing, apart from this process and anything it started.
    fn open() -> Result<Opened, String> {
        let problem = |e: wasapi::WasapiError| e.to_string();
        let mut client = AudioClient::new_application_loopback_client(std::process::id(), false)
            .map_err(|e| {
                format!("this version of Windows can't leave the call out of the sound ({e}); it needs Windows 10 version 2004 or later")
            })?;
        let format = WaveFormat::new(32, 32, SampleType::Float, 48_000, 2, None);
        let mode = StreamMode::EventsShared {
            // Windows converts from whatever the system plays.
            autoconvert: true,
            buffer_duration_hns: 200_000,
        };
        client
            .initialize_client(&format, Direction::Capture, mode, None)
            .map_err(problem)?;
        let event = client.set_get_eventhandle().map_err(problem)?;
        let capture = client.get_audiocaptureclient().map_err(problem)?;
        client.start_stream().map_err(problem)?;
        Ok((client, capture, event))
    }

    pub fn start(queue: Queue) -> Result<Box<dyn FnOnce() + Send>, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let (ready, started) = mpsc::channel();
        {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("campfire-sound-capture".into())
                .spawn(move || {
                    let _ = wasapi::initialize_mta();
                    let (client, capture, event) = match open() {
                        Ok(opened) => {
                            let _ = ready.send(Ok(()));
                            opened
                        }
                        Err(problem) => {
                            let _ = ready.send(Err(problem));
                            return;
                        }
                    };
                    let mut bytes = VecDeque::new();
                    while !stop.load(Ordering::Relaxed) {
                        // Nothing signals while nothing plays: wait a little
                        // at a time, to notice being stopped.
                        let _ = event.wait_for_event(100);
                        while let Ok(Some(frames)) = capture.get_next_packet_size() {
                            if frames == 0 || capture.read_from_device_to_deque(&mut bytes).is_err()
                            {
                                break;
                            }
                        }
                        let whole = bytes.len() / 4 * 4;
                        let raw: Vec<u8> = bytes.drain(..whole).collect();
                        push(
                            &queue,
                            raw.as_chunks::<4>()
                                .0
                                .iter()
                                .map(|b| f32::from_le_bytes(*b)),
                        );
                    }
                    let _ = client.stop_stream();
                })
                .map_err(|e| e.to_string())?;
        }
        started
            .recv()
            .unwrap_or_else(|_| Err("The sound capture stopped.".into()))?;
        Ok(Box::new(move || stop.store(true, Ordering::Relaxed)))
    }
}

#[cfg(target_os = "macos")]
mod system {
    use std::ptr::{NonNull, null_mut};
    use std::sync::mpsc;
    use std::time::Duration;

    use block2::RcBlock;
    use dispatch2::DispatchQueue;
    use objc2::rc::Retained;
    use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
    use objc2::{AllocAnyThread, DefinedClass, Message, available, define_class, msg_send};
    use objc2_core_audio_types::{AudioBuffer, AudioBufferList};
    use objc2_core_foundation::CFRetained;
    use objc2_core_media::{
        CMBlockBuffer, CMSampleBuffer, CMTime,
        kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
    };
    use objc2_foundation::{NSArray, NSError};
    use objc2_screen_capture_kit::{
        SCContentFilter, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamOutput,
        SCStreamOutputType,
    };

    use super::{Queue, push};

    const PERMISSION: &str = "allow Campfire under System Settings → Privacy & Security → \
                              Screen & System Audio Recording";

    define_class!(
        // Receives the stream's sound on a dispatch queue of its own.
        #[unsafe(super(NSObject))]
        #[name = "CampfireSharedSound"]
        #[ivars = Queue]
        struct Output;

        unsafe impl NSObjectProtocol for Output {}

        unsafe impl SCStreamOutput for Output {
            #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
            unsafe fn stream_did_output(
                &self,
                _stream: &SCStream,
                sample: &CMSampleBuffer,
                kind: SCStreamOutputType,
            ) {
                if kind == SCStreamOutputType::Audio {
                    unsafe { take(sample, self.ivars()) };
                }
            }
        }
    );

    impl Output {
        fn new(queue: Queue) -> Retained<Self> {
            let this = Self::alloc().set_ivars(queue);
            unsafe { msg_send![super(this), init] }
        }
    }

    /// Room for the two buffers of planar stereo.
    #[repr(C)]
    struct TwoBuffers {
        list: AudioBufferList,
        second: AudioBuffer,
    }

    /// Copy a sample buffer's sound (32-bit float, planar or interleaved)
    /// into the queue as interleaved stereo.
    unsafe fn take(sample: &CMSampleBuffer, queue: &Queue) {
        let mut buffers = TwoBuffers {
            list: AudioBufferList {
                mNumberBuffers: 0,
                mBuffers: [AudioBuffer {
                    mNumberChannels: 0,
                    mDataByteSize: 0,
                    mData: null_mut(),
                }],
            },
            second: AudioBuffer {
                mNumberChannels: 0,
                mDataByteSize: 0,
                mData: null_mut(),
            },
        };
        let mut block: *mut CMBlockBuffer = null_mut();
        let status = unsafe {
            sample.audio_buffer_list_with_retained_block_buffer(
                null_mut(),
                &mut buffers.list,
                size_of::<TwoBuffers>(),
                None,
                None,
                kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
                &mut block,
            )
        };
        // Holds the samples until this returns.
        let _block = NonNull::new(block).map(|b| unsafe { CFRetained::from_raw(b) });
        if status != 0 {
            return;
        }
        let floats = |buffer: &AudioBuffer| -> &[f32] {
            if buffer.mData.is_null() {
                return &[];
            }
            unsafe {
                std::slice::from_raw_parts(
                    buffer.mData.cast::<f32>(),
                    buffer.mDataByteSize as usize / 4,
                )
            }
        };
        let first = &buffers.list.mBuffers[0];
        match (buffers.list.mNumberBuffers, first.mNumberChannels) {
            (0, _) => {}
            (1, 1) => push(queue, floats(first).iter().flat_map(|s| [*s, *s])),
            (1, channels) => {
                let channels = channels as usize;
                push(
                    queue,
                    floats(first)
                        .chunks_exact(channels)
                        .flat_map(|frame| [frame[0], frame[1]]),
                );
            }
            _ => {
                let (left, right) = (floats(first), floats(&buffers.second));
                push(queue, left.iter().zip(right).flat_map(|(l, r)| [*l, *r]));
            }
        }
    }

    fn describe(error: *mut NSError) -> String {
        match unsafe { error.as_ref() } {
            Some(error) => error.localizedDescription().to_string(),
            None => "it didn't start".into(),
        }
    }

    /// Everything the computer plays, apart from this app.
    fn open(queue: Queue) -> Result<Retained<SCStream>, String> {
        // Earlier versions can't capture sound and would stop the app at
        // the first sound setting.
        if !available!(macos = 13.0) {
            return Err("it needs macOS 13 or later".into());
        }
        let (sender, received) = mpsc::channel();
        let handler = RcBlock::new(
            move |content: *mut SCShareableContent, error: *mut NSError| {
                let content = unsafe { content.as_ref() }.map(|c| c.retain());
                let _ = sender.send(content.ok_or_else(|| describe(error)));
            },
        );
        unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&handler) };
        let content = received
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| "the system didn't answer".to_string())?
            .map_err(|problem| format!("{problem}; {PERMISSION}"))?;
        let display = unsafe { content.displays() }
            .firstObject()
            .ok_or("no screen found")?;
        let filter = unsafe {
            SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                &display,
                &NSArray::new(),
            )
        };
        let config = unsafe { SCStreamConfiguration::new() };
        unsafe {
            config.setCapturesAudio(true);
            config.setExcludesCurrentProcessAudio(true);
            config.setSampleRate(48_000);
            config.setChannelCount(2);
            // The stream's pictures go unused: keep them tiny and rare.
            config.setWidth(2);
            config.setHeight(2);
            config.setMinimumFrameInterval(CMTime::new(1, 1));
        }
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &config,
                None,
            )
        };
        let output = Output::new(queue);
        let samples = DispatchQueue::new("campfire.shared-sound", None);
        unsafe {
            stream.addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                SCStreamOutputType::Audio,
                Some(&samples),
            )
        }
        .map_err(|e| e.localizedDescription().to_string())?;
        let (sender, started) = mpsc::channel();
        let handler = RcBlock::new(move |error: *mut NSError| {
            let _ = sender.send(if error.is_null() {
                Ok(())
            } else {
                Err(describe(error))
            });
        });
        unsafe { stream.startCaptureWithCompletionHandler(Some(&handler)) };
        started
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| "the system didn't answer".to_string())?
            .map_err(|problem| format!("{problem}; {PERMISSION}"))?;
        // The stream keeps its output, and with it the queue, until it's gone.
        Ok(stream)
    }

    pub fn start(queue: Queue) -> Result<Box<dyn FnOnce() + Send>, String> {
        let (ready, started) = mpsc::channel();
        let (stop, stopped) = mpsc::channel::<()>();
        std::thread::Builder::new()
            .name("campfire-sound-capture".into())
            .spawn(move || {
                let stream = match open(queue) {
                    Ok(stream) => {
                        let _ = ready.send(Ok(()));
                        stream
                    }
                    Err(problem) => {
                        let _ = ready.send(Err(problem));
                        return;
                    }
                };
                let _ = stopped.recv();
                unsafe { stream.stopCaptureWithCompletionHandler(None) };
            })
            .map_err(|e| e.to_string())?;
        started
            .recv()
            .unwrap_or_else(|_| Err("The sound capture stopped.".into()))?;
        Ok(Box::new(move || {
            let _ = stop.send(());
        }))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
mod system {
    use super::Queue;

    pub fn start(_queue: Queue) -> Result<Box<dyn FnOnce() + Send>, String> {
        Err("sound can't be shared from this system".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_queue_keeps_the_newest_second_in_whole_pairs() {
        let queue = Queue::default();
        push(&queue, (0..MAX_QUEUED + 3).map(|i| i as f32));
        let queue = queue.lock().unwrap();
        assert_eq!(queue.len(), MAX_QUEUED - 1);
        assert_eq!(queue.front(), Some(&4.0), "starts on a left sample");
    }
}
