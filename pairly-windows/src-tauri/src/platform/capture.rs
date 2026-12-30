//! Recording this PC's main screen for another device to watch: Windows' desktop duplication
//! hands over each new picture of the screen (from the graphics card), which is shrunk to the
//! resolution the viewer wants (see [`Quality`]), has the pointer drawn in, and is encoded to
//! H.264 (OpenH264, tuned for screen content). Nothing is sent while the screen doesn't change,
//! apart from one picture a second so the viewer knows it's still there.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use pairly_plugins::screen::Quality;

pub enum Event {
    /// The video's size, at the start and whenever it changes or the viewer asked again: what
    /// follows goes on from a key frame. Returning false stops the recording.
    Started { width: u32, height: u32 },
    /// One H.264 access unit (Annex B); returning true asks for a key frame next.
    Frame { data: Vec<u8>, key: bool },
    /// The recording ended (the screen went away, or it failed).
    Stopped(String),
}

pub type OnEvent = Box<dyn Fn(Event) -> bool + Send>;

/// Why a recording ended without failing.
#[derive(Debug, PartialEq, Eq)]
pub enum End {
    Stopped,
    /// The PC was locked or unlocked (or, for the lock screen's helper, another desktop came
    /// on screen): it goes on from the other source.
    Switch,
}

/// The video the viewer wants. It can ask again while the recording runs.
pub struct Wanted(Mutex<(Quality, u32)>);

impl Wanted {
    pub fn new(quality: Quality) -> Self {
        Self(Mutex::new((quality, 0)))
    }

    /// Its quality, and how many times it asked again.
    pub fn get(&self) -> (Quality, u32) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change(&self, quality: Quality) {
        let mut wanted = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *wanted = (quality, wanted.1 + 1);
    }

    /// The link takes this much at the moment: the same video goes on, with that.
    pub fn set_bitrate(&self, kbit: u32) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).0.kbit = kbit;
    }
}

/// What the viewer was last told about the video, whichever source it came from: its size, and
/// which request that answered.
#[derive(Debug, Default, Clone, Copy)]
pub struct Size(Option<(u32, u32, u32)>);

impl Size {
    /// Tell the viewer the size, unless it was told already. `asked`: see [`Wanted::get`].
    /// False: it doesn't want the video.
    pub fn agree(&mut self, width: u32, height: u32, asked: u32, on_event: &OnEvent) -> bool {
        let told = self.0.replace((width, height, asked));
        told == self.0 || on_event(Event::Started { width, height })
    }
}

/// A monitor on the desktop: (x, y, width, height) in pixels.
type Monitor = (i32, i32, u32, u32);

pub struct Recording {
    stop: Arc<AtomicBool>,
    wanted: Arc<Wanted>,
    monitor: Arc<Mutex<Monitor>>,
}

impl Recording {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    /// The viewer asked again: go on with this quality, after telling it the size once more.
    pub fn change(&self, quality: Quality) {
        self.wanted.change(quality);
    }

    /// The recorded monitor.
    pub fn monitor(&self) -> Monitor {
        *self.monitor.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Scale a BGRA picture (`sw` × `sh`, rows `pitch` bytes apart) to `ow` × `oh` into `out`
/// (tightly packed), averaging the pixels each output pixel covers, so text stays readable.
pub fn scale_bgra(src: &[u8], pitch: usize, sw: u32, sh: u32, out: &mut [u8], ow: u32, oh: u32) {
    let (sw, sh, ow, oh) = (sw as usize, sh as usize, ow as usize, oh as usize);
    if (sw, sh) == (ow, oh) {
        for y in 0..oh {
            out[y * ow * 4..(y + 1) * ow * 4].copy_from_slice(&src[y * pitch..y * pitch + ow * 4]);
        }
        return;
    }
    // The source columns (and rows) each output pixel covers: [start, end).
    let span = |i: usize, s: usize, o: usize| {
        let a = i * s / o;
        (a, ((i + 1) * s / o).max(a + 1).min(s))
    };
    let cols: Vec<(usize, usize)> = (0..ow).map(|x| span(x, sw, ow)).collect();
    for y in 0..oh {
        let (y0, y1) = span(y, sh, oh);
        for (x, &(x0, x1)) in cols.iter().enumerate() {
            let mut sum = [0u32; 4];
            for sy in y0..y1 {
                let row = sy * pitch;
                for sx in x0..x1 {
                    let p = row + sx * 4;
                    for c in 0..4 {
                        sum[c] += u32::from(src[p + c]);
                    }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            let o = (y * ow + x) * 4;
            for c in 0..4 {
                out[o + c] = (sum[c] / n) as u8;
            }
        }
    }
}

/// Draw the pointer (a white dot with a dark ring) at (x, y) in a BGRA picture.
pub fn draw_pointer(buf: &mut [u8], w: u32, h: u32, x: i32, y: i32, radius: i32) {
    for dy in -radius - 2..=radius + 2 {
        for dx in -radius - 2..=radius + 2 {
            let (px, py) = (x + dx, y + dy);
            if px < 0 || py < 0 || px >= w as i32 || py >= h as i32 {
                continue;
            }
            let d2 = dx * dx + dy * dy;
            let color = if d2 <= radius * radius {
                [255, 255, 255]
            } else if d2 <= (radius + 2) * (radius + 2) {
                [20, 20, 20]
            } else {
                continue;
            };
            let o = (py as usize * w as usize + px as usize) * 4;
            buf[o..o + 3].copy_from_slice(&color);
        }
    }
}

struct Encoder {
    inner: openh264::encoder::Encoder,
    yuv: openh264::formats::YUVBuffer,
    width: u32,
    height: u32,
    kbit: u32,
}

impl Encoder {
    /// For pictures of `width` × `height`, at the quality's bitrate and frame rate.
    fn new(width: u32, height: u32, quality: &Quality) -> anyhow::Result<Self> {
        use openh264::encoder::{
            BitRate, EncoderConfig, FrameRate, IntraFramePeriod, QpRange, RateControlMode,
            UsageType,
        };
        let config = EncoderConfig::new()
            .usage_type(UsageType::ScreenContentRealTime)
            .bitrate(BitRate::from_bps(quality.kbit * 1000))
            .rate_control_mode(RateControlMode::Bitrate)
            // For screens it would keep to 26–35 by itself: a film then takes several times the
            // bitrate, and a page gets no sharper even with bits to spare.
            .qp(QpRange::new(18, 48))
            .max_frame_rate(FrameRate::from_hz(quality.fps as f32))
            // A key frame every few seconds, so a lost picture doesn't linger.
            .intra_frame_period(IntraFramePeriod::from_num_frames(150))
            .skip_frames(false);
        let inner = openh264::encoder::Encoder::with_api_config(
            openh264::OpenH264API::from_source(),
            config,
        )?;
        Ok(Self {
            inner,
            yuv: openh264::formats::YUVBuffer::new(width as usize, height as usize),
            width,
            height,
            kbit: quality.kbit,
        })
    }

    /// Go on at another bitrate. The video needs no key frame for that, but the encoder must
    /// have made its first one.
    fn set_bitrate(&mut self, kbit: u32) {
        use openh264_sys2::{
            ENCODER_OPTION_BITRATE, ENCODER_OPTION_MAX_BITRATE, SBitrateInfo, SPATIAL_LAYER_0,
        };
        if kbit == self.kbit {
            return;
        }
        let mut rate = SBitrateInfo {
            iLayer: SPATIAL_LAYER_0,
            iBitrate: i32::try_from(kbit.saturating_mul(1000)).unwrap_or(i32::MAX),
        };
        // It takes no bitrate above its limit, so that goes first on the way up.
        let mut options = [ENCODER_OPTION_MAX_BITRATE, ENCODER_OPTION_BITRATE];
        if kbit < self.kbit {
            options.reverse();
        }
        // SAFETY: both options take this structure, and only read it.
        let set = options.map(|option| unsafe {
            self.inner
                .raw_api()
                .set_option(option, (&raw mut rate).cast())
        });
        if set == [0, 0] {
            self.kbit = kbit;
        }
    }

    /// Encode one BGRA picture; (access unit, key frame), or None if the encoder skipped it.
    fn encode(&mut self, bgra: &[u8], key: bool) -> anyhow::Result<Option<(Vec<u8>, bool)>> {
        use openh264::encoder::FrameType;
        use openh264::formats::BgraSliceU8;
        self.yuv.read_bgra8(BgraSliceU8::new(
            bgra,
            (self.width as usize, self.height as usize),
        ));
        if key {
            self.inner.force_intra_frame();
        }
        let stream = self.inner.encode(&self.yuv)?;
        let is_key = matches!(stream.frame_type(), FrameType::IDR | FrameType::I);
        let data = stream.to_vec();
        Ok((!data.is_empty()).then_some((data, is_key)))
    }
}

/// Start recording the main screen; events go to `on_event` from the recording's own thread.
pub fn start(wanted: Arc<Wanted>, on_event: OnEvent) -> anyhow::Result<Recording> {
    let recording = Recording {
        stop: Arc::default(),
        wanted,
        monitor: Arc::new(Mutex::new(imp::main_monitor()?)),
    };
    let flag = recording.stop.clone();
    let (wanted, monitor) = (recording.wanted.clone(), recording.monitor.clone());
    std::thread::Builder::new()
        .name("pairly-cast".into())
        .spawn(move || {
            imp::stay_on(true);
            let result = follow(&flag, &on_event, &wanted, &monitor);
            imp::stay_on(false);
            let reason = match result {
                Ok(()) => "the screen sharing ended".to_owned(),
                Err(e) => {
                    tracing::warn!(error = %e, "screen recording failed");
                    format!("the screen recording failed: {e}")
                }
            };
            if !flag.load(Ordering::SeqCst) {
                on_event(Event::Stopped(reason));
            }
        })?;
    Ok(recording)
}

/// Record the user's desktop, or the lock screen while the PC is locked, through both.
fn follow(
    stop: &AtomicBool,
    on_event: &OnEvent,
    wanted: &Wanted,
    monitor: &Mutex<Monitor>,
) -> anyhow::Result<()> {
    use crate::locked;
    // Unlocking: the user's desktop may take a moment to be there again.
    const SETTLE: Duration = Duration::from_secs(5);
    // An administrator prompt closes itself after two minutes.
    const PROMPT: Duration = Duration::from_secs(180);
    let mut size = Size::default();
    let mut switched: Option<Instant> = None;
    while !stop.load(Ordering::SeqCst) {
        let locked = locked::locked();
        tracing::info!(locked, "recording the screen");
        // Its resolution may be another one by now.
        if let Ok(now) = imp::main_monitor() {
            *monitor.lock().unwrap_or_else(PoisonError::into_inner) = now;
        }
        let result = if locked {
            locked::record(stop, on_event, wanted, &mut size)
        } else {
            imp::record(stop, on_event, wanted, &mut size, locked::locked)
        };
        match result {
            Ok(End::Stopped) => break,
            Ok(End::Switch) => switched = Some(Instant::now()),
            // It fails when the PC is locked: that's a switch, seen a little late.
            Err(_) if locked::locked() != locked => switched = Some(Instant::now()),
            Err(e) if !locked && switched.is_some_and(|at| at.elapsed() < SETTLE) => {
                tracing::debug!(error = %e, "the desktop isn't back yet");
            }
            // An administrator prompt: the picture stands still until it's answered at the PC.
            Err(_) if !locked && locked::protected_page() => {
                tracing::info!("a protected Windows page is open: the screen sharing waits");
                let begun = Instant::now();
                while locked::protected_page() && !locked::locked() && !stop.load(Ordering::SeqCst)
                {
                    anyhow::ensure!(
                        begun.elapsed() < PROMPT,
                        "Windows shows a page that can't be shared"
                    );
                    std::thread::sleep(Duration::from_millis(200));
                }
                switched = Some(Instant::now());
            }
            Err(e) => return Err(e),
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Ok(())
}

/// The lock screen's helper: record the desktop this thread is on until another comes on screen.
#[cfg(windows)]
pub fn record_desktop(
    stop: &AtomicBool,
    on_event: &OnEvent,
    wanted: &Wanted,
    size: &mut Size,
) -> anyhow::Result<End> {
    imp::record(
        stop,
        on_event,
        wanted,
        size,
        crate::locked::input_desktop_moved,
    )
}

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{HMODULE, POINT};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
        D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT,
        DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
        IDXGIOutputDuplication, IDXGIResource,
    };
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC,
        CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP, HDC, HGDIOBJ,
        ReleaseDC, SRCCOPY, SelectObject,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN,
    };
    use windows::core::Interface;

    use super::{Encoder, End, Event, OnEvent, Size, Wanted, draw_pointer, scale_bgra};

    /// Keep the display on while it's being watched (for the calling thread).
    pub fn stay_on(on: bool) {
        use windows::Win32::System::Power::{
            ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
        };
        let state = if on {
            ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED
        } else {
            ES_CONTINUOUS
        };
        // SAFETY: a plain setting of this thread.
        unsafe { SetThreadExecutionState(state) };
    }

    /// The longest gap between pictures sent while the screen is still.
    const KEEP_ALIVE: Duration = Duration::from_secs(1);
    /// A key frame at least this often, so a viewer that joins (or loses a picture) is never
    /// left waiting: the phone shows nothing until one arrives, and a still screen sends few
    /// frames. More often just after starting, while the phone is still setting up its decoder
    /// (frames before that are dropped).
    const KEY_EVERY: Duration = Duration::from_secs(2);
    const KEY_EVERY_AT_START: Duration = Duration::from_millis(500);
    const START: Duration = Duration::from_secs(4);
    /// How often to look whether another desktop (the lock screen) took over.
    const LOOK_EVERY: Duration = Duration::from_millis(250);
    /// Screen copies without duplication: about 15 a second.
    const GDI_GAP: Duration = Duration::from_millis(66);

    /// The adapter and output showing the main screen (the one at the desktop's origin).
    fn find_output() -> anyhow::Result<(IDXGIAdapter1, IDXGIOutput)> {
        // SAFETY: plain COM factory creation.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
        let mut first = None;
        for a in 0.. {
            // SAFETY: enumerating until DXGI_ERROR_NOT_FOUND.
            let adapter = match unsafe { factory.EnumAdapters1(a) } {
                Ok(a) => a,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(e.into()),
            };
            for o in 0.. {
                // SAFETY: as above.
                let output = match unsafe { adapter.EnumOutputs(o) } {
                    Ok(o) => o,
                    Err(_) => break,
                };
                // SAFETY: a plain getter.
                let desc = unsafe { output.GetDesc()? };
                if !desc.AttachedToDesktop.as_bool() {
                    continue;
                }
                let r = desc.DesktopCoordinates;
                if r.left == 0 && r.top == 0 {
                    return Ok((adapter, output));
                }
                if first.is_none() {
                    first = Some((adapter.clone(), output));
                }
            }
        }
        first.ok_or_else(|| anyhow::anyhow!("no screen to record"))
    }

    pub fn main_monitor() -> anyhow::Result<(i32, i32, u32, u32)> {
        if let Ok((_, output)) = find_output() {
            // SAFETY: a plain getter.
            let r = unsafe { output.GetDesc()? }.DesktopCoordinates;
            return Ok((
                r.left,
                r.top,
                (r.right - r.left).max(1) as u32,
                (r.bottom - r.top).max(1) as u32,
            ));
        }
        // SAFETY: plain getters; the main screen is at the desktop's origin.
        let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        anyhow::ensure!(w > 0 && h > 0, "no screen to record");
        Ok((0, 0, w as u32, h as u32))
    }

    /// Plain screen copies (GDI), where desktop duplication isn't available: laptops whose
    /// screen hangs off one graphics chip while apps run on the other, some remote sessions.
    /// Slower, so a few frames fewer a second; a change is spotted by comparing samples.
    struct Gdi {
        screen: HDC,
        memory: HDC,
        bitmap: HBITMAP,
        old: HGDIOBJ,
        bits: *const u8,
        width: u32,
        height: u32,
        origin: (i32, i32),
        last_sample: u64,
        last_grab: Instant,
    }

    impl Gdi {
        fn open() -> anyhow::Result<Self> {
            let (x, y, width, height) = main_monitor()?;
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    // Negative: rows top to bottom.
                    biHeight: -(height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            // SAFETY: the DCs and bitmap are released in Drop; `bits` lives as long as `bitmap`.
            unsafe {
                let screen = GetDC(None);
                anyhow::ensure!(!screen.is_invalid(), "can't read the screen");
                let memory = CreateCompatibleDC(Some(screen));
                let mut bits = std::ptr::null_mut();
                let bitmap =
                    match CreateDIBSection(Some(screen), &info, DIB_RGB_COLORS, &mut bits, None, 0)
                    {
                        Ok(b) => b,
                        Err(e) => {
                            let _ = DeleteDC(memory);
                            ReleaseDC(None, screen);
                            return Err(e.into());
                        }
                    };
                let old = SelectObject(memory, bitmap.into());
                Ok(Self {
                    screen,
                    memory,
                    bitmap,
                    old,
                    bits: bits.cast(),
                    width,
                    height,
                    origin: (x, y),
                    last_sample: 0,
                    last_grab: Instant::now() - GDI_GAP,
                })
            }
        }

        /// Copy the screen (at most every [`GDI_GAP`]); true if it changed.
        fn next(&mut self) -> windows::core::Result<bool> {
            let wait = GDI_GAP.saturating_sub(self.last_grab.elapsed());
            std::thread::sleep(wait);
            self.last_grab = Instant::now();
            // SAFETY: valid DCs of the right size.
            unsafe {
                BitBlt(
                    self.memory,
                    0,
                    0,
                    self.width as i32,
                    self.height as i32,
                    Some(self.screen),
                    self.origin.0,
                    self.origin.1,
                    SRCCOPY | CAPTUREBLT,
                )?;
            }
            let sample = self.with_pixels(|px, _| {
                use std::hash::{Hash, Hasher};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                // Every 61st pixel: cheap, and catches any change bigger than a few pixels.
                px.chunks(4 * 61)
                    .for_each(|c| c[..4.min(c.len())].hash(&mut h));
                h.finish()
            });
            let fresh = sample != self.last_sample;
            self.last_sample = sample;
            Ok(fresh)
        }

        fn with_pixels<R>(&self, f: impl FnOnce(&[u8], usize) -> R) -> R {
            let pitch = self.width as usize * 4;
            // SAFETY: the DIB section holds `width * height` 32-bit pixels while `bitmap` lives.
            let px = unsafe { std::slice::from_raw_parts(self.bits, pitch * self.height as usize) };
            f(px, pitch)
        }
    }

    impl Drop for Gdi {
        fn drop(&mut self) {
            // SAFETY: created in `open`, released once.
            unsafe {
                SelectObject(self.memory, self.old);
                let _ = DeleteObject(self.bitmap.into());
                let _ = DeleteDC(self.memory);
                ReleaseDC(None, self.screen);
            }
        }
    }

    /// Where pictures of the screen come from.
    enum Source {
        Duplication(Capture),
        Gdi(Gdi),
    }

    impl Source {
        fn open() -> anyhow::Result<Self> {
            match open() {
                Ok(c) => Ok(Self::Duplication(c)),
                Err(e) => {
                    tracing::info!(error = %e, "no desktop duplication here: copying the screen instead");
                    Ok(Self::Gdi(Gdi::open()?))
                }
            }
        }

        fn size(&self) -> (u32, u32) {
            match self {
                Self::Duplication(c) => (c.width, c.height),
                Self::Gdi(g) => (g.width, g.height),
            }
        }

        fn origin(&self) -> (i32, i32) {
            match self {
                Self::Duplication(c) => c.origin,
                Self::Gdi(g) => g.origin,
            }
        }

        fn next(&mut self) -> windows::core::Result<bool> {
            match self {
                Self::Duplication(c) => c.next(50),
                Self::Gdi(g) => g.next(),
            }
        }

        fn read<R>(&self, f: impl FnOnce(&[u8], usize) -> R) -> windows::core::Result<R> {
            match self {
                Self::Duplication(c) => c.read(f),
                Self::Gdi(g) => Ok(g.with_pixels(f)),
            }
        }
    }

    struct Capture {
        /// Kept alive with the duplication made on it.
        _device: ID3D11Device,
        context: ID3D11DeviceContext,
        dup: IDXGIOutputDuplication,
        staging: ID3D11Texture2D,
        width: u32,
        height: u32,
        origin: (i32, i32),
    }

    fn open() -> anyhow::Result<Capture> {
        let (adapter, output) = find_output()?;
        let mut device = None;
        let mut context = None;
        // SAFETY: out-parameters for a new device on the screen's adapter.
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
        }
        let device: ID3D11Device = device.ok_or_else(|| anyhow::anyhow!("no Direct3D device"))?;
        let context = context.ok_or_else(|| anyhow::anyhow!("no Direct3D context"))?;
        let output1: IDXGIOutput1 = output.cast()?;
        // SAFETY: the device belongs to the output's adapter.
        let dup = unsafe { output1.DuplicateOutput(&device)? };
        // SAFETY: plain getters.
        let mode = unsafe { dup.GetDesc() }.ModeDesc;
        let origin = unsafe { output.GetDesc()? }.DesktopCoordinates;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: mode.Width,
            Height: mode.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging = None;
        // SAFETY: a valid description; the out-parameter receives the texture.
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging))? };
        Ok(Capture {
            _device: device,
            context,
            dup,
            staging: staging.ok_or_else(|| anyhow::anyhow!("no staging texture"))?,
            width: mode.Width,
            height: mode.Height,
            origin: (origin.left, origin.top),
        })
    }

    impl Capture {
        /// Wait for the next picture of the screen; false on timeout (no change).
        fn next(&self, timeout_ms: u32) -> windows::core::Result<bool> {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            // SAFETY: out-parameters; every acquired frame is released below.
            match unsafe {
                self.dup
                    .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
            } {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(false),
                Err(e) => return Err(e),
            }
            let copied = resource
                .ok_or_else(|| windows::core::Error::from(DXGI_ERROR_NOT_FOUND))
                .and_then(|r| r.cast::<ID3D11Texture2D>())
                .map(|texture| {
                    // SAFETY: same size and format as the screen.
                    unsafe { self.context.CopyResource(&self.staging, &texture) }
                });
            // SAFETY: the frame acquired above.
            unsafe { self.dup.ReleaseFrame()? };
            copied?;
            // Only the pointer moved: nothing new to read (it's drawn in anyway).
            Ok(info.LastPresentTime != 0 || info.AccumulatedFrames > 0)
        }

        /// Read the staged picture (BGRA rows, `pitch` bytes apart) with `f`.
        fn read<R>(&self, f: impl FnOnce(&[u8], usize) -> R) -> windows::core::Result<R> {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            // SAFETY: the staging texture is CPU-readable; unmapped below.
            unsafe {
                self.context
                    .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            }
            let pitch = mapped.RowPitch as usize;
            let len = pitch * self.height as usize;
            // SAFETY: Map gives `RowPitch * height` readable bytes until Unmap.
            let data = unsafe { std::slice::from_raw_parts(mapped.pData.cast::<u8>(), len) };
            let r = f(data, pitch);
            // SAFETY: mapped above.
            unsafe { self.context.Unmap(&self.staging, 0) };
            Ok(r)
        }
    }

    /// The video as the viewer wants it at the moment.
    struct Video {
        /// Which of the viewer's requests this answers.
        asked: u32,
        size: (u32, u32),
        /// Between two pictures, at least.
        gap: Duration,
        encoder: Encoder,
        /// The screen at the video's size, and the same with the pointer.
        picture: Vec<u8>,
        frame: Vec<u8>,
    }

    impl Video {
        fn new(screen: (u32, u32), wanted: &Wanted) -> anyhow::Result<Self> {
            let (quality, asked) = wanted.get();
            let size = quality.fit(screen.0, screen.1);
            let picture = vec![0u8; (size.0 * size.1 * 4) as usize];
            Ok(Self {
                asked,
                size,
                gap: Duration::from_millis(1000 / u64::from(quality.fps.max(1))),
                encoder: Encoder::new(size.0, size.1, &quality)?,
                frame: picture.clone(),
                picture,
            })
        }
    }

    /// Record until stopped, or until `elsewhere` says another desktop took over (asked a few
    /// times a second, and whenever recording fails).
    pub fn record(
        stop: &AtomicBool,
        on_event: &OnEvent,
        wanted: &Wanted,
        size: &mut Size,
        elsewhere: fn() -> bool,
    ) -> anyhow::Result<End> {
        let mut cap = Source::open()?;
        let (width, height) = cap.size();
        let mut video = Video::new((width, height), wanted)?;
        if !size.agree(video.size.0, video.size.1, video.asked, on_event) {
            return Ok(End::Stopped);
        }
        // Whether `cap` holds a picture of the screen, and `video` has it.
        let mut captured = false;
        let mut have_picture = false;
        let mut want_key = true;
        let mut last_sent = Instant::now() - KEEP_ALIVE;
        let started = Instant::now();
        let mut last_key = Instant::now();
        let mut lost = 0;
        let mut last_cursor = (i32::MIN, i32::MIN);
        let mut looked = Instant::now();
        while !stop.load(Ordering::SeqCst) {
            if looked.elapsed() >= LOOK_EVERY {
                looked = Instant::now();
                if elsewhere() {
                    return Ok(End::Switch);
                }
            }
            // Another resolution: the screen as it is goes out at once, even if nothing moves.
            if wanted.get().1 != video.asked {
                video = Video::new((width, height), wanted)?;
                if !size.agree(video.size.0, video.size.1, video.asked, on_event) {
                    return Ok(End::Stopped);
                }
                have_picture = false;
                want_key = true;
                last_sent = Instant::now() - KEEP_ALIVE;
            }
            let fresh = match cap.next() {
                Ok(fresh) => fresh,
                Err(_) if elsewhere() => return Ok(End::Switch),
                // Resolution change, full-screen game, the secure desktop (UAC): start again.
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST && lost < 20 => {
                    lost += 1;
                    std::thread::sleep(Duration::from_millis(250));
                    match Source::open() {
                        Ok(c) if c.size() == cap.size() => {
                            cap = c;
                            captured = false;
                            want_key = true;
                        }
                        // The screen has another resolution now: all over again, with that.
                        Ok(_) => return Ok(End::Switch),
                        Err(_) => {}
                    }
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            lost = 0;
            captured |= fresh;
            let (ow, oh) = video.size;
            if fresh || (captured && !have_picture) {
                let picture = &mut video.picture;
                cap.read(|src, pitch| scale_bgra(src, pitch, width, height, picture, ow, oh))?;
                have_picture = true;
            }
            if !have_picture {
                continue;
            }
            let mut cursor = POINT::default();
            // SAFETY: an out-parameter.
            let pointer = unsafe { GetCursorPos(&mut cursor) }.is_ok();
            let moved = pointer && (cursor.x, cursor.y) != last_cursor;
            let key_due = last_key.elapsed()
                >= if started.elapsed() < START {
                    KEY_EVERY_AT_START
                } else {
                    KEY_EVERY
                };
            let due = fresh || moved || key_due || last_sent.elapsed() >= KEEP_ALIVE;
            if !due || last_sent.elapsed() < video.gap {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            video.frame.copy_from_slice(&video.picture);
            last_cursor = (cursor.x, cursor.y);
            if pointer {
                let x = (cursor.x - cap.origin().0) * ow as i32 / width as i32;
                let y = (cursor.y - cap.origin().1) * oh as i32 / height as i32;
                draw_pointer(&mut video.frame, ow, oh, x, y, 5);
            }
            if key_due {
                want_key = true;
            }
            video.encoder.set_bitrate(wanted.get().0.kbit);
            if let Some((data, key)) = video.encoder.encode(&video.frame, want_key)? {
                want_key = false;
                last_sent = Instant::now();
                if key {
                    last_key = last_sent;
                }
                if on_event(Event::Frame { data, key }) {
                    want_key = true;
                }
            }
        }
        Ok(End::Stopped)
    }
}

#[cfg(not(windows))]
mod imp {
    use std::sync::atomic::AtomicBool;

    use super::{End, OnEvent, Size, Wanted};

    pub fn stay_on(_on: bool) {}

    pub fn main_monitor() -> anyhow::Result<(i32, i32, u32, u32)> {
        anyhow::bail!("screen recording is built for Windows")
    }

    pub fn record(
        _stop: &AtomicBool,
        _on_event: &OnEvent,
        _wanted: &Wanted,
        _size: &mut Size,
        _elsewhere: fn() -> bool,
    ) -> anyhow::Result<End> {
        anyhow::bail!("screen recording is built for Windows")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_size_is_told_when_it_changes_or_was_asked_for() {
        let told = Arc::new(Mutex::new(Vec::new()));
        let sizes = told.clone();
        let on_event: OnEvent = Box::new(move |event| {
            if let Event::Started { width, height } = event {
                sizes.lock().expect("sizes").push((width, height));
            }
            true
        });
        let mut size = Size::default();
        assert!(size.agree(1280, 720, 0, &on_event));
        // Locked, and unlocked again: the viewer's video just goes on.
        assert!(size.agree(1280, 720, 0, &on_event));
        assert_eq!(*told.lock().expect("sizes"), [(1280, 720)]);
        // The lock screen comes in another size (from an older helper).
        assert!(size.agree(1920, 1080, 0, &on_event));
        // The viewer asked again: answered, even if nothing changes.
        assert!(size.agree(1920, 1080, 1, &on_event));
        assert_eq!(
            *told.lock().expect("sizes"),
            [(1280, 720), (1920, 1080), (1920, 1080)]
        );
        let refuses: OnEvent = Box::new(|_| false);
        assert!(!size.agree(640, 360, 2, &refuses));
    }

    #[test]
    fn a_change_is_seen_even_to_the_same_quality() {
        let quality = Quality::new(Some(720), 1080, true);
        let wanted = Wanted::new(quality);
        assert_eq!(wanted.get(), (quality, 0));
        wanted.change(quality);
        assert_eq!(wanted.get(), (quality, 1));
        let sharper = Quality::new(Some(1080), 1080, true);
        wanted.change(sharper);
        assert_eq!(wanted.get(), (sharper, 2));
        // Another bitrate is none.
        wanted.set_bitrate(700);
        let lighter = Quality {
            kbit: 700,
            ..sharper
        };
        assert_eq!(wanted.get(), (lighter, 2));
    }

    #[test]
    fn scaling_averages_what_each_pixel_covers() {
        // 2x2 picture, pitch 16 (padded rows), shrunk to 1x1.
        let mut src = vec![0u8; 32];
        src[0..4].copy_from_slice(&[0, 0, 0, 255]);
        src[4..8].copy_from_slice(&[100, 100, 100, 255]);
        src[16..20].copy_from_slice(&[200, 200, 200, 255]);
        src[20..24].copy_from_slice(&[100, 100, 100, 255]);
        let mut out = [0u8; 4];
        scale_bgra(&src, 16, 2, 2, &mut out, 1, 1);
        assert_eq!(out, [100, 100, 100, 255]);
        // Same size: copied as is (padding dropped).
        let mut same = [0u8; 16];
        scale_bgra(&src, 16, 2, 2, &mut same, 2, 2);
        assert_eq!(&same[8..12], &[200, 200, 200, 255]);
        // An odd ratio (3 → 2) covers every source pixel without reading past the rows.
        let src3 = vec![50u8; 3 * 3 * 4];
        let mut out2 = [0u8; 2 * 2 * 4];
        scale_bgra(&src3, 12, 3, 3, &mut out2, 2, 2);
        assert!(out2.iter().all(|&v| v == 50));
    }

    #[test]
    fn encodes_a_picture() {
        let (w, h) = (64u32, 48u32);
        let quality = Quality::new(None, 1080, false);
        let mut enc = Encoder::new(w, h, &quality).expect("encoder");
        let picture = vec![128u8; (w * h * 4) as usize];
        let (data, key) = enc
            .encode(&picture, true)
            .expect("encode")
            .expect("a frame");
        assert!(key);
        // Annex B: starts with a start code.
        assert!(data.starts_with(&[0, 0, 0, 1]) || data.starts_with(&[0, 0, 1]));
    }

    #[test]
    fn the_bitrate_changes_without_a_key_frame() {
        let (w, h) = (480_usize, 272_usize);
        let quality = Quality::new(Some(360), 1080, false);
        let mut enc = Encoder::new(w as u32, h as u32, &quality).expect("encoder");
        // A still page, with noise in a part of it that takes more bits than there are. (Were it
        // all to change, the encoder would take it for a new scene.)
        let mut noise = 1_u32;
        let mut picture = vec![90_u8; w * h * 4];
        let (mut n, mut keys) = (0, Vec::new());
        let mut kbit_now = |enc: &mut Encoder| {
            let mut bytes = 0;
            // Four times this is less than the encoder's regular key frame needs.
            for i in 0..36 {
                for pixel in picture[..w * h].as_chunks_mut::<4>().0 {
                    noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    pixel.fill((noise >> 25) as u8);
                }
                let encoded = enc.encode(&picture, n == 0).expect("encode");
                let (data, key) = encoded.expect("a frame");
                if key {
                    keys.push(n);
                }
                // It settles first.
                bytes += if i < 16 { 0 } else { data.len() };
                n += 1;
            }
            bytes * 8 * quality.fps as usize / 20_000
        };
        let mut rates = vec![(quality.kbit, kbit_now(&mut enc))];
        for kbit in [400, 3000, 800] {
            enc.set_bitrate(kbit);
            assert_eq!(enc.kbit, kbit);
            rates.push((kbit, kbit_now(&mut enc)));
        }
        println!("asked for and got: {rates:?}; key frames: {keys:?}");
        assert_eq!(keys, [0]);
        for (asked, got) in rates {
            let asked = asked as usize;
            assert!((asked / 2..asked * 3 / 2).contains(&got), "{asked}: {got}");
        }
    }
}
