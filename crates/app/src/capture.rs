//! Pictures of this computer's screen, for sharing in a call.
//!
//! On Wayland the system's own picker asks which screen or window to share
//! (the ScreenCast portal) and frames arrive over PipeWire; stopping closes
//! the portal session, so the desktop's "being shared" indicator goes away.
//! Elsewhere (X11, Windows, macOS) the person picks a screen in the app when
//! there's more than one, and it is captured a few times a second.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use image::RgbaImage;

/// How often a picture is taken where the screen has to be polled.
const POLL: Duration = Duration::from_millis(100);

type Slot = Arc<Mutex<Option<RgbaImage>>>;

fn put(slot: &Slot, picture: RgbaImage) {
    let (width, height) = picture.dimensions();
    if let Some(fitted) = campfire_voice::screen::fit(width, height, picture.into_raw()) {
        *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(fitted);
    }
}

pub enum Failure {
    /// The person closed the system's picker (Wayland only).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Cancelled,
    Problem(String),
}

/// A running capture; dropping it stops.
pub struct Capture {
    newest: Slot,
    stop: Box<dyn FnMut() + Send>,
}

impl Capture {
    /// Start capturing `screen` (from [`screens`]), or the main one. On
    /// Wayland this shows the system's picker instead and waits for the
    /// person, so call it away from the interface thread.
    pub fn start(screen: Option<u32>) -> Result<Self, Failure> {
        #[cfg(target_os = "linux")]
        if system_picker() {
            return wayland::start();
        }
        poll(screen)
    }

    /// Takes the newest picture, if there's one since last time.
    pub fn frames(&self) -> impl FnMut() -> Option<RgbaImage> + Send + 'static {
        let newest = self.newest.clone();
        move || newest.lock().unwrap_or_else(|p| p.into_inner()).take()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        (self.stop)();
    }
}

/// Whether the desktop asks what to share itself (Wayland's portal).
pub fn system_picker() -> bool {
    cfg!(target_os = "linux")
        && (std::env::var_os("WAYLAND_DISPLAY").is_some()
            || std::env::var("XDG_SESSION_TYPE").is_ok_and(|kind| kind == "wayland"))
}

/// A screen that could be shared, with a small picture of it.
pub struct ScreenChoice {
    pub id: u32,
    pub name: String,
    pub size: (u32, u32),
    pub main: bool,
    pub preview: Option<RgbaImage>,
}

/// The screens to choose from, main screen first.
pub fn screens() -> Vec<ScreenChoice> {
    let mut screens: Vec<ScreenChoice> = xcap::Monitor::all()
        .unwrap_or_default()
        .iter()
        .filter_map(|monitor| {
            let preview = monitor.capture_image().ok().map(|picture| {
                let height = (picture.height() * 320 / picture.width().max(1)).max(1);
                image::imageops::thumbnail(&picture, 320, height)
            });
            Some(ScreenChoice {
                id: monitor.id().ok()?,
                // Numbered below: names like "eDP-1" or "\\.\DISPLAY1"
                // mean little to most people.
                name: String::new(),
                size: (monitor.width().ok()?, monitor.height().ok()?),
                main: monitor.is_primary().unwrap_or(false),
                preview,
            })
        })
        .collect();
    screens.sort_by_key(|s| !s.main);
    for (index, screen) in screens.iter_mut().enumerate() {
        screen.name = format!("Screen {}", index + 1);
    }
    screens
}

/// The chosen screen, or the main one, or any.
fn find(screen: Option<u32>) -> Result<xcap::Monitor, Failure> {
    let monitors = xcap::Monitor::all().map_err(|e| Failure::Problem(e.to_string()))?;
    monitors
        .iter()
        .find(|m| screen.is_some() && m.id().ok() == screen)
        .or_else(|| monitors.iter().find(|m| m.is_primary().unwrap_or(false)))
        .or(monitors.first())
        .cloned()
        .ok_or_else(|| Failure::Problem("No screen found to share.".into()))
}

/// Take pictures of a screen on a timer.
fn poll(screen: Option<u32>) -> Result<Capture, Failure> {
    let newest = Slot::default();
    let stop = Arc::new(AtomicBool::new(false));
    let (ready, started) = std::sync::mpsc::channel();
    {
        let (newest, stop) = (newest.clone(), stop.clone());
        // A screen handle can't move between threads on Windows, so the
        // capture thread finds its own.
        std::thread::Builder::new()
            .name("campfire-capture".into())
            .spawn(move || {
                let monitor = match find(screen) {
                    Ok(monitor) => monitor,
                    Err(failure) => {
                        let _ = ready.send(Err(failure));
                        return;
                    }
                };
                // Fail now, not silently later, if pictures can't be taken.
                match monitor.capture_image() {
                    Ok(first) => {
                        put(&newest, first);
                        let _ = ready.send(Ok(()));
                    }
                    Err(e) => {
                        let problem = if cfg!(target_os = "macos") {
                            "Allow Campfire under System Settings → Privacy & Security → \
                             Screen Recording, then try again."
                                .to_string()
                        } else {
                            format!("The screen can't be captured: {e}")
                        };
                        let _ = ready.send(Err(Failure::Problem(problem)));
                        return;
                    }
                }
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(POLL);
                    if let Ok(picture) = monitor.capture_image() {
                        put(&newest, picture);
                    }
                }
            })
            .map_err(|e| Failure::Problem(e.to_string()))?;
    }
    started
        .recv()
        .unwrap_or_else(|_| Err(Failure::Problem("The screen capture stopped.".into())))?;
    Ok(Capture {
        newest,
        stop: Box::new(move || stop.store(true, Ordering::Relaxed)),
    })
}

#[cfg(target_os = "linux")]
mod wayland {
    use std::os::fd::OwnedFd;
    use std::sync::mpsc;
    use std::time::Instant;

    use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
    use pipewire::context::ContextRc;
    use pipewire::main_loop::MainLoopRc;
    use pipewire::properties::properties;
    use pipewire::spa::param::ParamType;
    use pipewire::spa::param::format::{FormatProperties, MediaSubtype, MediaType};
    use pipewire::spa::param::format_utils;
    use pipewire::spa::param::video::{VideoFormat, VideoInfoRaw};
    use pipewire::spa::pod::serialize::PodSerializer;
    use pipewire::spa::pod::{self, Pod};
    use pipewire::spa::utils::{Direction, Fraction, Rectangle, SpaTypes};
    use pipewire::stream::{StreamFlags, StreamRc};

    use super::*;

    /// Frames faster than this are skipped; the share sends ten a second.
    const MIN_GAP: Duration = Duration::from_millis(80);

    type Portal = (
        Screencast,
        ashpd::desktop::Session<Screencast>,
        u32,
        OwnedFd,
    );

    async fn ask() -> Result<Portal, Failure> {
        let problem = |e: ashpd::Error| Failure::Problem(e.to_string());
        let proxy = Screencast::new().await.map_err(problem)?;
        let session = proxy
            .create_session(Default::default())
            .await
            .map_err(problem)?;
        proxy
            .select_sources(
                &session,
                SelectSourcesOptions::default()
                    .set_cursor_mode(CursorMode::EMBEDDED)
                    .set_sources(SourceType::MONITOR | SourceType::WINDOW)
                    .set_multiple(false),
            )
            .await
            .map_err(problem)?;
        let streams = match proxy.start(&session, None, Default::default()).await {
            Ok(request) => match request.response() {
                Ok(streams) => streams,
                Err(ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled)) => {
                    let _ = session.close().await;
                    return Err(Failure::Cancelled);
                }
                Err(e) => return Err(problem(e)),
            },
            Err(e) => return Err(problem(e)),
        };
        let node = streams
            .streams()
            .first()
            .ok_or_else(|| Failure::Problem("Nothing was picked to share.".into()))?
            .pipe_wire_node_id();
        let fd = proxy
            .open_pipe_wire_remote(&session, Default::default())
            .await
            .map_err(problem)?;
        Ok((proxy, session, node, fd))
    }

    /// Copy a frame out, dropping any row padding and putting the colours
    /// in RGBA order.
    fn convert(
        bytes: &[u8],
        info: &VideoInfoRaw,
        offset: usize,
        stride: usize,
    ) -> Option<RgbaImage> {
        let size = info.size();
        let (width, height) = (size.width as usize, size.height as usize);
        let (bpp, swap) = match info.format() {
            VideoFormat::RGBA | VideoFormat::RGBx => (4, false),
            VideoFormat::BGRA | VideoFormat::BGRx => (4, true),
            VideoFormat::RGB => (3, false),
            VideoFormat::BGR => (3, true),
            _ => return None,
        };
        let stride = if stride == 0 { width * bpp } else { stride };
        if width == 0 || height == 0 || stride < width * bpp {
            return None;
        }
        let mut rgba = Vec::with_capacity(width * height * 4);
        for row in 0..height {
            let start = offset + row * stride;
            let line = bytes.get(start..start + width * bpp)?;
            for p in line.chunks_exact(bpp) {
                let (r, b) = if swap { (p[2], p[0]) } else { (p[0], p[2]) };
                rgba.extend_from_slice(&[r, p[1], b, 255]);
            }
        }
        RgbaImage::from_raw(width as u32, height as u32, rgba)
    }

    fn formats() -> Result<Vec<u8>, String> {
        let object = pod::object!(
            SpaTypes::ObjectParamFormat,
            ParamType::EnumFormat,
            pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
            pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
            pod::property!(
                FormatProperties::VideoFormat,
                Choice,
                Enum,
                Id,
                VideoFormat::BGRx,
                VideoFormat::BGRx,
                VideoFormat::BGRA,
                VideoFormat::RGBx,
                VideoFormat::RGBA,
                VideoFormat::RGB,
                VideoFormat::BGR,
            ),
            pod::property!(
                FormatProperties::VideoSize,
                Choice,
                Range,
                Rectangle,
                Rectangle {
                    width: 1920,
                    height: 1080
                },
                Rectangle {
                    width: 1,
                    height: 1
                },
                Rectangle {
                    width: 8192,
                    height: 8192
                }
            ),
            pod::property!(
                FormatProperties::VideoFramerate,
                Choice,
                Range,
                Fraction,
                Fraction { num: 10, denom: 1 },
                Fraction { num: 0, denom: 1 },
                Fraction { num: 60, denom: 1 }
            ),
        );
        PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &pod::Value::Object(object),
        )
        .map(|(cursor, _)| cursor.into_inner())
        .map_err(|e| format!("{e:?}"))
    }

    /// Run the PipeWire stream until `quit` says so.
    fn stream(
        fd: OwnedFd,
        node: u32,
        newest: Slot,
        quit: pipewire::channel::Receiver<()>,
        ready: &mpsc::Sender<Result<(), Failure>>,
    ) -> Result<(), String> {
        pipewire::init();
        let main_loop = MainLoopRc::new(None).map_err(|e| e.to_string())?;
        let context = ContextRc::new(&main_loop, None).map_err(|e| e.to_string())?;
        let core = context.connect_fd_rc(fd, None).map_err(|e| e.to_string())?;
        let stream = StreamRc::new(
            core,
            "Campfire screen share",
            properties! {
                *pipewire::keys::MEDIA_TYPE => "Video",
                *pipewire::keys::MEDIA_CATEGORY => "Capture",
                *pipewire::keys::MEDIA_ROLE => "Screen",
            },
        )
        .map_err(|e| e.to_string())?;
        let mut last = Instant::now() - MIN_GAP;
        let _listener = stream
            .add_local_listener_with_user_data(VideoInfoRaw::default())
            .param_changed(|_, info, id, param| {
                let Some(param) = param else { return };
                if id != ParamType::Format.as_raw() {
                    return;
                }
                if let Ok((MediaType::Video, MediaSubtype::Raw)) = format_utils::parse_format(param)
                {
                    let _ = info.parse(param);
                }
            })
            .process(move |stream, info| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                if last.elapsed() < MIN_GAP {
                    return;
                }
                let Some(data) = buffer.datas_mut().first_mut() else {
                    return;
                };
                let (offset, stride) = (data.chunk().offset() as usize, data.chunk().stride());
                let Some(bytes) = data.data() else { return };
                if let Some(picture) = convert(bytes, info, offset, stride.max(0) as usize) {
                    last = Instant::now();
                    put(&newest, picture);
                }
            })
            .register()
            .map_err(|e| e.to_string())?;
        let formats = formats()?;
        let mut params = [Pod::from_bytes(&formats).ok_or("bad format list")?];
        stream
            .connect(
                Direction::Input,
                Some(node),
                StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
                &mut params,
            )
            .map_err(|e| e.to_string())?;
        let _quit = quit.attach(main_loop.loop_(), {
            let main_loop = main_loop.clone();
            move |()| main_loop.quit()
        });
        let _ = ready.send(Ok(()));
        main_loop.run();
        let _ = stream.disconnect();
        Ok(())
    }

    pub fn start() -> Result<Capture, Failure> {
        let newest = Slot::default();
        let (ready, started) = mpsc::channel();
        let (quit, quit_receiver) = pipewire::channel::channel::<()>();
        {
            let newest = newest.clone();
            std::thread::Builder::new()
                .name("campfire-capture".into())
                .spawn(move || {
                    let (_proxy, session, node, fd) = match pollster::block_on(ask()) {
                        Ok(portal) => portal,
                        Err(failure) => {
                            let _ = ready.send(Err(failure));
                            return;
                        }
                    };
                    if let Err(problem) = stream(fd, node, newest, quit_receiver, &ready) {
                        let _ = ready.send(Err(Failure::Problem(problem)));
                    }
                    // Ends the share as far as the desktop is concerned.
                    let _ = pollster::block_on(session.close());
                })
                .map_err(|e| Failure::Problem(e.to_string()))?;
        }
        started
            .recv()
            .unwrap_or_else(|_| Err(Failure::Problem("The screen capture stopped.".into())))?;
        Ok(Capture {
            newest,
            stop: Box::new(move || {
                let _ = quit.send(());
            }),
        })
    }
}
