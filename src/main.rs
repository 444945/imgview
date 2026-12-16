mod decode;
mod render;
mod theme;
mod ui;

use std::{
    cmp::Ordering,
    num::NonZeroU32,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use decode::Picture;
use render::{Dims, Renderer, View};
use softbuffer::{Context, Surface};
use winit::{
    application::ApplicationHandler,
    dpi::PhysicalSize,
    event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    keyboard::{Key, NamedKey},
    window::{Fullscreen, Window, WindowId},
};

const HELP: &str = "imgview [-s|--slideshow[=SECS]] [FILE|DIR]...

  ←/→ Space/Backspace   previous / next image     Home/End  first / last
  scroll, +/-           zoom (at cursor)          drag      pan
  0                     fit to window             1         actual size
  r / R                 rotate right / left       m / M     mirror / flip vertically
  s                     slideshow (crossfades)    [ / ]     slideshow slower / faster
  f, F11                fullscreen                p         pause animation
  i                     toggle info bar           q, Esc    quit";

/// After the last zoom/pan/resize, wait this long before the full-quality redraw.
const SETTLE: Duration = Duration::from_millis(150);
/// Don't keep a prefetched neighbour bigger than this in memory.
const PREFETCH_MAX_BYTES: usize = 256 << 20;
/// Decode-size target before the monitors are known.
const DEFAULT_SCREEN: (u32, u32) = (3840, 2160);
const FADE: Duration = Duration::from_millis(400);
const FADE_TICK: Duration = Duration::from_millis(16);
const SLIDE_DEFAULT: Duration = Duration::from_secs(4);

enum Event {
    Loaded { gen_id: u64, path: PathBuf, res: Result<Picture, String> },
    /// Directory scan finished (runs in the background so startup never waits on it).
    Listed(Vec<PathBuf>),
    Font(Option<fontdue::Font>),
    /// SIGUSR1: re-read theme.toml.
    ReloadTheme,
}

/// (request id, file, screen size to decode for; None = full resolution)
type Job = (u64, PathBuf, Option<(u32, u32)>);
type Slot = Arc<(Mutex<Option<Job>>, Condvar)>;

/// A background decoder thread. Only the newest request is kept, so holding an
/// arrow key never queues up stale decodes.
struct Loader {
    slot: Slot,
}

impl Loader {
    fn new(proxy: EventLoopProxy<Event>) -> Self {
        let slot: Slot = Arc::default();
        let s = slot.clone();
        std::thread::spawn(move || {
            loop {
                let (gen_id, path, screen) = {
                    let mut g = s.0.lock().unwrap();
                    loop {
                        if let Some(job) = g.take() {
                            break job;
                        }
                        g = s.1.wait(g).unwrap();
                    }
                };
                let res = decode::load(&path, screen);
                if proxy.send_event(Event::Loaded { gen_id, path, res }).is_err() {
                    break;
                }
            }
        });
        Self { slot }
    }

    fn request(&self, job: Job) {
        *self.slot.0.lock().unwrap() = Some(job);
        self.slot.1.notify_one();
    }
}

struct Gfx {
    window: Rc<Window>,
    surface: Surface<Rc<Window>, Rc<Window>>,
}

/// Crossfade between the previous screen contents and the new image.
struct Fade {
    from: Vec<u32>,
    /// The new image as rendered on the first fade frame (rendered once).
    to: Vec<u32>,
    start: Instant,
    /// When the last fade frame was requested (frames are paced, not spun).
    last_tick: Instant,
}

struct App {
    gfx: Option<Gfx>,
    files: Vec<PathBuf>,
    idx: usize,
    /// Navigation direction (+1/-1), used to pick which neighbour to prefetch.
    dir: isize,

    loader: Loader,
    prefetcher: Loader,
    gen_counter: u64,
    /// Request id whose result becomes the displayed picture.
    current_gen: u64,
    /// In-flight prefetch, and a finished one waiting to be shown.
    prefetch: Option<(u64, PathBuf)>,
    cached: Option<(PathBuf, Picture)>,
    /// In-flight full-resolution decode of a reduced JPEG.
    upgrading: Option<u64>,
    loading: bool,

    pic: Option<Picture>,
    error: Option<String>,
    frame: usize,
    next_frame: Option<Instant>,
    paused: bool,
    /// User rotation/mirror of the current picture: mirror first, then rotate.
    user_rot: u8,
    user_flip: bool,

    view: View,
    renderer: Renderer,
    cursor: (f64, f64),
    drag: Option<(f64, f64)>,
    /// Last zoom/pan/resize; while recent, large downscales take the fast path.
    interacting: Option<Instant>,
    needs_refine: bool,
    /// Window size we asked for; its Resized event isn't user interaction.
    expect_size: Option<PhysicalSize<u32>>,

    slideshow: Option<Duration>,
    slide_due: Option<Instant>,
    fade: Option<Fade>,
    /// Last presented image area, kept only during a slideshow (fade source).
    snapshot: Vec<u32>,

    /// Monitor size and scale chosen before the window existed (Wayland only
    /// reports the real one once the window is mapped).
    monitor: Option<(PhysicalSize<u32>, f64)>,
    /// Largest monitor size: JPEGs are decoded just big enough for it.
    screen: Option<(u32, u32)>,
    text: Option<ui::Text>,
    footer: bool,
    title: String,
}

impl App {
    fn next_gen(&mut self) -> u64 {
        self.gen_counter += 1;
        self.gen_counter
    }

    fn screen(&self) -> Option<(u32, u32)> {
        Some(self.screen.unwrap_or(DEFAULT_SCREEN))
    }

    fn load_current(&mut self) {
        let Some(path) = self.files.get(self.idx).cloned() else { return };
        self.loading = true;
        self.upgrading = None;
        if let Some((_, pic)) = self.cached.take_if(|(p, _)| *p == path) {
            self.current_gen = self.next_gen(); // anything in flight is now stale
            self.show(Ok(pic), &path);
            return;
        }
        match self.prefetch.take() {
            // Already being decoded by the prefetcher: adopt that result.
            Some((g, p)) if p == path => self.current_gen = g,
            other => {
                self.prefetch = other;
                self.current_gen = self.next_gen();
                self.loader.request((self.current_gen, path, self.screen()));
            }
        }
        self.refresh();
    }

    fn go(&mut self, idx: usize, dir: isize) {
        if !self.files.is_empty() && idx != self.idx {
            self.idx = idx.min(self.files.len() - 1);
            self.dir = dir;
            self.load_current();
        }
    }

    fn step(&mut self, dir: isize) {
        let n = self.files.len() as isize;
        if n > 0 {
            self.go((self.idx as isize + dir).rem_euclid(n) as usize, dir);
        }
    }

    fn show(&mut self, res: Result<Picture, String>, path: &Path) {
        self.pic = None; // drop the old picture first
        match res {
            Ok(p) => {
                self.next_frame = (p.frames.len() > 1).then(|| Instant::now() + p.frames[0].delay);
                self.pic = Some(p);
                self.error = None;
            }
            Err(e) => {
                eprintln!("imgview: {}: {e}", path.display());
                self.next_frame = None;
                self.error = Some(e);
            }
        }
        self.loading = false;
        self.frame = 0;
        self.view = View::default();
        (self.user_rot, self.user_flip) = (0, false);
        if let Some(interval) = self.slideshow {
            if !self.snapshot.is_empty() {
                let from = std::mem::take(&mut self.snapshot);
                let now = Instant::now();
                self.fade = Some(Fade { from, to: Vec::new(), start: now, last_tick: now });
            }
            self.slide_due = Some(Instant::now() + FADE + interval);
        } else {
            self.fit_window();
        }
        self.refresh();
        self.prefetch_next();
    }

    /// Decode the next image in the browsing direction ahead of time, so
    /// flipping forward is instant. Memory cost: at most one extra picture.
    fn prefetch_next(&mut self) {
        let n = self.files.len();
        if n < 2 || self.loading || self.pic.as_ref().is_some_and(|p| p.bytes() > PREFETCH_MAX_BYTES) {
            return;
        }
        let path = &self.files[(self.idx as isize + self.dir).rem_euclid(n as isize) as usize];
        let have = |p: Option<&PathBuf>| p == Some(path);
        if have(self.cached.as_ref().map(|c| &c.0)) || have(self.prefetch.as_ref().map(|c| &c.1)) {
            return;
        }
        let path = path.clone();
        self.cached = None;
        let g = self.next_gen();
        self.prefetcher.request((g, path.clone(), self.screen()));
        self.prefetch = Some((g, path));
    }

    /// Zoomed in past what a reduced-scale JPEG holds: fetch full resolution.
    fn maybe_upgrade(&mut self) {
        let (Some(p), Some(d)) = (&self.pic, self.dims()) else { return };
        if !p.reduced() || self.upgrading.is_some() || self.loading {
            return;
        }
        // Screen pixels per stored pixel.
        if self.view.scale(d) * p.width as f64 / p.pw as f64 > 1.0 + 1e-6 {
            let path = self.files[self.idx].clone();
            let g = self.next_gen();
            self.loader.request((g, path, None));
            self.upgrading = Some(g);
        }
    }

    /// Applies a changed theme.toml. Transparent pixels were blended over the
    /// old background when decoded, so a new background means decoding again.
    fn reload_theme(&mut self) {
        let (old, new) = (theme::current(), theme::load());
        if new == old {
            return;
        }
        theme::set(new);
        if new.background != old.background {
            // Prefetched with the old background: drop it, in flight or done.
            self.cached = None;
            self.prefetch = None;
            if self.loading {
                self.load_current();
            } else if let (Some(p), Some(path)) = (&self.pic, self.files.get(self.idx)) {
                // Swapped in like a full-resolution upgrade: view and rotation stay.
                let screen = if p.reduced() && self.upgrading.is_none() { self.screen() } else { None };
                let path = path.clone();
                let g = self.next_gen();
                self.loader.request((g, path, screen));
                self.upgrading = Some(g);
                self.prefetch_next();
            }
        }
        self.refresh();
    }

    /// Rotate (`rot` clockwise quarter turns) after mirroring (`flip`).
    fn transform(&mut self, rot: u8, flip: bool) {
        let Some(p) = &mut self.pic else { return };
        p.transform(rot, flip);
        (self.user_rot, self.user_flip) = compose((self.user_rot, self.user_flip), (rot, flip));
        self.view = View::default();
        if self.slideshow.is_none() {
            self.fit_window();
        }
        self.refresh();
    }

    fn footer_h(&self) -> usize {
        match (&self.gfx, self.footer) {
            (Some(g), true) => ui::footer_height(g.window.scale_factor()),
            _ => 0,
        }
    }

    fn dims(&self) -> Option<Dims> {
        let pic = self.pic.as_ref()?;
        let size = self.gfx.as_ref()?.window.inner_size();
        let wh = size.height.saturating_sub(self.footer_h() as u32);
        Some(Dims {
            iw: pic.width as f64,
            ih: pic.height as f64,
            ww: size.width.max(1) as f64,
            wh: wh.max(1) as f64,
        })
    }

    fn name(&self) -> String {
        self.files
            .get(self.idx)
            .and_then(|p| p.file_name())
            .map_or_else(|| "imgview".into(), |n| n.to_string_lossy().into_owned())
    }

    /// Update the title (if changed) and schedule a redraw.
    fn refresh(&mut self) {
        let Some(g) = &self.gfx else { return };
        let title = format!("{} — imgview", self.name());
        if title != self.title {
            g.window.set_title(&title);
            self.title = title;
        }
        g.window.request_redraw();
    }

    fn interact(&mut self) {
        self.interacting = Some(Instant::now());
        self.maybe_upgrade();
        self.refresh();
    }

    /// (image count, metadata) for the footer.
    fn footer_text(&self) -> (String, String) {
        let count = match self.files.len() {
            0 => String::new(),
            n => format!("{}/{n}", self.idx + 1),
        };
        let name = self.name();
        let mut meta = match (&self.error, &self.pic, self.dims()) {
            _ if self.loading => format!("{name}    loading…"),
            (Some(e), _, _) => format!("{name}    error: {e}"),
            (None, Some(p), Some(d)) => {
                let i = &p.info;
                let mut parts = vec![
                    format!("{}×{}", p.width, p.height),
                    format!("{}%", (self.view.scale(d) * 100.0).round()),
                    i.format.clone(),
                    i.color.clone(),
                ];
                parts.extend(i.profile.clone());
                if i.file_size > 0 {
                    parts.push(human_size(i.file_size));
                }
                if p.frames.len() > 1 {
                    let state = if self.paused { ", paused" } else { "" };
                    parts.push(format!("frame {}/{}{state}", self.frame + 1, p.frames.len()));
                }
                parts.extend(i.exif.iter().cloned());
                parts.retain(|s| !s.is_empty());
                format!("{name}    {}", parts.join("  ·  "))
            }
            _ => name,
        };
        if let Some(i) = self.slideshow {
            meta = format!("slideshow {}s    {meta}", (i.as_secs_f64() * 10.0).round() / 10.0);
        }
        (count, meta)
    }

    fn zoom(&mut self, factor: f64, at: Option<(f64, f64)>) {
        if let Some(d) = self.dims() {
            let (cx, cy) = at.unwrap_or((d.ww / 2.0, d.wh / 2.0));
            self.view.zoom_at(factor, cx, cy, d);
            self.interact();
        }
    }

    /// Size the window to the picture (capped to the monitor), unless it's
    /// fullscreen or maximized. Cheap: one request, no redraw of its own.
    fn fit_window(&mut self) {
        let (Some(g), Some(p)) = (&self.gfx, &self.pic) else { return };
        if g.window.fullscreen().is_some() || g.window.is_maximized() {
            return;
        }
        let mon = g.window.current_monitor().map(|m| (m.size(), m.scale_factor())).or(self.monitor);
        let want = window_size((p.width, p.height), mon, self.footer);
        if g.window.inner_size() != want {
            self.expect_size = Some(want);
            let applied = g.window.request_inner_size(want);
            // Tiled (or tiled-flagged) windows refuse; then nothing changes.
            if applied.is_some_and(|s| s != want) {
                self.expect_size = None;
            }
        }
    }

    fn toggle_slideshow(&mut self) {
        if self.slideshow.take().is_some() {
            self.slide_due = None;
            self.fade = None;
            self.snapshot = Vec::new(); // free it
        } else {
            self.slideshow = Some(SLIDE_DEFAULT);
            self.slide_due = Some(Instant::now() + SLIDE_DEFAULT);
        }
        self.refresh();
    }

    fn draw(&mut self) {
        let dims = self.dims();
        let fh = self.footer_h();
        let footer = (fh > 0).then(|| self.footer_text());
        let fast = self.interacting.is_some_and(|t| t.elapsed() < SETTLE);
        let Some(g) = &mut self.gfx else { return };
        let size = g.window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return;
        };
        if g.surface.resize(w, h).is_err() {
            return;
        }
        let Ok(mut buf) = g.surface.buffer_mut() else { return };
        let (bw, bh) = (size.width as usize, size.height as usize);
        let fh = fh.min(bh);
        let area = (bh - fh) * bw;

        // Fade progress (0..1), dropped once done or if the window size changed.
        let t = self.fade.as_ref().map(|f| f.start.elapsed().as_secs_f64() / FADE.as_secs_f64());
        if t.is_some_and(|t| t >= 1.0) || self.fade.as_ref().is_some_and(|f| f.from.len() != area) {
            self.fade = None;
        }
        let fade_ready = self.fade.as_ref().is_some_and(|f| f.to.len() == area);

        if !fade_ready {
            self.needs_refine = match (&self.pic, dims) {
                (Some(p), Some(d)) => {
                    let frame = &p.frames[self.frame.min(p.frames.len() - 1)].pixels;
                    self.renderer.draw(&mut buf, bw, frame, (p.pw, p.ph), &self.view, d, fast)
                }
                _ => {
                    buf[..area].fill(theme::background());
                    false
                }
            };
        }
        if let (Some(f), Some(t)) = (&mut self.fade, t) {
            if f.to.len() != area {
                f.to = buf[..area].to_vec();
            }
            let eased = t * t * (3.0 - 2.0 * t); // smoothstep
            render::blend(&mut buf[..area], &f.from, &f.to, (eased * 256.0) as u32);
        }
        if self.slideshow.is_some() {
            self.snapshot.clear();
            self.snapshot.extend_from_slice(&buf[..area]);
        }

        if let Some((count, meta)) = footer {
            match &mut self.text {
                Some(text) => text.draw_footer(&mut buf, bw, bh, fh, g.window.scale_factor(), &count, &meta),
                // Font still loading: reserve the bar so the layout doesn't jump.
                None => buf[area..].fill(theme::current().bar_background),
            }
        }
        let _ = buf.present();
    }
}

impl ApplicationHandler<Event> for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.gfx.is_some() {
            return;
        }
        // Monitors first: they decide how big JPEGs are decoded, and the
        // window's size. (On Wayland the window can't know its own monitor
        // until mapped.)
        let monitors: Vec<_> = el.available_monitors().collect();
        self.screen = monitors
            .iter()
            .map(|m| (m.size().width, m.size().height))
            .reduce(|a, b| (a.0.max(b.0), a.1.max(b.1)));
        self.monitor = el
            .primary_monitor()
            .or_else(|| monitors.into_iter().max_by_key(|m| m.size().width as u64 * m.size().height as u64))
            .map(|m| (m.size(), m.scale_factor()));
        // Start decoding now; the header probe and window creation overlap it.
        self.load_current();

        let size = self
            .files
            .get(self.idx)
            .and_then(|p| decode::probe(p))
            .map(|dims| window_size(dims, self.monitor, self.footer));
        let attrs = Window::default_attributes()
            .with_title(format!("{} — imgview", self.name()))
            .with_inner_size(size.unwrap_or(PhysicalSize::new(1280, 800)));
        // Stable app id / WM class, so window managers can match it (e.g. to float it).
        #[cfg(all(unix, not(target_os = "macos")))]
        let attrs = {
            use winit::platform::wayland::WindowAttributesExtWayland;
            attrs.with_name("imgview", "imgview")
        };
        let window = Rc::new(el.create_window(attrs).expect("create window"));
        let ctx = Context::new(window.clone()).expect("softbuffer context");
        let surface = Surface::new(&ctx, window.clone()).expect("softbuffer surface");
        self.gfx = Some(Gfx { window, surface });
        self.fit_window();
        self.refresh();
    }

    fn user_event(&mut self, _: &ActiveEventLoop, ev: Event) {
        match ev {
            Event::Loaded { gen_id, path, res } => {
                if self.upgrading == Some(gen_id) {
                    self.upgrading = None;
                    // Full resolution arrived: swap it in, keeping view and
                    // the user's rotation.
                    if let (Ok(mut p), Some(old)) = (res, &self.pic)
                        && self.files.get(self.idx) == Some(&path)
                        && p.frames.len() == old.frames.len()
                    {
                        p.transform(self.user_rot, self.user_flip);
                        self.pic = Some(p);
                        self.refresh();
                    }
                    return;
                }
                let was_prefetch = self.prefetch.as_ref().is_some_and(|(g, _)| *g == gen_id);
                if was_prefetch {
                    self.prefetch = None;
                }
                if gen_id == self.current_gen {
                    self.show(res, &path);
                } else if was_prefetch {
                    match res {
                        Ok(p) if p.bytes() <= PREFETCH_MAX_BYTES => self.cached = Some((path, p)),
                        _ => {} // failed or too big: decoded normally when navigated to
                    }
                }
                // Anything else is stale and is freed here.
            }
            Event::Listed(list) => {
                if self.files.is_empty() {
                    if list.is_empty() {
                        eprintln!("imgview: no images found\n\n{HELP}");
                        std::process::exit(1);
                    }
                    self.files = list;
                    self.idx = 0;
                    self.load_current();
                } else if let Some(i) = list.iter().position(|f| f.file_name() == self.files[self.idx].file_name()) {
                    self.files = list;
                    self.idx = i;
                    self.prefetch_next();
                    self.refresh();
                }
            }
            Event::Font(Some(font)) => {
                self.text = Some(ui::Text::new(font));
                self.refresh();
            }
            Event::Font(None) => {
                eprintln!("imgview: no usable system font found; info bar disabled");
                self.footer = false;
                self.refresh();
            }
            Event::ReloadTheme => self.reload_theme(),
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _: WindowId, ev: WindowEvent) {
        match ev {
            WindowEvent::CloseRequested => el.exit(),
            WindowEvent::RedrawRequested => self.draw(),
            WindowEvent::Resized(size) => {
                if let Some(d) = self.dims() {
                    self.view.clamp_pan(d);
                }
                if self.expect_size.take() == Some(size) {
                    self.refresh(); // our own request: draw at full quality right away
                } else {
                    self.interact();
                }
            }
            WindowEvent::DroppedFile(path) => {
                let (list, idx) = if path.is_dir() {
                    (list_dir(&path), 0)
                } else {
                    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
                    let list = list_dir(dir);
                    match list.iter().position(|f| f.file_name() == path.file_name()) {
                        Some(i) => (list, i),
                        None => (vec![path], 0),
                    }
                };
                if !list.is_empty() {
                    self.files = list;
                    self.idx = idx;
                    self.load_current();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let p = (position.x, position.y);
                if let (Some(last), Some(d)) = (self.drag, self.dims()) {
                    self.view.pan.0 += p.0 - last.0;
                    self.view.pan.1 += p.1 - last.1;
                    self.view.clamp_pan(d);
                    self.drag = Some(p);
                    self.interact();
                }
                self.cursor = p;
            }
            WindowEvent::MouseInput { state, button: MouseButton::Left, .. } => {
                self.drag = (state == ElementState::Pressed).then_some(self.cursor);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let steps = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y as f64,
                    MouseScrollDelta::PixelDelta(p) => p.y / 60.0,
                };
                self.zoom(1.2f64.powf(steps), Some(self.cursor));
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                match event.logical_key.as_ref() {
                    Key::Named(NamedKey::Escape) => match &self.gfx {
                        Some(g) if g.window.fullscreen().is_some() => g.window.set_fullscreen(None),
                        _ => el.exit(),
                    },
                    Key::Character("q") => el.exit(),
                    Key::Named(NamedKey::ArrowRight | NamedKey::Space | NamedKey::PageDown)
                    | Key::Character("l" | "n") => self.step(1),
                    Key::Named(NamedKey::ArrowLeft | NamedKey::Backspace | NamedKey::PageUp)
                    | Key::Character("h") => self.step(-1),
                    Key::Named(NamedKey::Home) => self.go(0, 1),
                    Key::Named(NamedKey::End) => self.go(self.files.len().saturating_sub(1), -1),
                    Key::Character("+" | "=") => self.zoom(1.25, None),
                    Key::Character("-") => self.zoom(0.8, None),
                    Key::Character("0") => {
                        self.view = View::default();
                        self.interact();
                    }
                    Key::Character("1") => {
                        if let Some(d) = self.dims() {
                            self.view.set_zoom(1.0, d.ww / 2.0, d.wh / 2.0, d);
                            self.interact();
                        }
                    }
                    Key::Character("r") => self.transform(1, false),
                    Key::Character("R") => self.transform(3, false),
                    Key::Character("m") => self.transform(0, true),
                    Key::Character("M") => self.transform(2, true),
                    Key::Character("s") => self.toggle_slideshow(),
                    Key::Character(k @ ("[" | "]")) => {
                        if let Some(i) = &mut self.slideshow {
                            let secs = i.as_secs_f64().round() + if k == "]" { -1.0 } else { 1.0 };
                            *i = Duration::from_secs_f64(secs.clamp(1.0, 60.0));
                            self.slide_due = Some(Instant::now() + *i);
                            self.refresh();
                        }
                    }
                    Key::Character("i") => {
                        self.footer = !self.footer;
                        if let Some(d) = self.dims() {
                            self.view.clamp_pan(d);
                        }
                        self.refresh();
                    }
                    Key::Character("f") | Key::Named(NamedKey::F11) => {
                        if let Some(g) = &self.gfx {
                            let fs = g.window.fullscreen().is_none().then_some(Fullscreen::Borderless(None));
                            g.window.set_fullscreen(fs);
                        }
                    }
                    Key::Character("p") => {
                        self.paused = !self.paused;
                        if let Some(p) = &self.pic {
                            self.next_frame = (p.frames.len() > 1)
                                .then(|| Instant::now() + p.frames[self.frame].delay);
                        }
                        self.refresh();
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        let now = Instant::now();
        let mut wake: Option<Instant> = None;
        let mut at = |t: Instant| wake = Some(wake.map_or(t, |w: Instant| w.min(t)));

        // Full-quality redraw once interaction has settled.
        if let Some(t) = self.interacting {
            let due = t + SETTLE;
            if now >= due {
                self.interacting = None;
                if self.needs_refine {
                    self.refresh();
                }
            } else {
                at(due);
            }
        }

        // Slideshow: advance, and keep frames coming while fading.
        if let Some(due) = self.slide_due {
            if now >= due && !self.loading {
                self.slide_due = None; // set again once the next image is shown
                self.step(1);
            } else {
                at(due);
            }
        }
        if let Some(f) = &mut self.fade {
            let due = f.last_tick + FADE_TICK;
            if now >= due {
                f.last_tick = now;
                self.refresh();
                at(now + FADE_TICK);
            } else {
                at(due);
            }
        }

        // Animation.
        if let (Some(p), Some(mut due), false) = (&self.pic, self.next_frame, self.paused) {
            if now >= due {
                self.frame = (self.frame + 1) % p.frames.len();
                due += p.frames[self.frame].delay;
                if due < now {
                    due = now + p.frames[self.frame].delay; // fell behind: don't spin to catch up
                }
                self.next_frame = Some(due);
                self.refresh();
            }
            at(due);
        }

        el.set_control_flow(wake.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }
}

/// Combines two (rotate, mirror) operations, each "mirror first, then rotate
/// clockwise", into one: applying `op` after `state`. Uses M·R^r = R^-r·M,
/// so R^a·M·R^r·M^f = R^(a-r)·M^(f^1).
fn compose((r, f): (u8, bool), (rot, flip): (u8, bool)) -> (u8, bool) {
    if flip { ((rot + 4 - r) % 4, !f) } else { ((r + rot) % 4, f) }
}

/// Inner window size showing the image at 100% (plus the footer), shrunk to
/// fit the monitor. Leaves room for a title bar and a panel.
fn window_size((iw, ih): (u32, u32), mon: Option<(PhysicalSize<u32>, f64)>, footer: bool) -> PhysicalSize<u32> {
    let scale = mon.map_or(1.0, |m| m.1);
    let fh = if footer { ui::footer_height(scale) as f64 } else { 0.0 };
    let (mw, mh) = mon.map_or((1600.0, 1000.0), |(s, _)| (s.width as f64, s.height as f64 - 80.0 * scale));
    let (iw, ih) = (iw.max(1) as f64, ih.max(1) as f64);
    let s = (mw / iw).min((mh - fh) / ih).min(1.0);
    let w = (iw * s).round().max(480.0 * scale).min(mw);
    let h = ((ih * s).round().max(240.0 * scale) + fh).min(mh);
    PhysicalSize::new(w as u32, h as u32)
}

fn human_size(b: u64) -> String {
    match b {
        0..1024 => format!("{b} B"),
        1024..1_048_576 => format!("{:.1} KiB", b as f64 / 1024.0),
        _ => format!("{:.1} MiB", b as f64 / 1_048_576.0),
    }
}

/// Natural ordering: "img2" < "img10".
fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    loop {
        match (a.first(), b.first()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let na = a.iter().take_while(|c| c.is_ascii_digit()).count();
                let nb = b.iter().take_while(|c| c.is_ascii_digit()).count();
                let (sa, sb) = (strip_zeros(&a[..na]), strip_zeros(&b[..nb]));
                let ord = sa.len().cmp(&sb.len()).then(sa.cmp(sb));
                if ord != Ordering::Equal {
                    return ord;
                }
                (a, b) = (&a[na..], &b[nb..]);
            }
            (Some(x), Some(y)) => {
                let ord = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
                (a, b) = (&a[1..], &b[1..]);
            }
        }
    }
}

fn strip_zeros(d: &[u8]) -> &[u8] {
    d.iter().position(|&c| c != b'0').map_or(&[][..], |i| &d[i..])
}

fn list_dir(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut v: Vec<(String, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if !decode::is_supported(&p) {
                return None;
            }
            // file_type() comes from readdir (no stat) except for symlinks.
            let ft = e.file_type().ok()?;
            (ft.is_file() || (ft.is_symlink() && p.is_file()))
                .then(|| (e.file_name().to_string_lossy().into_owned(), p))
        })
        .collect();
    v.sort_by(|a, b| natural_cmp(&a.0, &b.0));
    v.into_iter().map(|(_, p)| p).collect()
}

fn main() {
    #[cfg(unix)]
    theme::block_sigusr1();
    let mut slideshow = None;
    let mut args: Vec<PathBuf> = Vec::new();
    for a in std::env::args_os().skip(1) {
        match a.to_str() {
            Some("-h" | "--help") => {
                println!("{HELP}");
                return;
            }
            Some("-s" | "--slideshow") => slideshow = Some(SLIDE_DEFAULT),
            Some(s) if s.starts_with("--slideshow=") => {
                let secs = s["--slideshow=".len()..].parse::<f64>().ok().filter(|v| (0.5..=3600.0).contains(v));
                let Some(secs) = secs else {
                    eprintln!("imgview: --slideshow=SECS needs a number of seconds (0.5-3600)");
                    std::process::exit(2);
                };
                slideshow = Some(Duration::from_secs_f64(secs));
            }
            _ => args.push(PathBuf::from(a)),
        }
    }
    if let Some(missing) = args.iter().find(|a| !a.exists()) {
        eprintln!("imgview: {}: no such file or directory", missing.display());
        std::process::exit(1);
    }
    theme::set(theme::load());
    let event_loop = EventLoop::<Event>::with_user_event().build().expect("event loop");
    let proxy = event_loop.create_proxy();
    #[cfg(unix)]
    {
        let proxy = proxy.clone();
        theme::on_sigusr1(move || proxy.send_event(Event::ReloadTheme).is_ok());
    }

    // One file: show it right away and scan its folder in the background.
    // A folder: scan in the background, then show the first image.
    let (files, scan_dir) = match args.as_slice() {
        [] => (Vec::new(), Some(PathBuf::from("."))),
        [p] if p.is_dir() => (Vec::new(), Some(p.clone())),
        [p] => (vec![p.clone()], Some(p.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new(".")).into())),
        many => {
            let files: Vec<_> =
                many.iter().flat_map(|p| if p.is_dir() { list_dir(p) } else { vec![p.clone()] }).collect();
            if files.is_empty() {
                eprintln!("imgview: no images found");
                std::process::exit(1);
            }
            (files, None)
        }
    };
    if let Some(dir) = scan_dir {
        let proxy = proxy.clone();
        std::thread::spawn(move || drop(proxy.send_event(Event::Listed(list_dir(&dir)))));
    }
    {
        let proxy = proxy.clone();
        std::thread::spawn(move || drop(proxy.send_event(Event::Font(ui::load_system_font()))));
    }

    let mut app = App {
        gfx: None,
        files,
        idx: 0,
        dir: 1,
        loader: Loader::new(proxy.clone()),
        prefetcher: Loader::new(proxy),
        gen_counter: 0,
        current_gen: 0,
        prefetch: None,
        cached: None,
        upgrading: None,
        loading: false,
        pic: None,
        error: None,
        frame: 0,
        next_frame: None,
        paused: false,
        user_rot: 0,
        user_flip: false,
        view: View::default(),
        renderer: Renderer::default(),
        cursor: (0.0, 0.0),
        drag: None,
        interacting: None,
        needs_refine: false,
        expect_size: None,
        slide_due: slideshow.map(|i| Instant::now() + i),
        slideshow,
        fade: None,
        snapshot: Vec::new(),
        monitor: None,
        screen: None,
        text: None,
        footer: true,
        title: String::new(),
    };
    event_loop.run_app(&mut app).expect("event loop");
}
