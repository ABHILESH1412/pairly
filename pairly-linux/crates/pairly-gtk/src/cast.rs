//! `pairly-gtk --cast <token-file> --quality "<long side> <short side> <fps> <kbit>"`: records
//! this PC's screen for a phone or another PC to watch.
//!
//! On wlroots-style desktops (Hyprland, Sway, …) the focused monitor is captured directly
//! (see [`crate::screencopy`]), with no question asked. Elsewhere the screen comes from the
//! desktop's ScreenCast portal: the first time, the desktop asks which screen to share; ticking
//! "remember" there gives a restore token, kept in `<token-file>`, so later sessions start
//! without asking. The video is encoded to H.264 (on the GPU when it can) and written on stdout
//! as messages `[kind u8][length u32 BE][payload]`:
//! - 1 started: `[width u32][height u32][x i32][y i32][w u32][h u32]`, the video size, then
//!   where the shared monitor is in the desktop (for placing the pointer); again whenever the
//!   video changes;
//! - 2 frame: `[flags u8][H.264 access unit]` (flag 1: key frame);
//! - 3 stopped: the reason, UTF-8;
//! - 4 sound: `[rate u32][channels u8][16-bit samples]`, what the PC is playing (PipeWire).
//!
//! It ends when stdin closes (or says `stop`), or the desktop ends the sharing. Other lines on
//! stdin, while it records: `key` asks for a key frame now (the viewer's link fell behind and
//! skipped frames), `quality <long side> <short side> <fps> <kbit>` for a video like that, and
//! `bitrate <kbit>` for the same video at that rate (the link can't keep up, or can again).

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use futures_util::StreamExt;
use gstreamer::prelude::*;
use zbus::Connection;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

const STARTED: u8 = 1;
const FRAME: u8 = 2;
const STOPPED: u8 = 3;
const AUDIO: u8 = 4;
/// What the speakers play, as plain 16-bit stereo.
const AUDIO_RATE: u32 = 48_000;

/// Frames between key frames, unless one is asked for: the viewer recovers from a lost one.
const KEY_FRAMES: u32 = 60;

/// Where the messages go: stdout, once the first is sent (a test puts itself here).
static OUT: Mutex<Option<Box<dyn Write + Send>>> = Mutex::new(None);

/// What the video should be (pairlyd picks it for the viewer's resolution and link): its longer
/// and shorter side at most, in pixels, and its frames and kilobits per second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quality {
    long: u32,
    short: u32,
    fps: u32,
    kbit: u32,
}

impl Quality {
    /// What a pairlyd from before there was a choice asks for.
    pub const LOCAL: Self = Self {
        long: 1920,
        short: 1080,
        fps: 30,
        kbit: 6000,
    };
    pub const INTERNET: Self = Self {
        long: 1280,
        short: 720,
        fps: 20,
        kbit: 1500,
    };

    /// `1920 1080 30 6000`
    pub fn parse(text: &str) -> Option<Self> {
        let numbers: Vec<u32> = text
            .split_whitespace()
            .map(str::parse)
            .collect::<Result<_, _>>()
            .ok()?;
        let &[long, short, fps, kbit] = numbers.as_slice() else {
            return None;
        };
        let sane = (64..=4096).contains(&short)
            && (short..=4096).contains(&long)
            && (1..=60).contains(&fps)
            && (100..=50_000).contains(&kbit);
        sane.then_some(Self {
            long,
            short,
            fps,
            kbit,
        })
    }

    /// The video's size for a `w`×`h` screen: shrunk to fit (never enlarged) in its shape,
    /// both sides a multiple of 8.
    fn size(self, (w, h): (u32, u32)) -> (u32, u32) {
        let (w, h) = (w.max(8), h.max(8));
        let (max_w, max_h) = if w >= h {
            (self.long, self.short)
        } else {
            (self.short, self.long)
        };
        let scale = (f64::from(max_w) / f64::from(w))
            .min(f64::from(max_h) / f64::from(h))
            .min(1.0);
        // The hair more is for a side that comes out whole: 1079.999… is 1080.
        let side = |full: u32| ((f64::from(full) * scale + 0.001) as u32 & !7).max(8);
        (side(w), side(h))
    }
}

fn send(kind: u8, payload: &[u8]) {
    let mut out = OUT.lock().unwrap_or_else(PoisonError::into_inner);
    let out = out.get_or_insert_with(|| Box::new(std::io::stdout()));
    let len = u32::try_from(payload.len()).unwrap_or(0).to_be_bytes();
    let ok = out
        .write_all(&[kind])
        .and_then(|()| out.write_all(&len))
        .and_then(|()| out.write_all(payload))
        .and_then(|()| out.flush());
    if ok.is_err() {
        // pairlyd went away.
        std::process::exit(0);
    }
}

fn stop(reason: &str) -> ! {
    send(STOPPED, reason.as_bytes());
    std::process::exit(0);
}

pub fn run(token_file: &str, quality: Quality) {
    if let Err(e) = gstreamer::init() {
        stop(&format!("GStreamer: {e}"));
    }
    match crate::screencopy::Capture::open() {
        Ok(capture) => direct(capture, quality),
        Err(why) => {
            eprintln!("pairly-gtk: no direct capture ({why}), asking the desktop");
            portal(token_file, quality);
        }
    }
}

/// Capture the monitor ourselves, as many times a second as the video has frames.
fn direct(mut capture: crate::screencopy::Capture, quality: Quality) {
    let (w, h) = (capture.width, capture.height);
    let flip = if capture.y_invert {
        "videoflip method=vertical-flip ! "
    } else {
        ""
    };
    let description = format!("appsrc name=src ! {flip}{}", encode(on_gpu()));
    let pipeline = match launch(&description) {
        Ok(p) => p,
        Err(e) => stop(&e),
    };
    let Some(src) = pipeline
        .by_name("src")
        .and_then(|e| e.downcast::<gstreamer_app::AppSrc>().ok())
    else {
        stop("no appsrc");
    };
    src.set_caps(Some(
        &gstreamer::Caps::builder("video/x-raw")
            .field("format", capture.format)
            .field("width", i32::try_from(w).unwrap_or(0))
            .field("height", i32::try_from(h).unwrap_or(0))
            .field("framerate", gstreamer::Fraction::new(30, 1))
            .build(),
    ));
    src.set_is_live(true);
    src.set_format(gstreamer::Format::Time);
    src.set_do_timestamp(true);
    let video = Video::start(&pipeline, (w, h), capture.position, capture.size, quality);
    start_audio();
    play(&pipeline, video.clone());

    let len = w as usize * h as usize * 4;
    loop {
        let begun = std::time::Instant::now();
        let mut pixels = vec![0_u8; len];
        if let Err(e) = capture.grab(&mut pixels) {
            stop(&e);
        }
        if src
            .push_buffer(gstreamer::Buffer::from_mut_slice(pixels))
            .is_err()
        {
            stop("the screen recording stopped");
        }
        let frame_time = std::time::Duration::from_secs(1) / video.fps.load(Ordering::Relaxed);
        if let Some(rest) = frame_time.checked_sub(begun.elapsed()) {
            std::thread::sleep(rest);
        }
    }
}

/// Record through the ScreenCast portal.
fn portal(token_file: &str, quality: Quality) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => stop(&format!("can't start: {e}")),
    };
    let stream = match runtime.block_on(open_screencast(PathBuf::from(token_file))) {
        Ok(s) => s,
        Err(e) => stop(&e),
    };
    let (w, h) = stream.size;
    let (w, h) = (u32::try_from(w).unwrap_or(0), u32::try_from(h).unwrap_or(0));
    let description = format!(
        "pipewiresrc fd={} path={} do-timestamp=true keepalive-time=500 always-copy=true ! {}",
        stream.fd.as_raw_fd(),
        stream.node,
        encode(on_gpu()),
    );
    let pipeline = match launch(&description) {
        Ok(p) => p,
        Err(e) => stop(&e),
    };
    let video = Video::start(&pipeline, (w, h), stream.position, stream.size, quality);
    start_audio();
    play(&pipeline, video);
    // The bus thread ends the process; `stream` (the portal session) lives until then.
    loop {
        std::thread::park();
    }
}

/// Start the pipeline; stdin closing (or "stop"), errors and the end of the stream end it.
fn play(pipeline: &gstreamer::Pipeline, video: Arc<Video>) {
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            match line.as_deref().map(str::trim) {
                Ok("stop") | Err(_) => break,
                Ok("key") => video.key_frame(),
                Ok(line) => {
                    if let Some(quality) = line.strip_prefix("quality ").and_then(Quality::parse) {
                        video.change(quality);
                    } else if let Some(kbit) = line.strip_prefix("bitrate ")
                        && let Ok(kbit) = kbit.parse::<u32>()
                    {
                        video.set_bitrate(kbit.clamp(100, 50_000));
                    }
                }
            }
        }
        stop("stopped on the phone");
    });
    if pipeline.set_state(gstreamer::State::Playing).is_err() {
        stop("the screen recording didn't start");
    }
    let bus = pipeline.bus().expect("a pipeline has a bus");
    std::thread::spawn(move || {
        for msg in bus.iter_timed(gstreamer::ClockTime::NONE) {
            match msg.view() {
                gstreamer::MessageView::Eos(_) => stop("the PC stopped sharing its screen"),
                gstreamer::MessageView::Error(e) => {
                    stop(&format!("screen recording failed: {}", e.error()))
                }
                _ => {}
            }
        }
    });
}

/// The shared monitor, as the portal gave it.
struct Stream {
    /// The portal ends the session when this connection closes: keep it while recording.
    _conn: Connection,
    fd: OwnedFd,
    node: u32,
    position: (i32, i32),
    size: (i32, i32),
}

/// The pipeline's tail: frames at the video's rate, scaled and encoded to H.264, each handed to
/// the appsink `out`. [`Video`] sets the rest up, and changes it while it runs.
fn encode(on_gpu: bool) -> String {
    let encoder = if on_gpu {
        // Pictures must reach the encoder through vapostproc, as NV12: handed over directly,
        // Intel's driver garbles the top of the picture at some sizes (1280×720 for one), and
        // it skews other formats at some widths. It scales on the GPU as well.
        format!(
            "video/x-raw,format=NV12 ! vapostproc ! capsfilter name=size \
             ! vah264enc name=encoder rate-control=cbr key-int-max={KEY_FRAMES} b-frames=0"
        )
    } else {
        // (The default scaling skips lines when it shrinks a lot, and small text with them.)
        format!(
            "videoscale add-borders=false method=bilinear2 ! capsfilter name=size \
             ! x264enc name=encoder tune=zerolatency speed-preset=ultrafast \
               key-int-max={KEY_FRAMES} vbv-buf-capacity=500"
        )
    };
    // The rate first: frames that won't be sent aren't converted either.
    format!(
        "videorate ! capsfilter name=rate ! videoconvert ! {encoder} \
         ! h264parse config-interval=-1 \
         ! video/x-h264,stream-format=byte-stream,alignment=au \
         ! appsink name=out emit-signals=true sync=false max-buffers=4 drop=true"
    )
}

/// Whether the GPU can encode; else it's done in software.
fn on_gpu() -> bool {
    ["vah264enc", "vapostproc"]
        .iter()
        .all(|name| gstreamer::ElementFactory::find(name).is_some())
}

fn launch(description: &str) -> Result<gstreamer::Pipeline, String> {
    gstreamer::parse::launch(description)
        .map_err(|e| format!("no screen encoder: {e}"))?
        .downcast::<gstreamer::Pipeline>()
        .map_err(|_| "not a pipeline".to_owned())
}

/// The video being recorded: what of it can change meanwhile, and what the viewer knows of it.
struct Video {
    /// The recorded screen's size.
    screen: (u32, u32),
    /// Where that monitor is in the desktop, as the end of a "started" message.
    monitor: Vec<u8>,
    /// The video's size as last told.
    told: Mutex<(u32, u32)>,
    /// How often to capture.
    fps: AtomicU32,
    rate: gstreamer::Element,
    size: gstreamer::Element,
    encoder: gstreamer::Element,
    sink: gstreamer_app::AppSink,
}

impl Video {
    /// Say the stream started, and send each frame from then on.
    fn start(
        pipeline: &gstreamer::Pipeline,
        screen: (u32, u32),
        position: (i32, i32),
        size: (i32, i32),
        quality: Quality,
    ) -> Arc<Self> {
        let part = |name| match pipeline.by_name(name) {
            Some(e) => e,
            None => stop(&format!("the recorder has no {name}")),
        };
        let Ok(sink) = part("out").downcast::<gstreamer_app::AppSink>() else {
            stop("no appsink");
        };
        let mut monitor = Vec::with_capacity(16);
        monitor.extend_from_slice(&position.0.to_be_bytes());
        monitor.extend_from_slice(&position.1.to_be_bytes());
        monitor.extend_from_slice(&u32::try_from(size.0).unwrap_or(0).to_be_bytes());
        monitor.extend_from_slice(&u32::try_from(size.1).unwrap_or(0).to_be_bytes());
        let video = Arc::new(Self {
            screen,
            monitor,
            told: Mutex::default(),
            fps: AtomicU32::new(quality.fps),
            rate: part("rate"),
            size: part("size"),
            encoder: part("encoder"),
            sink: sink.clone(),
        });
        video.set(quality);
        video.tell(&mut video.told(), quality.size(screen));

        let this = Arc::downgrade(&video);
        sink.set_callbacks(
            gstreamer_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gstreamer::FlowError::Eos)?;
                    if let Some(video) = this.upgrade() {
                        video.send(&sample);
                    }
                    Ok(gstreamer::FlowSuccess::Ok)
                })
                .build(),
        );
        video
    }

    fn told(&self) -> MutexGuard<'_, (u32, u32)> {
        self.told.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One encoded frame, after its size if that's new.
    fn send(&self, sample: &gstreamer::Sample) {
        let Some(buffer) = sample.buffer() else {
            return;
        };
        let Ok(map) = buffer.map_readable() else {
            return;
        };
        let side = |name| {
            let caps = sample.caps()?.structure(0)?;
            u32::try_from(caps.get::<i32>(name).ok()?).ok()
        };
        let mut told = self.told();
        if let (Some(w), Some(h)) = (side("width"), side("height"))
            && *told != (w, h)
        {
            self.tell(&mut told, (w, h));
        }
        let key = !buffer.flags().contains(gstreamer::BufferFlags::DELTA_UNIT);
        let mut payload = Vec::with_capacity(1 + map.len());
        payload.push(u8::from(key));
        payload.extend_from_slice(&map);
        send(FRAME, &payload);
    }

    /// "Started": the video's size from here on.
    fn tell(&self, told: &mut (u32, u32), size: (u32, u32)) {
        *told = size;
        let mut started = Vec::with_capacity(24);
        started.extend_from_slice(&size.0.to_be_bytes());
        started.extend_from_slice(&size.1.to_be_bytes());
        started.extend_from_slice(&self.monitor);
        send(STARTED, &started);
    }

    /// Another video from here on, while recording.
    fn change(&self, quality: Quality) {
        {
            // A new size is told when its first frame comes; the same one right away.
            let mut told = self.told();
            let size = quality.size(self.screen);
            if *told == size {
                self.tell(&mut told, size);
            }
        }
        self.set(quality);
        self.key_frame();
    }

    fn set(&self, quality: Quality) {
        let Quality { fps, kbit, .. } = quality;
        let (w, h) = quality.size(self.screen);
        let memory = if self.on_gpu() {
            "(memory:VAMemory)"
        } else {
            ""
        };
        for (filter, caps) in [
            (&self.rate, format!("video/x-raw,framerate={fps}/1")),
            (
                &self.size,
                format!(
                    "video/x-raw{memory},format=NV12,width={w},height={h},pixel-aspect-ratio=1/1"
                ),
            ),
        ] {
            match gstreamer::Caps::from_str(&caps) {
                Ok(caps) => filter.set_property("caps", caps),
                Err(e) => stop(&format!("{caps}: {e}")),
            }
        }
        self.set_bitrate(kbit);
        self.fps.store(fps, Ordering::Relaxed);
    }

    fn on_gpu(&self) -> bool {
        self.encoder.has_property("cpb-size")
    }

    fn set_bitrate(&self, kbit: u32) {
        self.encoder.set_property("bitrate", kbit);
        if self.on_gpu() {
            // A key frame takes half a second's bits at most: bigger ones would hold up those
            // after them on a slow link. (The software encoder's limit is in its description.)
            self.encoder.set_property("cpb-size", kbit / 2);
        }
    }

    /// Ask for a key frame now: travels up from the sink to the encoder.
    fn key_frame(&self) {
        let event = gstreamer::event::CustomUpstream::new(
            gstreamer::Structure::builder("GstForceKeyUnit")
                .field("all-headers", true)
                .build(),
        );
        self.sink.send_event(event);
    }
}

/// Record what this PC plays (the default output's monitor) alongside the picture. Without
/// PipeWire the picture goes on alone.
fn start_audio() {
    let description = format!(
        "pipewiresrc stream-properties=\"props,stream.capture.sink=true\" \
         ! audioconvert ! audioresample \
         ! audio/x-raw,format=S16LE,layout=interleaved,rate={AUDIO_RATE},channels=2 \
         ! appsink name=sound emit-signals=true sync=false max-buffers=8 drop=true"
    );
    let pipeline = match launch(&description) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("pairly-gtk --cast: no sound: {e}");
            return;
        }
    };
    let Some(sink) = pipeline
        .by_name("sound")
        .and_then(|e| e.downcast::<gstreamer_app::AppSink>().ok())
    else {
        return;
    };
    sink.set_callbacks(
        gstreamer_app::AppSinkCallbacks::builder()
            .new_sample(|sink| {
                let sample = sink.pull_sample().map_err(|_| gstreamer::FlowError::Eos)?;
                if let Some(buffer) = sample.buffer()
                    && let Ok(map) = buffer.map_readable()
                {
                    // Whole stereo samples, at most 16 KB a message.
                    for chunk in map.chunks(16 * 1024 / 4 * 4) {
                        let mut payload = Vec::with_capacity(5 + chunk.len());
                        payload.extend_from_slice(&AUDIO_RATE.to_be_bytes());
                        payload.push(2);
                        payload.extend_from_slice(chunk);
                        send(AUDIO, &payload);
                    }
                }
                Ok(gstreamer::FlowSuccess::Ok)
            })
            .build(),
    );
    if pipeline.set_state(gstreamer::State::Playing).is_err() {
        eprintln!("pairly-gtk --cast: the sound recording didn't start");
        return;
    }
    // Lives as long as the recorder.
    std::mem::forget(pipeline);
}

/// Ask the ScreenCast portal for one monitor (with the cursor), remembering the choice.
async fn open_screencast(token_file: PathBuf) -> Result<Stream, String> {
    let conn = Connection::session().await.map_err(|e| e.to_string())?;
    let portal = zbus::Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast",
    )
    .await
    .map_err(|e| format!("no screen-sharing portal: {e}"))?;

    let session: OwnedObjectPath = {
        let results = request(&conn, "CreateSession", |token| {
            let options: HashMap<&str, Value<'_>> = HashMap::from([
                ("handle_token", Value::from(token)),
                ("session_handle_token", Value::from("pairly_cast")),
            ]);
            let portal = &portal;
            async move { portal.call_method("CreateSession", &(options,)).await }
        })
        .await?;
        let path: String = results
            .get("session_handle")
            .and_then(|v| String::try_from(v.clone()).ok())
            .ok_or("the portal made no session")?;
        OwnedObjectPath::try_from(path).map_err(|e| e.to_string())?
    };

    let restore = std::fs::read_to_string(&token_file).unwrap_or_default();
    request(&conn, "SelectSources", |token| {
        let mut options: HashMap<&str, Value<'_>> = HashMap::from([
            ("handle_token", Value::from(token)),
            ("types", Value::from(1_u32)), // monitors
            ("multiple", Value::from(false)),
            ("cursor_mode", Value::from(2_u32)), // the pointer drawn into the video
            ("persist_mode", Value::from(2_u32)), // remember until revoked
        ]);
        if !restore.trim().is_empty() {
            options.insert("restore_token", Value::from(restore.trim()));
        }
        let (portal, session) = (&portal, &session);
        async move {
            portal
                .call_method("SelectSources", &(session, options))
                .await
        }
    })
    .await?;

    let results = request(&conn, "Start", |token| {
        let options: HashMap<&str, Value<'_>> =
            HashMap::from([("handle_token", Value::from(token))]);
        let (portal, session) = (&portal, &session);
        async move { portal.call_method("Start", &(session, "", options)).await }
    })
    .await?;
    if let Some(token) = results
        .get("restore_token")
        .and_then(|v| String::try_from(v.clone()).ok())
    {
        let _ = std::fs::write(&token_file, token);
    }
    type Streams = Vec<(u32, HashMap<String, OwnedValue>)>;
    let streams: Streams = results
        .get("streams")
        .and_then(|v| Streams::try_from(v.clone()).ok())
        .ok_or("no screen was chosen")?;
    let (node, props) = streams.into_iter().next().ok_or("no screen was chosen")?;
    let pair = |key: &str| {
        props
            .get(key)
            .and_then(|v| <(i32, i32)>::try_from(v.clone()).ok())
    };
    let size = pair("size").ok_or("the portal didn't say the screen's size")?;
    let position = pair("position").unwrap_or((0, 0));

    let reply = portal
        .call_method(
            "OpenPipeWireRemote",
            &(&session, HashMap::<&str, Value<'_>>::new()),
        )
        .await
        .map_err(|e| e.to_string())?;
    let fd: zbus::zvariant::OwnedFd = reply.body().deserialize().map_err(|e| e.to_string())?;
    Ok(Stream {
        _conn: conn,
        fd: fd.into(),
        node,
        position,
        size,
    })
}

/// Call a portal method that answers through a Request object, and wait for the answer.
async fn request<F, Fut>(
    conn: &Connection,
    what: &str,
    call: F,
) -> Result<HashMap<String, OwnedValue>, String>
where
    F: FnOnce(&'static str) -> Fut,
    Fut: std::future::Future<Output = zbus::Result<zbus::Message>>,
{
    // The Request's path is known in advance; listen before calling, so the answer can't be
    // missed.
    static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let token: &'static str = Box::leak(format!("pairly{n}").into_boxed_str());
    let sender = conn
        .unique_name()
        .ok_or("no bus name")?
        .trim_start_matches(':')
        .replace('.', "_");
    let path = format!("/org/freedesktop/portal/desktop/request/{sender}/{token}");
    let request = zbus::Proxy::new(
        conn,
        "org.freedesktop.portal.Desktop",
        ObjectPath::try_from(path).map_err(|e| e.to_string())?,
        "org.freedesktop.portal.Request",
    )
    .await
    .map_err(|e| e.to_string())?;
    let mut responses = request
        .receive_signal("Response")
        .await
        .map_err(|e| e.to_string())?;
    call(token).await.map_err(|e| format!("{what}: {e}"))?;
    let msg = responses.next().await.ok_or("the portal went away")?;
    let (code, results): (u32, HashMap<String, OwnedValue>) =
        msg.body().deserialize().map_err(|e| e.to_string())?;
    match code {
        0 => Ok(results),
        1 => Err("screen sharing was declined on the PC".into()),
        _ => Err(format!("the portal refused {what}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qualities_are_read_and_checked() {
        let q = Quality::parse("1920 1080 30 6000");
        assert_eq!(q, Some(Quality::LOCAL));
        for bad in [
            "",
            "1080",
            "1920 1080 30",
            "1920 1080 30 6000 1",
            "1080 1920 30 6000",
            "1920 1080 0 6000",
            "1920 1080 30 -1",
            "99999 1080 30 6000",
        ] {
            assert_eq!(Quality::parse(bad), None, "{bad:?}");
        }
    }

    /// As `pairly_plugins::screen::Quality::fit` has it.
    #[test]
    fn the_video_fits_and_keeps_its_shape() {
        let q = Quality::LOCAL;
        assert_eq!(q.size((1920, 1080)), (1920, 1080));
        assert_eq!(q.size((3840, 2160)), (1920, 1080));
        assert_eq!(q.size((1920, 1200)), (1728, 1080));
        assert_eq!(q.size((1200, 1920)), (1080, 1728));
        assert_eq!(q.size((1366, 768)), (1360, 768));
        assert_eq!(q.size((0, 0)), (8, 8));
        let q = Quality::INTERNET;
        assert_eq!(q.size((1920, 1080)), (1280, 720));
        assert_eq!(q.size((2560, 1440)), (1280, 720));
        assert_eq!(q.size((1080, 1920)), (720, 1280));
        assert_eq!(q.size((1024, 600)), (1024, 600));
        let q = Quality::parse("854 480 20 1000").expect("a quality");
        assert_eq!(q.size((1920, 1080)), (848, 480));
    }

    /// What was sent, for looking at.
    #[derive(Clone, Default)]
    struct Sent(Arc<Mutex<Vec<u8>>>);

    impl Write for Sent {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("lock").extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Sent {
        /// The messages: kind and payload.
        fn messages(&self) -> Vec<(u8, Vec<u8>)> {
            let sent = self.0.lock().expect("lock");
            let (mut rest, mut messages) = (sent.as_slice(), Vec::new());
            while let Some((head, body)) = rest.split_first_chunk::<5>() {
                let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
                let (payload, next) = body.split_at(len);
                messages.push((head[0], payload.to_vec()));
                rest = next;
            }
            messages
        }
    }

    /// Record a made-up picture (never the screen), its video changing on the way.
    fn record(on_gpu: bool) {
        let sent = Sent::default();
        *OUT.lock().expect("lock") = Some(Box::new(sent.clone()));
        let description = format!(
            "videotestsrc is-live=true pattern=ball ! timeoverlay font-desc=\"Sans 60\" ! queue \
             ! video/x-raw,width=1920,height=1080,framerate=30/1 ! {}",
            encode(on_gpu)
        );
        let pipeline = launch(&description).expect("a pipeline");
        let steps = [
            ("1920 1080 30 6000", (1920, 1080)),
            ("1920 1080 30 4000", (1920, 1080)),
            ("1280 720 30 2500", (1280, 720)),
            ("854 480 20 1000", (848, 480)),
            ("640 360 20 600", (640, 360)),
            ("1920 1080 30 4000", (1920, 1080)),
        ];
        let quality = |text| Quality::parse(text).expect("a quality");
        let first = quality(steps[0].0);
        let video = Video::start(&pipeline, (1920, 1080), (10, 20), (1920, 1080), first);
        pipeline
            .set_state(gstreamer::State::Playing)
            .expect("playing");
        for (i, (step, _)) in steps.iter().enumerate() {
            if i > 0 {
                video.change(quality(step));
            }
            std::thread::sleep(std::time::Duration::from_millis(1200));
        }
        // Only the bitrate: the video goes on, without a new "started" or key frame.
        let before = sent.messages().len();
        video.set_bitrate(1000);
        std::thread::sleep(std::time::Duration::from_millis(1200));
        pipeline.set_state(gstreamer::State::Null).expect("stopped");

        let mut messages = sent.messages();
        let lighter = messages.split_off(before);
        assert!(lighter.iter().all(|(kind, _)| *kind == FRAME));
        let total: usize = lighter.iter().map(|(_, body)| body.len()).sum();
        println!(
            "lighter: {} frames, {} kbit/s",
            lighter.len(),
            total * 8 / 1200
        );
        let parts: Vec<&[(u8, Vec<u8>)]> =
            messages.chunk_by(|_, (kind, _)| *kind != STARTED).collect();
        assert_eq!(parts.len(), steps.len(), "one \"started\" for each");
        for (i, (part, (step, (w, h)))) in parts.iter().zip(steps).enumerate() {
            let started = [w, h, 10, 20, 1920_u32, 1080]
                .map(u32::to_be_bytes)
                .concat();
            assert_eq!((part[0].0, &part[0].1), (STARTED, &started), "{step}");
            assert!(part[1..].iter().all(|(kind, _)| *kind == FRAME));
            let frames: Vec<&[u8]> = part[1..].iter().map(|(_, body)| &body[..]).collect();
            // After a change that keeps the size, the first ones may still be old: they're
            // skipped until the key frame (see `ScreenPlugin::started`).
            let key = frames.iter().position(|f| f[0] == 1).expect("a key frame");
            assert!(key <= if i == 1 { 5 } else { 0 }, "{step}: after {key}");
            let total: usize = frames.iter().map(|f| f.len()).sum();
            println!(
                "{} {step}: {} frames, {} kbit/s, the largest {} KB",
                if on_gpu { "GPU" } else { "software" },
                frames.len(),
                total * 8 / 1200,
                frames.iter().map(|f| f.len()).max().unwrap_or(0) / 1024,
            );
        }
    }

    /// `cargo test -p pairly-gtk -- --ignored --nocapture`
    #[test]
    #[ignore = "needs GStreamer's H.264 encoders"]
    fn the_video_changes_while_it_records() {
        gstreamer::init().expect("GStreamer");
        record(false);
        if on_gpu() {
            record(true);
        }
    }
}
