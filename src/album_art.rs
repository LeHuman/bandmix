//! Background album-art fetch/decode pipeline for the TUI.
//!
//! The terminal draw/input loop must never block, so all network and image
//! work happens on a dedicated worker thread. The loop only ever does cheap,
//! nonblocking channel operations: it *sends* a fetch request when the current
//! album-art URL changes, and *polls* for a finished [`Protocol`] to render.
//!
//! Staleness is handled with a monotonic generation counter. Each request is
//! tagged, and any result whose generation does not match the latest request is
//! dropped. This prevents a slow fetch for a previous track from painting over
//! the art of the track the user has since skipped to.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use image::{DynamicImage, GenericImageView};
use ratatui::layout::{Rect, Size};
use ratatui_image::picker::Picker;
use ratatui_image::protocol::Protocol;
use ratatui_image::{Image, Resize};
use tracing::{debug, warn};
use url::Url;

use crate::http_client::BlockingLimitedClient;

/// A fetch+decode+encode request handed to the worker thread.
struct Request {
    /// Generation stamp; results are rejected unless this still matches.
    generation: u64,
    url: String,
    /// Target render area in terminal cells, so the worker can size the
    /// protocol to fit without the draw loop doing any resize work.
    background_target: Option<Size>,
    foreground_target: Option<Size>,
}

/// A finished protocol (or a note that none is available) tagged with the
/// generation it was produced for.
struct Response {
    generation: u64,
    url: String,
    background_target: Option<Size>,
    foreground_target: Option<Size>,
    background: Option<Presentation>,
    foreground: Option<Presentation>,
    palette: Option<ArtPalette>,
    source_ready: bool,
}

/// One encoded presentation plus where its sharp cover landed.
///
/// `cover` is the cell rectangle, relative to the target origin, that holds
/// the sharp cover inside an immersive composite. It is computed once when the
/// image is encoded so the draw loop can treat the blurred surround and the
/// cover differently without touching the image again.
#[derive(Clone)]
struct Presentation {
    protocol: Protocol,
    cover: Option<Rect>,
}

#[derive(Clone)]
struct Source {
    url: String,
    image: Arc<DynamicImage>,
    palette: Option<ArtPalette>,
}

struct StoredProtocol {
    target: Size,
    protocol: Protocol,
    cover: Option<Rect>,
}

struct SourceCache {
    entries: VecDeque<Source>,
}

const MAX_SOURCE_BYTES: usize = 16 * 1024 * 1024;
const MAX_SOURCE_DIMENSION: u32 = 4096;
const MAX_SOURCE_PIXELS: u64 = 16_777_216;
const ALBUM_ART_HTTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

fn validate_source_dimensions(width: u32, height: u32) -> bool {
    width > 0
        && height > 0
        && width <= MAX_SOURCE_DIMENSION
        && height <= MAX_SOURCE_DIMENSION
        && u64::from(width) * u64::from(height) <= MAX_SOURCE_PIXELS
}

fn protocol_matches_target(stored: &StoredProtocol, demanded: Option<Size>) -> bool {
    demanded_target_matches(stored.target, demanded)
}

fn demanded_target_matches(stored: Size, demanded: Option<Size>) -> bool {
    demanded == Some(stored)
}

struct Variant {
    url: String,
    target: Size,
    immersive: bool,
    presentation: Presentation,
}

struct VariantCache {
    entries: VecDeque<Variant>,
}

impl VariantCache {
    fn new() -> Self {
        Self {
            entries: VecDeque::with_capacity(4),
        }
    }

    fn get(&mut self, url: &str, target: Size, immersive: bool) -> Option<Presentation> {
        let index = self.entries.iter().position(|variant| {
            variant.url == url && variant.target == target && variant.immersive == immersive
        })?;
        let variant = self.entries.remove(index)?;
        let presentation = variant.presentation.clone();
        self.entries.push_front(variant);
        Some(presentation)
    }

    fn insert(&mut self, url: &str, target: Size, immersive: bool, presentation: Presentation) {
        self.entries.retain(|variant| {
            !(variant.url == url && variant.target == target && variant.immersive == immersive)
        });
        self.entries.push_front(Variant {
            url: url.to_owned(),
            target,
            immersive,
            presentation,
        });
        self.entries.truncate(4);
    }
}

fn newer_request_available(mailbox: &(Mutex<Option<Request>>, Condvar), generation: u64) -> bool {
    mailbox
        .0
        .lock()
        .map(|pending| {
            pending
                .as_ref()
                .is_some_and(|request| request.generation != generation)
        })
        .unwrap_or(true)
}

impl SourceCache {
    fn new() -> Self {
        Self {
            entries: VecDeque::with_capacity(2),
        }
    }

    fn get(&mut self, url: &str) -> Option<Source> {
        let index = self.entries.iter().position(|source| source.url == url)?;
        let source = self.entries.remove(index)?;
        self.entries.push_front(source.clone());
        Some(source)
    }

    fn insert(&mut self, source: Source) {
        self.entries.retain(|existing| existing.url != source.url);
        self.entries.push_front(source);
        self.entries.truncate(2);
    }

    #[cfg(test)]
    fn contains(&self, url: &str) -> bool {
        self.entries.iter().any(|source| source.url == url)
    }
}

/// Handle held by the TUI. Owns the channels to the worker thread and the
/// small amount of state needed to decide what to draw.
pub struct AlbumArt {
    mailbox: Arc<(Mutex<Option<Request>>, Condvar)>,
    rx: Receiver<Response>,
    /// Increments every time the tracked URL changes; tags in-flight requests.
    generation: u64,
    /// The URL the current generation was requested for, to detect changes.
    current_url: Option<String>,
    /// Last target area sent, so a resize can re-request at the new size.
    last_background_target: Option<Size>,
    last_foreground_target: Option<Size>,
    background: Option<StoredProtocol>,
    foreground: Option<StoredProtocol>,
    palette: Option<ArtPalette>,
    loading: bool,
    source_ready: bool,
    source_failed: bool,
    background_failed: bool,
    foreground_failed: bool,
    /// Worker join handle kept alive for the process lifetime.
    worker: Option<thread::JoinHandle<()>>,
    cancel: Arc<AtomicBool>,
}

impl AlbumArt {
    /// Spawn the worker thread and return a handle for the TUI.
    ///
    /// The [`Picker`] is explicitly `halfblocks` so rendering never depends on
    /// terminal graphics-protocol queries or native libraries, which keeps the
    /// behavior identical and dependency-free across platforms (Windows too).
    pub fn new() -> Self {
        let mailbox = Arc::new((Mutex::new(None), Condvar::new()));
        let (res_tx, res_rx) = mpsc::channel::<Response>();
        let worker_mailbox = Arc::clone(&mailbox);
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);

        let worker = thread::Builder::new()
            .name("Album art worker".to_string())
            .spawn(move || worker_loop(worker_mailbox, res_tx, worker_cancel))
            .expect("failed to spawn album art worker");

        Self {
            mailbox,
            rx: res_rx,
            generation: 0,
            current_url: None,
            last_background_target: None,
            last_foreground_target: None,
            background: None,
            foreground: None,
            palette: None,
            loading: false,
            source_ready: false,
            source_failed: false,
            background_failed: false,
            foreground_failed: false,
            worker: Some(worker),
            cancel,
        }
    }

    /// Called once per draw with the current source URL and both presentation
    /// targets. The latest demand overwrites the worker mailbox and this call
    /// never waits for network or image work.
    pub fn sync(
        &mut self,
        url: Option<&str>,
        background_target: Option<Size>,
        foreground_target: Option<Size>,
    ) {
        let url_changed = self.current_url.as_deref() != url;
        let targets_changed = self.last_background_target != background_target
            || self.last_foreground_target != foreground_target;

        if url_changed || targets_changed {
            debug!(
                "Album art request updated: url_changed={}, targets_changed={}",
                url_changed, targets_changed
            );
            // New track/art or mode change: bump generation so any older in-flight result is
            // recognized as stale and discarded on arrival.
            self.generation = self.generation.wrapping_add(1);
            self.current_url = url.map(str::to_owned);
            self.last_background_target = background_target;
            self.last_foreground_target = foreground_target;

            if url_changed {
                // Source-owned state must never bleed into a different track.
                self.background = None;
                self.foreground = None;
                self.palette = None;
                self.source_ready = false;
                self.source_failed = false;
                self.background_failed = false;
                self.foreground_failed = false;
            }

            // A hidden presentation has no valid target. Clear it eagerly so
            // it cannot reappear later with a target from an older layout.
            if background_target.is_none() {
                self.background = None;
            }
            if foreground_target.is_none() {
                self.foreground = None;
            }

            match url {
                Some(url) => {
                    if background_target.is_none() && foreground_target.is_none() {
                        self.loading = false;
                    } else {
                        self.loading = true;
                        self.dispatch(url.to_owned(), background_target, foreground_target);
                    }
                }
                None => {
                    debug!("No art URL provided");
                    self.loading = false;
                    self.source_ready = false;
                }
            }
        }

        self.drain();
    }

    /// Send a request to the worker. A closed channel means the worker died;
    /// log it and fall back to text rather than blocking or panicking.
    fn dispatch(
        &mut self,
        url: String,
        background_target: Option<Size>,
        foreground_target: Option<Size>,
    ) {
        let request = Request {
            generation: self.generation,
            url,
            background_target,
            foreground_target,
        };
        let (lock, wake) = &*self.mailbox;
        if let Ok(mut pending) = lock.lock() {
            *pending = Some(request);
            wake.notify_one();
        } else {
            warn!("Album art worker mailbox poisoned; showing text fallback");
            self.loading = false;
            self.source_failed = true;
        }
    }

    /// Drain any finished responses without blocking. Only the response that
    /// matches the latest generation is applied; everything else is stale.
    fn drain(&mut self) {
        loop {
            match self.rx.try_recv() {
                Ok(response) => {
                    debug!(
                        "Received art response: gen={}, protocol={:?}",
                        response.generation,
                        response.background.is_some() || response.foreground.is_some()
                    );
                    self.apply_response(response);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    warn!("Album art worker disconnected");
                    self.source_failed = true;
                    break;
                }
            }
        }
    }

    fn apply_response(&mut self, response: Response) {
        if response.generation != self.generation {
            debug!(
                "Discarding stale art: response_gen={} current_gen={}",
                response.generation, self.generation
            );
            return;
        }
        if self.current_url.as_deref() != Some(response.url.as_str()) {
            return;
        }
        self.palette = response.palette.or(self.palette);
        self.source_ready = response.source_ready;
        self.source_failed = !response.source_ready;
        let background_missing = response.background.is_none();
        let foreground_missing = response.foreground.is_none();
        // A failed regeneration must not erase a usable same-source estimate.
        // Hidden targets are cleared eagerly by `sync`.
        if let (Some(target), Some(background)) = (response.background_target, response.background)
        {
            if self.last_background_target == Some(target) {
                self.background = Some(StoredProtocol {
                    target,
                    protocol: background.protocol,
                    cover: background.cover,
                });
                self.background_failed = false;
            }
        }
        if let (Some(target), Some(foreground)) = (response.foreground_target, response.foreground)
        {
            if self.last_foreground_target == Some(target) {
                self.foreground = Some(StoredProtocol {
                    target,
                    protocol: foreground.protocol,
                    cover: None,
                });
                self.foreground_failed = false;
            }
        }
        self.background_failed |= response.background_target.is_some() && background_missing;
        self.foreground_failed |= response.foreground_target.is_some() && foreground_missing;
        self.loading = false;
    }

    /// Whether the art is still being fetched/decoded.
    pub fn is_loading(&self) -> bool {
        self.loading
    }

    /// Whether there is a URL but it could not be shown (failure/too small).
    pub fn is_unavailable(&self) -> bool {
        self.source_failed
            || (self.last_background_target.is_some() && self.background_failed)
            || (self.last_foreground_target.is_some() && self.foreground_failed)
    }

    #[cfg(test)]
    pub(crate) fn unavailable_for_test(url: &str) -> Self {
        let mut art = Self::new();
        art.sync(Some(url), None, None);
        art.source_failed = true;
        art
    }

    /// Borrow the ready [`Image`] widget for rendering. Returns `None` unless
    /// [`Self::is_ready`] holds. The widget is stateless, so rendering it in
    /// the draw closure can never block.
    pub fn background_image(&self) -> Option<Image<'_>> {
        self.background.as_ref().and_then(|stored| {
            protocol_matches_target(stored, self.last_background_target)
                .then(|| Image::new(&stored.protocol))
        })
    }

    /// Cells of the background image that hold the sharp cover, relative to
    /// the background target's origin.
    ///
    /// `None` unless [`Self::background_image`] would draw, so callers never
    /// pair a cover rectangle with a stale or missing image.
    pub fn background_cover(&self) -> Option<Rect> {
        self.background.as_ref().and_then(|stored| {
            protocol_matches_target(stored, self.last_background_target)
                .then_some(stored.cover)
                .flatten()
        })
    }

    /// Build a handle whose immersive background is already encoded from
    /// `image` at `target`, exactly as the worker would, for render tests.
    #[cfg(test)]
    pub(crate) fn background_ready_for_test(
        url: &str,
        target: Size,
        image: DynamicImage,
        palette: Option<ArtPalette>,
    ) -> Self {
        // Set the demand directly rather than through `sync`, so the worker
        // is never asked to fetch the test URL.
        let mut art = Self::new();
        art.current_url = Some(url.to_owned());
        art.last_background_target = Some(target);
        let source = Source {
            url: url.to_owned(),
            image: Arc::new(image),
            palette,
        };
        let presentation = build_protocol(&Picker::halfblocks(), &source, target, true)
            .expect("test background encodes");
        art.background = Some(StoredProtocol {
            target,
            protocol: presentation.protocol,
            cover: presentation.cover,
        });
        art.palette = palette;
        art.loading = false;
        art.source_ready = true;
        art
    }

    pub fn foreground_image(&self) -> Option<Image<'_>> {
        self.foreground.as_ref().and_then(|stored| {
            protocol_matches_target(stored, self.last_foreground_target)
                .then(|| Image::new(&stored.protocol))
        })
    }

    /// Return the extracted accent color if available.
    ///
    /// This is the palette's primary member, kept as a distinct accessor so
    /// callers that only need one color are unaffected by the palette.
    pub fn accent_color(&self) -> Option<ratatui::style::Color> {
        self.palette.map(|palette| palette.primary)
    }

    /// The palette to draw with right now, including the pre-art placeholder.
    ///
    /// Cached alongside the decoded source, so repeated calls during a frame are
    /// a `Copy` of four colors and never rescan the image. Falls back to the
    /// per-URL pending color while the art loads, then to a neutral grey,
    /// matching [`Self::display_color`] so the chrome never jumps between
    /// unrelated colors.
    pub fn display_palette(&self) -> ArtPalette {
        self.palette
            .unwrap_or_else(|| ArtPalette::from_base_color(self.display_color()))
    }

    pub fn display_color(&self) -> ratatui::style::Color {
        self.accent_color()
            .or_else(|| self.current_url.as_deref().map(pending_color))
            .unwrap_or(ratatui::style::Color::Rgb(128, 128, 128))
    }
}

impl Drop for AlbumArt {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Ok(mut pending) = self.mailbox.0.lock() {
            *pending = Some(Request {
                generation: u64::MAX,
                url: String::new(),
                background_target: None,
                foreground_target: None,
            });
            self.mailbox.1.notify_one();
        }
        // Do not join here: an in-progress raw HTTP read can only observe
        // cancellation after its finite request timeout. Dropping the handle
        // detaches the worker; it owns only bounded mailbox/cache state and
        // will exit at its next cancellation checkpoint.
        let _ = self.worker.take();
    }
}

/// The worker consumes the latest mailbox demand, checkpoints it after source
/// loading and between presentation builds, then sends tagged results back.
fn worker_loop(
    mailbox: Arc<(Mutex<Option<Request>>, Condvar)>,
    tx: Sender<Response>,
    cancel: Arc<AtomicBool>,
) {
    debug!("Album art worker thread started");
    // The halfblocks picker needs no terminal query and no native backend.
    let picker = Picker::halfblocks();
    let mut sources = SourceCache::new();
    let mut variants = VariantCache::new();

    loop {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let request = {
            let (lock, wake) = &*mailbox;
            let mut pending = match lock.lock() {
                Ok(pending) => pending,
                Err(_) => return,
            };
            while pending.is_none() {
                pending = match wake.wait(pending) {
                    Ok(pending) => pending,
                    Err(_) => return,
                };
            }
            pending.take().expect("checked above")
        };
        if request.url.is_empty() && request.generation == u64::MAX {
            return;
        }
        if cancel.load(Ordering::Acquire) {
            return;
        }
        debug!("Worker received request for art: {}", request.url);

        let source = match sources.get(&request.url) {
            Some(source) => Some(source),
            None => match load_source(&request.url) {
                Ok(source) => {
                    sources.insert(source);
                    sources.get(&request.url)
                }
                Err(()) => None,
            },
        };
        if cancel.load(Ordering::Acquire) || newer_request_available(&mailbox, request.generation) {
            continue;
        }
        let source_ready = source.is_some();
        let (background, foreground, palette) = match source.as_ref() {
            Some(source) => {
                let background = request.background_target.and_then(|target| {
                    if let Some(presentation) = variants.get(&request.url, target, true) {
                        Some(presentation)
                    } else if cancel.load(Ordering::Acquire)
                        || newer_request_available(&mailbox, request.generation)
                    {
                        None
                    } else {
                        let presentation = build_protocol(&picker, source, target, true)?;
                        variants.insert(&request.url, target, true, presentation.clone());
                        Some(presentation)
                    }
                });
                let foreground = request.foreground_target.and_then(|target| {
                    if let Some(presentation) = variants.get(&request.url, target, false) {
                        Some(presentation)
                    } else if cancel.load(Ordering::Acquire)
                        || newer_request_available(&mailbox, request.generation)
                    {
                        None
                    } else {
                        let presentation = build_protocol(&picker, source, target, false)?;
                        variants.insert(&request.url, target, false, presentation.clone());
                        Some(presentation)
                    }
                });
                (background, foreground, source.palette)
            }
            None => (None, None, None),
        };
        let response = Response {
            generation: request.generation,
            url: request.url,
            background_target: request.background_target,
            foreground_target: request.foreground_target,
            background,
            foreground,
            palette,
            source_ready,
        };
        if tx.send(response).is_err() {
            // TUI is gone; stop working.
            debug!("Album art result channel closed; worker exiting");
            return;
        }
    }
}

/// Fetch and decode one source. Presentation encoding is deliberately separate
/// so a resize does not repeat source processing.
fn load_source(url: &str) -> Result<Source, ()> {
    let bytes = match fetch_bytes(url) {
        Ok(bytes) => bytes,
        Err(error) => {
            warn!("Album art fetch failed for {url}: {error}");
            return Err(());
        }
    };

    if bytes.len() > MAX_SOURCE_BYTES {
        warn!("Album art source exceeds byte limit for {url}");
        return Err(());
    }

    let dims = image::ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|error| {
            warn!("Album art format check failed for {url}: {error}");
        })?
        .into_dimensions()
        .map_err(|error| {
            warn!("Album art dimension probe failed for {url}: {error}");
        })?;
    if !validate_source_dimensions(dims.0, dims.1) {
        warn!("Album art source exceeds dimension limit for {url}");
        return Err(());
    }

    let image = image::ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|error| {
            warn!("Album art format check failed for {url}: {error}");
        })?
        .decode()
        .map_err(|error| {
            warn!("Album art decode failed for {url}: {error}");
        })?;
    let (width, height) = image.dimensions();
    if !validate_source_dimensions(width, height) {
        warn!("Album art source exceeds dimension limit for {url}");
        return Err(());
    }

    Ok(Source {
        url: url.to_owned(),
        palette: extract_accent_palette(&image),
        image: Arc::new(image),
    })
}

fn build_protocol(
    picker: &Picker,
    source: &Source,
    target: Size,
    immersive: bool,
) -> Option<Presentation> {
    let dyn_img = &source.image;

    // Calculate target pixel dimensions based on terminal font size
    let font_size = picker.font_size();
    let target_px_w = (target.width as u32) * font_size.width as u32;
    let target_px_h = (target.height as u32) * font_size.height as u32;

    debug!(
        "Calculating art pixels: target_cells={}x{}, font_size={}x{}, result_px={}x{}",
        target.width, target.height, font_size.width, font_size.height, target_px_w, target_px_h
    );

    if target_px_w == 0 || target_px_h == 0 {
        debug!("Returning None due to zero pixel dimensions");
        return None;
    }

    if !immersive {
        // Standard art: just resize and encode the sharp image
        let (fg_w, fg_h) = fit_dimensions(dyn_img.dimensions(), (target_px_w, target_px_h), false);

        let fg_img = dyn_img
            .resize_exact(fg_w, fg_h, image::imageops::FilterType::Lanczos3)
            .to_rgba8();
        return match picker.new_protocol(
            DynamicImage::ImageRgba8(fg_img),
            Size::new(target.width, target.height),
            Resize::Fit(None),
        ) {
            Ok(protocol) => Some(Presentation {
                protocol,
                cover: None,
            }),
            Err(error) => {
                warn!("Album art encode failed for {}: {error}", source.url);
                None
            }
        };
    }

    // --- Immersive Background Implementation ---
    // 1. Create a blurred background that "covers" the target area
    // Pre-crop extreme aspect ratios before resizing so a wide/tall banner
    // cannot trigger an unbounded intermediate buffer allocation.
    let (raw_w, raw_h) = dyn_img.dimensions();
    let max_aspect_ratio = 2.0_f32;
    let target_aspect = target_px_w.max(1) as f32 / target_px_h.max(1) as f32;
    let max_crop_w = ((raw_h as f32 * target_aspect * max_aspect_ratio).ceil() as u32).max(1);
    let max_crop_h = ((raw_w as f32 / (target_aspect / max_aspect_ratio)).ceil() as u32).max(1);
    let cropped_src: DynamicImage;
    let bg_src: &DynamicImage = if raw_w > max_crop_w {
        let x = (raw_w - max_crop_w) / 2;
        cropped_src = DynamicImage::ImageRgba8(
            image::imageops::crop_imm(&**dyn_img, x, 0, max_crop_w, raw_h).to_image(),
        );
        &cropped_src
    } else if raw_h > max_crop_h {
        let y = (raw_h - max_crop_h) / 2;
        cropped_src = DynamicImage::ImageRgba8(
            image::imageops::crop_imm(&**dyn_img, 0, y, raw_w, max_crop_h).to_image(),
        );
        &cropped_src
    } else {
        dyn_img.as_ref()
    };
    let img_dims = dyn_img.dimensions();
    let (bg_w, bg_h) = fit_dimensions(bg_src.dimensions(), (target_px_w, target_px_h), true);

    let mut bg_img = bg_src
        .resize_exact(bg_w, bg_h, image::imageops::FilterType::Lanczos3)
        .to_rgba8();

    // Apply a strong blur to the background
    // We use a smaller sigma for performance, but enough to create the immersive feel
    bg_img = image::imageops::blur(&bg_img, 10.0);

    // Dim the background to ensure text legibility (simulating translucency)
    // Since Ratatui doesn't support alpha blending, we bake the dimming into the image.
    for pixel in bg_img.pixels_mut() {
        pixel[0] = (pixel[0] as f32 * 0.4) as u8;
        pixel[1] = (pixel[1] as f32 * 0.4) as u8;
        pixel[2] = (pixel[2] as f32 * 0.4) as u8;
    }

    // Crop the blurred background to the exact target size
    let offset_x = bg_w.saturating_sub(target_px_w) / 2;
    let offset_y = bg_h.saturating_sub(target_px_h) / 2;
    let cropped_bg =
        image::imageops::crop_imm(&bg_img, offset_x, offset_y, target_px_w, target_px_h).to_image();

    // 2. Create a sharp foreground that "fits" the target area
    let (fg_w, fg_h) = fit_dimensions(img_dims, (target_px_w, target_px_h), false);

    let fg_img = dyn_img.resize_exact(fg_w, fg_h, image::imageops::FilterType::Lanczos3);

    // 3. Composite foreground onto background
    let mut final_img = cropped_bg;
    let paste_x = (target_px_w - fg_w) / 2;
    let paste_y = (target_px_h - fg_h) / 2;
    image::imageops::overlay(&mut final_img, &fg_img, paste_x as i64, paste_y as i64);
    let cover = cover_cells(
        (paste_x, paste_y, fg_w, fg_h),
        (font_size.width, font_size.height),
        target,
    );

    // Encode the final composite image into the protocol
    match picker.new_protocol(
        DynamicImage::ImageRgba8(final_img),
        Size::new(target.width, target.height),
        Resize::Fit(None),
    ) {
        Ok(protocol) => Some(Presentation { protocol, cover }),
        Err(error) => {
            warn!("Album art encode failed for {}: {error}", source.url);
            None
        }
    }
}

/// Fit `(img_w, img_h)` inside or covering `(target_w, target_h)`, always >= 1 px.
fn fit_dimensions(
    (img_w, img_h): (u32, u32),
    (target_w, target_h): (u32, u32),
    cover: bool,
) -> (u32, u32) {
    let img_aspect = img_w.max(1) as f32 / img_h.max(1) as f32;
    let target_aspect = target_w.max(1) as f32 / target_h.max(1) as f32;
    let match_width = if cover {
        img_aspect <= target_aspect
    } else {
        img_aspect > target_aspect
    };
    if match_width {
        let w = target_w.max(1);
        let h = ((w as f32 / img_aspect) as u32).max(1);
        (
            w,
            if cover {
                h.max(target_h)
            } else {
                h.min(target_h.max(1))
            },
        )
    } else {
        let h = target_h.max(1);
        let w = ((h as f32 * img_aspect) as u32).max(1);
        (
            if cover {
                w.max(target_w)
            } else {
                w.min(target_w.max(1))
            },
            h,
        )
    }
}

/// Cell rectangle that contains every sharp-cover pixel of a composite.
///
/// Edges round outward so the resampled halfblock border, which blends a
/// little blur into the first and last cover cells, is still treated as cover.
fn cover_cells(
    (px, py, pw, ph): (u32, u32, u32, u32),
    (font_w, font_h): (u16, u16),
    target: Size,
) -> Option<Rect> {
    let (font_w, font_h) = (u32::from(font_w.max(1)), u32::from(font_h.max(1)));
    let x0 = (px / font_w).min(u32::from(target.width));
    let y0 = (py / font_h).min(u32::from(target.height));
    let x1 = (px + pw).div_ceil(font_w).min(u32::from(target.width));
    let y1 = (py + ph).div_ceil(font_h).min(u32::from(target.height));
    (x1 > x0 && y1 > y0)
        .then(|| Rect::new(x0 as u16, y0 as u16, (x1 - x0) as u16, (y1 - y0) as u16))
}

fn pending_color(url: &str) -> ratatui::style::Color {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in url.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    const PALETTE: [(u8, u8, u8); 6] = [
        (64, 96, 160),
        (96, 64, 160),
        (160, 64, 128),
        (160, 96, 64),
        (64, 128, 160),
        (128, 64, 160),
    ];
    let (r, g, b) = PALETTE[(hash as usize) % PALETTE.len()];
    ratatui::style::Color::Rgb(r, g, b)
}

/// Extract a deterministic accent palette from the album art.
///
/// This performs exactly one downscale and one histogram pass, the same cost as
/// the previous single-color extraction. The scored bin list is reused to pick a
/// second, hue-separated art color, so the palette costs no extra image work.
fn extract_accent_palette(img: &image::DynamicImage) -> Option<ArtPalette> {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return None;
    }

    // 1. Downscale to a small thumbnail for efficient processing
    let thumbnail = img.resize_exact(64, 64, image::imageops::FilterType::Nearest);
    let rgba = thumbnail.to_rgba8();

    // 2. Quantize colors into bins to find cohesive regions
    // We use 4 bits per channel (16 levels), creating 16^3 = 4096 possible bins.
    let mut bins = std::collections::HashMap::new();
    let mut total_pixels = 0u32;

    for pixel in rgba.pixels() {
        let r = pixel[0] >> 4;
        let g = pixel[1] >> 4;
        let b = pixel[2] >> 4;
        *bins.entry((r, g, b)).or_insert(0u32) += 1;
        total_pixels += 1;
    }

    // 3. Score each bin to find the best accent
    let mut scored: Vec<((u8, u8, u8), f32)> = Vec::with_capacity(bins.len());

    for (&(qr, qg, qb), &count) in bins.iter() {
        // Reconstruct representative RGB from quantized bin
        let r = (qr << 4) as f32;
        let g = (qg << 4) as f32;
        let b = (qb << 4) as f32;

        // Perceptual Luma (standard coefficients)
        let luma = 0.299 * r + 0.587 * g + 0.114 * b;
        let normalized_luma = luma / 255.0;

        // Saturation: (max - min) / max
        let max_c = r.max(g).max(b);
        let min_c = r.min(g).min(b);
        let saturation = if max_c > 0.0 {
            (max_c - min_c) / max_c
        } else {
            0.0
        };

        // Legibility: prefer colors in the middle range (avoid too dark/light)
        // Linear penalty that hits 0 at luma 0.0 and 1.0
        let legibility = (1.0 - (normalized_luma - 0.5).abs() * 2.0).max(0.0);

        if legibility <= 0.0 {
            continue;
        }

        // Score = sqrt(population) * saturation^1.6 * legibility
        let population = count as f32 / total_pixels as f32;
        let score = population.sqrt() * saturation.powf(1.6) * legibility;

        scored.push(((qr, qg, qb), score));
    }

    // Rank by score, breaking ties on the bin key so the ordering (and therefore
    // the palette) is identical for identical artwork regardless of HashMap
    // iteration order.
    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });

    let best_bin = scored.first()?.0;

    // 4. Average the original pixels in the winning bin for a smoother color
    let base = average_bin(&rgba, best_bin)?;
    let base_hue = rgb_to_hsv(base.0, base.1, base.2).0;

    // 5. Reuse the ranking to find the best-scoring bin whose hue is clearly
    // separated from the winner. This is the artwork's own second color.
    let second = scored
        .iter()
        .skip(1)
        .filter_map(|&(bin, _)| average_bin(&rgba, bin))
        .find(|&(r, g, b)| {
            let (hue, saturation, _) = rgb_to_hsv(r, g, b);
            saturation >= ACCENT_CHROMA_EPSILON
                && hue_distance(hue, base_hue) >= PALETTE_MIN_HUE_SEPARATION
        });

    // The UI palette is built from the hue complements of the art colors, so
    // foreground text contrasts against the art instead of blending into it.
    let base_complement = complement_rgb(base.0, base.1, base.2);
    let second_complement = second.map(|(r, g, b)| complement_rgb(r, g, b));

    Some(ArtPalette::from_parts(base_complement, second_complement))
}

/// Average the true pixel values that fall inside one quantized bin, so the
/// resulting color is smoother than the bin's representative corner.
fn average_bin(rgba: &image::RgbaImage, bin: (u8, u8, u8)) -> Option<(u8, u8, u8)> {
    let mut sum_r = 0u64;
    let mut sum_g = 0u64;
    let mut sum_b = 0u64;
    let mut count = 0u64;

    for pixel in rgba.pixels() {
        if (pixel[0] >> 4, pixel[1] >> 4, pixel[2] >> 4) == bin {
            sum_r += pixel[0] as u64;
            sum_g += pixel[1] as u64;
            sum_b += pixel[2] as u64;
            count += 1;
        }
    }

    let count = std::num::NonZeroU64::new(count)?;
    Some((
        (sum_r / u64::from(count)) as u8,
        (sum_g / u64::from(count)) as u8,
        (sum_b / u64::from(count)) as u8,
    ))
}

/// Convert 8-bit RGB to HSV, with hue in degrees `[0, 360)` and saturation and
/// value in `[0, 1]`.
///
/// Hue is undefined for achromatic input (`r == g == b`) and is reported as
/// `0.0` with a saturation of `0.0`, so callers can detect the greyscale case.
pub(crate) fn rgb_to_hsv(r: u8, g: u8, b: u8) -> (f32, f32, f32) {
    let r = r as f32 / 255.0;
    let g = g as f32 / 255.0;
    let b = b as f32 / 255.0;

    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;

    let hue = if delta <= 0.0 {
        // Achromatic: no meaningful hue to rotate.
        0.0
    } else if max == r {
        60.0 * (((g - b) / delta) % 6.0)
    } else if max == g {
        60.0 * (((b - r) / delta) + 2.0)
    } else {
        60.0 * (((r - g) / delta) + 4.0)
    };

    let hue = if hue < 0.0 { hue + 360.0 } else { hue };
    let saturation = if max > 0.0 { delta / max } else { 0.0 };

    (hue, saturation, max)
}

/// Convert HSV back to 8-bit RGB. Hue is wrapped into `[0, 360)`; saturation
/// and value are clamped to `[0, 1]`.
pub(crate) fn hsv_to_rgb(hue: f32, saturation: f32, value: f32) -> (u8, u8, u8) {
    let hue = hue.rem_euclid(360.0);
    let saturation = saturation.clamp(0.0, 1.0);
    let value = value.clamp(0.0, 1.0);

    let chroma = value * saturation;
    let sector = hue / 60.0;
    let x = chroma * (1.0 - ((sector % 2.0) - 1.0).abs());
    let m = value - chroma;

    let (r, g, b) = match sector as u32 {
        0 => (chroma, x, 0.0),
        1 => (x, chroma, 0.0),
        2 => (0.0, chroma, x),
        3 => (0.0, x, chroma),
        4 => (x, 0.0, chroma),
        _ => (chroma, 0.0, x),
    };

    let to_byte = |c: f32| ((c + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    (to_byte(r), to_byte(g), to_byte(b))
}

/// Relative luminance per WCAG 2.1, used to reason about contrast rather than
/// guessing from raw channel values.
fn relative_luminance(r: u8, g: u8, b: u8) -> f32 {
    fn linearize(channel: u8) -> f32 {
        let c = channel as f32 / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * linearize(r) + 0.7152 * linearize(g) + 0.0722 * linearize(b)
}

/// WCAG contrast ratio between two colors, in the range `[1.0, 21.0]`.
///
/// The palette itself now works in luminance directly via
/// [`luminance_for_contrast`], so this remains as the independent check that the
/// luminance targets really produce the readability and separation they claim.
#[cfg(test)]
fn contrast_ratio(a: (u8, u8, u8), b: (u8, u8, u8)) -> f32 {
    let la = relative_luminance(a.0, a.1, a.2);
    let lb = relative_luminance(b.0, b.1, b.2);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// The background the palette is judged against.
///
/// The terminal default is near black, and in immersive mode the art behind the
/// text is already baked down to 40% brightness, so black is the honest
/// reference for a contrast floor.
const PALETTE_REFERENCE_BACKGROUND: (u8, u8, u8) = (0, 0, 0);

/// Shortest absolute distance between two hues, in degrees `[0, 180]`.
fn hue_distance(a: f32, b: f32) -> f32 {
    let raw = (a - b).rem_euclid(360.0);
    if raw > 180.0 {
        360.0 - raw
    } else {
        raw
    }
}

/// Signed shortest rotation from `from` to `to`, in degrees `(-180, 180]`.
///
/// The sign is what matters: it tells the palette which way around the color
/// wheel the artwork's second hue actually lies, so the derived roles can fan
/// along the art's own hue axis instead of an arbitrary fixed direction.
fn signed_hue_delta(from: f32, to: f32) -> f32 {
    let raw = (to - from).rem_euclid(360.0);
    if raw > 180.0 {
        raw - 360.0
    } else {
        raw
    }
}

/// Minimum contrast for body text drawn in a palette color.
const PALETTE_TEXT_MIN_CONTRAST: f32 = 4.5;
/// Minimum contrast for the single most emphasized element per frame.
const PALETTE_EMPHASIS_MIN_CONTRAST: f32 = 7.0;
/// Minimum contrast for structural chrome: labels, headers, rules.
const PALETTE_STRUCTURE_MIN_CONTRAST: f32 = 3.0;
/// Hue offset for the analogous fallback when the art has no usable second hue.
const PALETTE_ANALOGOUS_HUE_SHIFT: f32 = -32.0;
/// A second art color must sit at least this far from the primary hue to be
/// worth using; closer than this and it just looks like the primary.
const PALETTE_MIN_HUE_SEPARATION: f32 = 25.0;

/// How far `bright` leans along the art's own hue axis, toward `secondary`.
///
/// Luminance alone made `bright` and `muted` read as one accent at three
/// brightnesses. Leaning them apart in hue as well gives the palette four
/// colors instead of one color and a dimmer switch. The shift is deliberately
/// smaller than [`PALETTE_MIN_HUE_SEPARATION`]: it should read as a warmer or
/// cooler relative of the primary, not as an unrelated third color.
const PALETTE_BRIGHT_HUE_SHIFT: f32 = 20.0;
/// How far `muted` leans along the art's hue axis, away from `secondary`.
///
/// Slightly larger than the bright shift because `muted` is also desaturated,
/// and desaturation costs perceived hue, so it needs more rotation to land as
/// visibly its own tone.
const PALETTE_MUTED_HUE_SHIFT: f32 = 28.0;

/// Target relative luminance for each role.
///
/// These are *luminance* targets rather than HSV value targets on purpose. HSV
/// value is not perceptual: pure yellow and pure blue both sit at value 1.0 but
/// differ in luminance by more than 12x (0.93 vs 0.07). Deriving the roles by
/// value therefore produced wildly different separation per hue, and at
/// saturated hues it produced almost none at all, because the contrast floor had
/// already pushed value near 1.0 before the "bright" transform ran. Targeting
/// luminance directly makes the spacing between roles identical for every hue.
///
/// The levels form a geometric ladder in `luminance + 0.05`, so every adjacent
/// pair clears the same contrast ratio (~1.64) rather than being eyeballed. That
/// is comfortably past the point where two foreground colors read as one.
const PALETTE_MUTED_LUMINANCE: f32 = 0.10;
const PALETTE_SECONDARY_LUMINANCE: f32 = 0.20;
const PALETTE_PRIMARY_LUMINANCE: f32 = 0.36;
const PALETTE_BRIGHT_LUMINANCE: f32 = 0.68;

/// Saturation scale for the muted structural variant, so it reads as quieter
/// chrome rather than just a darker copy of the accent.
const PALETTE_MUTED_SATURATION_SCALE: f32 = 0.60;

/// Smallest contrast ratio at which two foreground colors still read as
/// different colors rather than one flat accent.
const PALETTE_MIN_ROLE_SEPARATION: f32 = 1.6;
/// Base color of [`ArtPalette::fixed_theme`].
const FIXED_THEME_BASE: ratatui::style::Color = ratatui::style::Color::Rgb(0, 175, 175);

/// Luminance required to reach `ratio` against the reference background.
///
/// Inverts the WCAG formula, so the aesthetic luminance targets below can be
/// clamped to the readability floors instead of duplicating them by hand.
fn luminance_for_contrast(ratio: f32) -> f32 {
    let reference = relative_luminance(
        PALETTE_REFERENCE_BACKGROUND.0,
        PALETTE_REFERENCE_BACKGROUND.1,
        PALETTE_REFERENCE_BACKGROUND.2,
    );
    ratio * (reference + 0.05) - 0.05
}

/// Build an RGB color that keeps `hue` and, where possible, `saturation`, while
/// landing as close as possible to `target_luminance`.
///
/// Luminance rises monotonically with both value and lightness-through-
/// desaturation, so this brightens by value first and only desaturates when a
/// fully bright version of the hue is still too dark. That ordering keeps colors
/// as saturated as the target allows, which matters because a desaturated
/// palette stops looking art-derived.
fn with_luminance(hue: f32, saturation: f32, target_luminance: f32) -> (u8, u8, u8) {
    let target = target_luminance.clamp(0.0, 1.0);
    let luminance_of = |s: f32, v: f32| {
        let (r, g, b) = hsv_to_rgb(hue, s, v);
        relative_luminance(r, g, b)
    };

    // Can this hue reach the target at its current saturation?
    if luminance_of(saturation, 1.0) >= target {
        let mut low = 0.0f32;
        let mut high = 1.0f32;
        for _ in 0..24 {
            let mid = (low + high) / 2.0;
            if luminance_of(saturation, mid) < target {
                low = mid;
            } else {
                high = mid;
            }
        }
        return hsv_to_rgb(hue, saturation, high);
    }

    // Fully bright is still too dark, e.g. a deep blue. The only remaining way
    // to gain luminance is to desaturate toward white.
    let mut low = 0.0f32;
    let mut high = saturation;
    for _ in 0..24 {
        let mid = (low + high) / 2.0;
        if luminance_of(mid, 1.0) < target {
            high = mid;
        } else {
            low = mid;
        }
    }
    hsv_to_rgb(hue, low, 1.0)
}

/// A small palette derived entirely from one album cover.
///
/// Every member traces back to colors the artwork actually contains. `primary`
/// is the complement of the dominant art color and `secondary` is the
/// complement of a genuinely distinct second art color when the cover has one.
/// Those two define a hue axis, and `bright`/`muted` are placed along that same
/// axis rather than being pure luminance copies of `primary`, so the four
/// members differ in color and not only in brightness. The members also sit at
/// deliberately separated luminance levels, and each is contrast-checked
/// against a near-black terminal so foreground text stays readable.
///
/// Greyscale art has no hue axis to fan across, so the hue transforms collapse
/// to no-ops and the luminance ladder alone carries the separation, which yields
/// four useful neutral shades instead of one grey.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArtPalette {
    /// Complement of the dominant art color. Carries the active row, metadata
    /// values, and help keys.
    pub primary: ratatui::style::Color,
    /// Complement of a second art color, or an analogous shift of `primary`,
    /// held one luminance step below it. Used for icons and metrics so they read
    /// as related but clearly subordinate.
    pub secondary: ratatui::style::Color,
    /// Dimmed, partly desaturated structural variant for labels, album headers,
    /// and rules. Leans away from `secondary` on the art's hue axis so it is not
    /// just a darker primary.
    pub muted: ratatui::style::Color,
    /// Brightest variant, reserved for the now-playing title and seek fill.
    /// Leans toward `secondary` on the art's hue axis.
    pub bright: ratatui::style::Color,
}

impl ArtPalette {
    /// Build the full palette from an already-complemented base accent, and an
    /// optional second art-derived hue.
    fn from_parts(base: (u8, u8, u8), second: Option<(u8, u8, u8)>) -> Self {
        let (hue, saturation, _) = rgb_to_hsv(base.0, base.1, base.2);
        let saturation = if saturation >= ACCENT_CHROMA_EPSILON {
            saturation.max(ACCENT_MIN_SATURATION)
        } else {
            saturation
        };
        // Greyscale art has no hue to rotate. Rotating it anyway would invent a
        // color the cover does not contain, so the hue transforms are switched
        // off and the luminance ladder does all the separating.
        let is_chromatic = saturation >= ACCENT_CHROMA_EPSILON;

        // Prefer a hue the artwork actually contains; fall back to a controlled
        // analogous rotation when the art is effectively single-hue.
        let secondary_hue = match second.filter(|_| is_chromatic) {
            Some(candidate) => {
                let (candidate_hue, _, _) = rgb_to_hsv(candidate.0, candidate.1, candidate.2);
                if hue_distance(candidate_hue, hue) >= PALETTE_MIN_HUE_SEPARATION {
                    candidate_hue
                } else {
                    hue + PALETTE_ANALOGOUS_HUE_SHIFT
                }
            }
            None => hue + PALETTE_ANALOGOUS_HUE_SHIFT,
        };

        // The primary and secondary hues define this cover's own color axis.
        // `bright` and `muted` fan along it, which is what keeps the palette
        // from reading as one accent at four brightnesses. Using the sign of the
        // real delta means the fan direction is chosen by the artwork rather
        // than hardcoded, so a cover whose second hue is clockwise of the
        // primary gets a palette that leans clockwise too.
        let axis = if is_chromatic {
            signed_hue_delta(hue, secondary_hue).signum()
        } else {
            0.0
        };
        let bright_hue = hue + axis * PALETTE_BRIGHT_HUE_SHIFT;
        let muted_hue = hue - axis * PALETTE_MUTED_HUE_SHIFT;

        // Each role is placed at its own luminance level, so the hierarchy is
        // identical no matter which hue the artwork produced.
        let primary = with_luminance(
            hue,
            saturation,
            PALETTE_PRIMARY_LUMINANCE.max(luminance_for_contrast(PALETTE_TEXT_MIN_CONTRAST)),
        );
        let bright = with_luminance(
            bright_hue,
            saturation,
            PALETTE_BRIGHT_LUMINANCE.max(luminance_for_contrast(PALETTE_EMPHASIS_MIN_CONTRAST)),
        );
        let muted = with_luminance(
            muted_hue,
            saturation * PALETTE_MUTED_SATURATION_SCALE,
            PALETTE_MUTED_LUMINANCE.max(luminance_for_contrast(PALETTE_STRUCTURE_MIN_CONTRAST)),
        );
        // Sitting one luminance step below `primary` guarantees the two stay
        // distinguishable even for greyscale art, where a hue rotation alone
        // would be a no-op and the palette would collapse to a single color.
        let secondary = with_luminance(
            secondary_hue,
            saturation,
            PALETTE_SECONDARY_LUMINANCE.max(luminance_for_contrast(PALETTE_TEXT_MIN_CONTRAST)),
        );

        Self {
            primary: ratatui::style::Color::Rgb(primary.0, primary.1, primary.2),
            secondary: ratatui::style::Color::Rgb(secondary.0, secondary.1, secondary.2),
            muted: ratatui::style::Color::Rgb(muted.0, muted.1, muted.2),
            bright: ratatui::style::Color::Rgb(bright.0, bright.1, bright.2),
        }
    }

    /// Derive a palette from a single already-chosen accent color.
    ///
    /// `primary` is preserved exactly so callers that only have one color, such
    /// as the pending placeholder or a test, keep the color they asked for. The
    /// other roles are still spread around it, and `bright`/`muted` are nudged
    /// away if the caller's color happens to land on top of one of them.
    pub fn from_base_color(color: ratatui::style::Color) -> Self {
        match color {
            ratatui::style::Color::Rgb(r, g, b) => {
                let mut palette = Self::from_parts((r, g, b), None);
                palette.primary = color;
                palette.enforce_separation_from_primary((r, g, b));
                palette
            }
            // A non-RGB terminal color has no channels to transform, so the
            // whole palette collapses to it rather than inventing values.
            other => Self {
                primary: other,
                secondary: other,
                muted: other,
                bright: other,
            },
        }
    }

    /// The built-in palette used when art-derived colors are turned off.
    ///
    /// It never reads the artwork, so it is the same for every track. The base
    /// is an RGB teal rather than the terminal's named `Cyan`, because a named
    /// color has no channels to derive the other roles from and the palette
    /// would collapse to one color. This teal clears the text contrast floor
    /// against a black terminal, so `primary` stays readable as text.
    pub fn fixed_theme() -> Self {
        Self::from_base_color(FIXED_THEME_BASE)
    }

    /// Push `bright` and `muted` away from an externally supplied `primary`.
    ///
    /// Rebuild the ladder around an externally supplied `primary`.
    ///
    /// [`Self::from_base_color`] keeps the caller's exact color, which can land
    /// anywhere on the luminance scale, so the derived neighbors may no longer be
    /// separated from it. The pending placeholder colors are the real case: they
    /// are dark, so a `secondary` computed from the standard ladder ended up
    /// within a 1.04 contrast ratio of `primary`, which is invisible. This
    /// re-places every other role relative to the pinned primary without moving
    /// it.
    fn enforce_separation_from_primary(&mut self, primary: (u8, u8, u8)) {
        let primary_luminance = relative_luminance(primary.0, primary.1, primary.2);
        let (hue, saturation, _) = rgb_to_hsv(primary.0, primary.1, primary.2);
        // Step in "luminance + 0.05" space, which is what the contrast ratio is
        // actually defined over, so one step is exactly one separation unit.
        let shifted = |steps: i32| {
            let mut level = primary_luminance + 0.05;
            for _ in 0..steps.abs() {
                if steps > 0 {
                    level *= PALETTE_MIN_ROLE_SEPARATION;
                } else {
                    level /= PALETTE_MIN_ROLE_SEPARATION;
                }
            }
            (level - 0.05).clamp(0.0, 1.0)
        };

        // Keep the aesthetic targets when they are already far enough from the
        // pinned primary, and fall back to a relative step when they are not.
        // Each role keeps whatever hue `from_parts` gave it, so the art-derived
        // hue fan survives the luminance correction instead of every role
        // collapsing back onto the primary hue.
        let hue_of = |color: ratatui::style::Color| match color {
            ratatui::style::Color::Rgb(r, g, b) => {
                let (h, s, _) = rgb_to_hsv(r, g, b);
                (h, s)
            }
            _ => (hue, saturation),
        };

        let bright_target = shifted(1);
        if PALETTE_BRIGHT_LUMINANCE < bright_target {
            let (bright_hue, bright_saturation) = hue_of(self.bright);
            let lifted = with_luminance(bright_hue, bright_saturation, bright_target);
            self.bright = ratatui::style::Color::Rgb(lifted.0, lifted.1, lifted.2);
        }

        let secondary_target = shifted(-1);
        if PALETTE_SECONDARY_LUMINANCE > secondary_target {
            // Preserve whichever hue the secondary already carries, so an
            // art-derived second hue is not discarded by the luminance fix.
            let (secondary_hue, secondary_saturation) = hue_of(self.secondary);
            let dropped = with_luminance(secondary_hue, secondary_saturation, secondary_target);
            self.secondary = ratatui::style::Color::Rgb(dropped.0, dropped.1, dropped.2);
        }

        let muted_target = shifted(-2);
        if PALETTE_MUTED_LUMINANCE > muted_target {
            let (muted_hue, muted_saturation) = hue_of(self.muted);
            let dropped = with_luminance(muted_hue, muted_saturation, muted_target);
            self.muted = ratatui::style::Color::Rgb(dropped.0, dropped.1, dropped.2);
        }
    }
}

/// Minimum saturation kept for a color that already has some chroma, so the
/// complement still reads as a color rather than washing out to grey.
const ACCENT_MIN_SATURATION: f32 = 0.35;
/// Saturation below this is treated as greyscale and left alone.
const ACCENT_CHROMA_EPSILON: f32 = 0.08;
/// Minimum value, so a complement taken from very dark art stays readable.
const ACCENT_MIN_VALUE: f32 = 0.45;

/// Return the hue complement of an RGB color: rotate hue by 180 degrees and
/// gently lift saturation and value so the result stays legible as foreground
/// text.
///
/// Achromatic input has no hue to rotate, so it keeps `r == g == b` and only
/// receives the value floor.
fn complement_rgb(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
    let (hue, saturation, value) = rgb_to_hsv(r, g, b);

    let saturation = if saturation >= ACCENT_CHROMA_EPSILON {
        saturation.max(ACCENT_MIN_SATURATION)
    } else {
        saturation
    };

    hsv_to_rgb(hue + 180.0, saturation, value.max(ACCENT_MIN_VALUE))
}

static ALBUM_ART_CLIENT: std::sync::LazyLock<BlockingLimitedClient> =
    std::sync::LazyLock::new(|| BlockingLimitedClient::new(ALBUM_ART_HTTP_TIMEOUT));

/// Blocking HTTP GET for the cover-art bytes. Reuses a shared HTTPClient to pool
/// connections and keep coherent desktop headers across track changes.
fn fetch_bytes(url_str: &str) -> anyhow::Result<Vec<u8>> {
    let url = Url::parse(url_str)?;
    ALBUM_ART_CLIENT.fetch_limited(url, MAX_SOURCE_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Largest per-channel error tolerated across an HSV round trip. Quantizing
    /// back to 8 bits costs at most one step.
    const ROUND_TRIP_TOLERANCE: i32 = 1;

    fn assert_close(actual: (u8, u8, u8), expected: (u8, u8, u8), label: &str) {
        let diff = |a: u8, b: u8| (a as i32 - b as i32).abs();
        let within = diff(actual.0, expected.0) <= ROUND_TRIP_TOLERANCE
            && diff(actual.1, expected.1) <= ROUND_TRIP_TOLERANCE
            && diff(actual.2, expected.2) <= ROUND_TRIP_TOLERANCE;
        assert!(within, "{label}: got {actual:?}, expected ~{expected:?}");
    }

    #[test]
    fn rgb_to_hsv_maps_known_colors() {
        let (h, s, v) = rgb_to_hsv(255, 0, 0);
        assert!((h - 0.0).abs() < 0.01, "red hue: {h}");
        assert!((s - 1.0).abs() < 0.01, "red saturation: {s}");
        assert!((v - 1.0).abs() < 0.01, "red value: {v}");

        let (h, _, _) = rgb_to_hsv(0, 255, 0);
        assert!((h - 120.0).abs() < 0.01, "green hue: {h}");

        let (h, _, _) = rgb_to_hsv(0, 0, 255);
        assert!((h - 240.0).abs() < 0.01, "blue hue: {h}");
    }

    #[test]
    fn rgb_to_hsv_reports_greyscale_as_unsaturated() {
        for level in [0u8, 64, 128, 200, 255] {
            let (_, s, v) = rgb_to_hsv(level, level, level);
            assert!((s - 0.0).abs() < 0.001, "grey {level} saturation: {s}");
            assert!(
                (v - level as f32 / 255.0).abs() < 0.001,
                "grey {level} value: {v}"
            );
        }
    }

    #[test]
    fn hsv_round_trip_preserves_color() {
        let samples = [
            (255, 0, 0),
            (0, 255, 0),
            (0, 0, 255),
            (18, 52, 86),
            (200, 120, 40),
            (7, 200, 199),
            (128, 128, 128),
            (0, 0, 0),
            (255, 255, 255),
        ];

        for (r, g, b) in samples {
            let (h, s, v) = rgb_to_hsv(r, g, b);
            assert_close(hsv_to_rgb(h, s, v), (r, g, b), "round trip");
        }
    }

    #[test]
    fn complement_rotates_primary_hues_by_180_degrees() {
        // Red -> cyan, green -> magenta, blue -> yellow.
        let cases = [
            (255u8, 0u8, 0u8, 180.0f32),
            (0, 255, 0, 300.0),
            (0, 0, 255, 60.0),
        ];

        for (r, g, b, expected_hue) in cases {
            let (cr, cg, cb) = complement_rgb(r, g, b);
            let (hue, _, _) = rgb_to_hsv(cr, cg, cb);
            assert!(
                (hue - expected_hue).abs() < 1.0,
                "complement of ({r},{g},{b}) hue: got {hue}, expected {expected_hue}"
            );
        }
    }

    #[test]
    fn complement_is_an_involution_on_hue() {
        // Applying the complement twice returns to the original hue, even though
        // saturation and value may have been lifted for legibility.
        for (r, g, b) in [(200u8, 120u8, 40u8), (18, 52, 86), (7, 200, 199)] {
            let (original_hue, _, _) = rgb_to_hsv(r, g, b);
            let (r1, g1, b1) = complement_rgb(r, g, b);
            let (r2, g2, b2) = complement_rgb(r1, g1, b1);
            let (returned_hue, _, _) = rgb_to_hsv(r2, g2, b2);
            assert!(
                (returned_hue - original_hue).abs() < 1.5,
                "double complement of ({r},{g},{b}): {returned_hue} vs {original_hue}"
            );
        }
    }

    #[test]
    fn complement_keeps_greyscale_grey() {
        // Grey has no hue, so rotating it must not tint the result.
        let (r, g, b) = complement_rgb(128, 128, 128);
        assert_eq!((r, g, b), (128, 128, 128));
    }

    #[test]
    fn complement_lifts_dark_and_washed_out_colors_for_legibility() {
        // A near-black navy would be unreadable as foreground text.
        let (_, _, dark_value) = rgb_to_hsv(4, 6, 20);
        let (r, g, b) = complement_rgb(4, 6, 20);
        let (_, saturation, value) = rgb_to_hsv(r, g, b);
        assert!(
            value >= ACCENT_MIN_VALUE - 0.01,
            "value not lifted: {value}"
        );
        assert!(value > dark_value, "value should increase: {value}");
        assert!(
            saturation >= ACCENT_MIN_SATURATION - 0.01,
            "saturation not lifted: {saturation}"
        );
    }

    #[test]
    fn complement_output_stays_in_range() {
        // Sweep the cube coarsely; conversion must never panic or wrap around.
        for r in (0..=255u16).step_by(51) {
            for g in (0..=255u16).step_by(51) {
                for b in (0..=255u16).step_by(51) {
                    let (cr, cg, cb) = complement_rgb(r as u8, g as u8, b as u8);
                    let (_, _, value) = rgb_to_hsv(cr, cg, cb);
                    assert!(
                        value >= ACCENT_MIN_VALUE - 0.02,
                        "({r},{g},{b}) -> ({cr},{cg},{cb}) value {value}"
                    );
                }
            }
        }
    }

    fn rgb_parts(color: ratatui::style::Color) -> (u8, u8, u8) {
        match color {
            ratatui::style::Color::Rgb(r, g, b) => (r, g, b),
            other => panic!("expected an Rgb color, got {other:?}"),
        }
    }

    /// Build a two-tone test image: `major` over most of the canvas and `minor`
    /// in a corner block, so bin ranking is predictable.
    fn two_tone_image(major: (u8, u8, u8), minor: (u8, u8, u8)) -> DynamicImage {
        let mut buffer =
            image::RgbaImage::from_pixel(64, 64, image::Rgba([major.0, major.1, major.2, 255]));
        for y in 0..20 {
            for x in 0..20 {
                buffer.put_pixel(x, y, image::Rgba([minor.0, minor.1, minor.2, 255]));
            }
        }
        DynamicImage::ImageRgba8(buffer)
    }

    #[test]
    fn contrast_ratio_matches_known_reference_pairs() {
        // Black on white is the definitional maximum of 21:1.
        let extreme = contrast_ratio((0, 0, 0), (255, 255, 255));
        assert!((extreme - 21.0).abs() < 0.05, "black/white: {extreme}");
        // A color against itself has no contrast at all.
        assert!((contrast_ratio((80, 120, 200), (80, 120, 200)) - 1.0).abs() < 0.001);
    }

    #[test]
    fn with_luminance_hits_its_target_across_every_hue() {
        // The whole hierarchy depends on this being hue-independent, which is
        // exactly what the old HSV-value approach failed to deliver.
        for hue_step in 0..24 {
            let hue = hue_step as f32 * 15.0;
            for target in [0.12f32, 0.24, 0.36, 0.66] {
                let (r, g, b) = with_luminance(hue, 0.85, target);
                let actual = relative_luminance(r, g, b);
                assert!(
                    (actual - target).abs() < 0.02,
                    "hue {hue} target {target}: got {actual} from {:?}",
                    (r, g, b)
                );
            }
        }
    }

    #[test]
    fn with_luminance_desaturates_only_when_the_hue_cannot_reach_the_target() {
        // Pure blue caps out near 0.07 luminance, so a bright target must
        // desaturate. Yellow reaches the same target easily and must not.
        let (br, bg, bb) = with_luminance(240.0, 1.0, 0.66);
        let (_, blue_saturation, _) = rgb_to_hsv(br, bg, bb);
        assert!(
            blue_saturation < 1.0,
            "deep blue should desaturate to gain luminance, got {blue_saturation}"
        );

        let (yr, yg, yb) = with_luminance(60.0, 1.0, 0.66);
        let (_, yellow_saturation, _) = rgb_to_hsv(yr, yg, yb);
        assert!(
            (yellow_saturation - 1.0).abs() < 0.02,
            "yellow should stay saturated, got {yellow_saturation}"
        );
    }

    #[test]
    fn luminance_for_contrast_inverts_the_contrast_formula() {
        for ratio in [3.0f32, 4.5, 7.0] {
            let luminance = luminance_for_contrast(ratio);
            let (r, g, b) = with_luminance(60.0, 0.0, luminance);
            let achieved = contrast_ratio((r, g, b), PALETTE_REFERENCE_BACKGROUND);
            assert!(
                (achieved - ratio).abs() < 0.25,
                "ratio {ratio}: achieved {achieved}"
            );
        }
    }

    #[test]
    fn hue_distance_is_symmetric_and_wraps() {
        assert!((hue_distance(10.0, 350.0) - 20.0).abs() < 0.01);
        assert!((hue_distance(350.0, 10.0) - 20.0).abs() < 0.01);
        assert!((hue_distance(0.0, 180.0) - 180.0).abs() < 0.01);
        assert!((hue_distance(90.0, 90.0)).abs() < 0.01);
    }

    #[test]
    fn signed_hue_delta_reports_the_shorter_direction() {
        // The sign is what picks the fan direction, so getting it backwards
        // would silently mirror the whole palette.
        assert!((signed_hue_delta(10.0, 40.0) - 30.0).abs() < 0.01);
        assert!((signed_hue_delta(40.0, 10.0) + 30.0).abs() < 0.01);
        // Wrapping past 0/360 must still take the short way round.
        assert!((signed_hue_delta(350.0, 10.0) - 20.0).abs() < 0.01);
        assert!((signed_hue_delta(10.0, 350.0) + 20.0).abs() < 0.01);
        assert!(signed_hue_delta(90.0, 90.0).abs() < 0.01);
    }

    /// Hue of a palette member, for the diversity assertions below.
    fn hue_of(color: ratatui::style::Color) -> f32 {
        let (r, g, b) = rgb_parts(color);
        rgb_to_hsv(r, g, b).0
    }

    /// This is the regression guard for the "the whole UI reads monochrome" bug.
    /// `bright` and `muted` used to be pure luminance copies of `primary`, so
    /// three of the four roles shared one hue and the palette was really one
    /// color behind a dimmer switch.
    #[test]
    fn palette_roles_differ_in_hue_and_not_only_in_luminance() {
        for hue_step in 0..24 {
            let base = hsv_to_rgb(hue_step as f32 * 15.0, 0.85, 0.30);
            let palette = ArtPalette::from_parts(base, None);
            let primary = hue_of(palette.primary);
            let bright = hue_of(palette.bright);
            let muted = hue_of(palette.muted);

            assert!(
                hue_distance(primary, bright) > 5.0,
                "bright is a luminance clone of primary at hue {hue_step}: \
                 {primary:.1} vs {bright:.1}"
            );
            assert!(
                hue_distance(primary, muted) > 5.0,
                "muted is a luminance clone of primary at hue {hue_step}: \
                 {primary:.1} vs {muted:.1}"
            );
            assert!(
                hue_distance(bright, muted) > 5.0,
                "bright and muted share a hue at hue {hue_step}: \
                 {bright:.1} vs {muted:.1}"
            );
        }
    }

    #[test]
    fn palette_fans_bright_and_muted_to_opposite_sides_of_primary() {
        // `bright` leans toward the secondary and `muted` leans away, so the
        // four roles span a hue range instead of clustering on one side.
        for hue_step in 0..24 {
            let base = hsv_to_rgb(hue_step as f32 * 15.0, 0.85, 0.30);
            let palette = ArtPalette::from_parts(base, None);
            let primary = hue_of(palette.primary);
            let toward_bright = signed_hue_delta(primary, hue_of(palette.bright));
            let toward_muted = signed_hue_delta(primary, hue_of(palette.muted));
            assert!(
                toward_bright * toward_muted < 0.0,
                "bright and muted should straddle primary at hue {hue_step}: \
                 {toward_bright:.1} and {toward_muted:.1}"
            );
        }
    }

    #[test]
    fn palette_hue_fan_follows_the_art_second_hue_direction() {
        // The fan direction is taken from the artwork, not hardcoded. Two covers
        // whose second hue sits on opposite sides of the same primary must
        // produce oppositely-leaning brights.
        let base = hsv_to_rgb(200.0, 0.85, 0.30);
        let clockwise = ArtPalette::from_parts(base, Some(hsv_to_rgb(260.0, 0.85, 0.5)));
        let counter = ArtPalette::from_parts(base, Some(hsv_to_rgb(140.0, 0.85, 0.5)));
        let lean =
            |palette: ArtPalette| signed_hue_delta(hue_of(palette.primary), hue_of(palette.bright));
        assert!(
            lean(clockwise) * lean(counter) < 0.0,
            "fan direction should follow the art: {:.1} vs {:.1}",
            lean(clockwise),
            lean(counter)
        );
    }

    #[test]
    fn palette_keeps_at_least_three_distinct_hues_for_two_color_art() {
        // A cover with a real second color should yield genuine color variety,
        // not one hue plus a rounding error.
        let palette = ArtPalette::from_parts((200, 60, 60), Some((60, 80, 210)));
        let hues = [
            hue_of(palette.primary),
            hue_of(palette.secondary),
            hue_of(palette.bright),
            hue_of(palette.muted),
        ];
        let mut distinct = 0;
        for (index, hue) in hues.iter().enumerate() {
            if hues[..index]
                .iter()
                .all(|earlier| hue_distance(*earlier, *hue) > 5.0)
            {
                distinct += 1;
            }
        }
        assert!(
            distinct >= 3,
            "expected at least 3 distinct hues, got {distinct} from {hues:?}"
        );
    }

    #[test]
    fn palette_hue_fan_does_not_invent_color_for_greyscale_art() {
        // Rotating a grey hue would fabricate a tint the cover does not contain.
        // Greyscale must stay neutral and lean on luminance alone.
        let palette = ArtPalette::from_parts((128, 128, 128), None);
        for (label, color) in [
            ("primary", palette.primary),
            ("secondary", palette.secondary),
            ("muted", palette.muted),
            ("bright", palette.bright),
        ] {
            let (r, g, b) = rgb_parts(color);
            let (_, saturation, _) = rgb_to_hsv(r, g, b);
            assert!(
                saturation < ACCENT_CHROMA_EPSILON,
                "{label} gained a tint from greyscale art: {color:?} saturation {saturation}"
            );
        }
    }

    #[test]
    fn palette_greyscale_fallback_yields_four_useful_neutral_shades() {
        // Without hue to work with, the four roles must still be four visibly
        // different greys rather than collapsing into one flat neutral.
        let palette = ArtPalette::from_parts((128, 128, 128), None);
        let ladder = [
            ("muted", palette.muted),
            ("secondary", palette.secondary),
            ("primary", palette.primary),
            ("bright", palette.bright),
        ];
        for window in ladder.windows(2) {
            let (lower_label, lower) = window[0];
            let (upper_label, upper) = window[1];
            let ratio = contrast_ratio(rgb_parts(lower), rgb_parts(upper));
            assert!(
                ratio >= PALETTE_MIN_ROLE_SEPARATION,
                "greyscale {lower_label}/{upper_label} only {ratio:.2}"
            );
        }
    }

    #[test]
    fn palette_hue_fan_is_deterministic() {
        // The renderer rebuilds the palette from the cached art color every
        // frame, so an unstable fan would make the UI shimmer.
        let base = (190u8, 70u8, 60u8);
        let second = Some((50u8, 90u8, 200u8));
        let first = ArtPalette::from_parts(base, second);
        for _ in 0..8 {
            assert_eq!(ArtPalette::from_parts(base, second), first);
        }
    }

    #[test]
    fn palette_members_all_clear_their_contrast_floors() {
        // Sweep hues so no single hue can hide a failure.
        for hue_step in 0..24 {
            let base = hsv_to_rgb(hue_step as f32 * 15.0, 0.85, 0.30);
            let palette = ArtPalette::from_parts(base, None);
            assert!(
                contrast_ratio(rgb_parts(palette.primary), PALETTE_REFERENCE_BACKGROUND)
                    >= PALETTE_TEXT_MIN_CONTRAST - 0.1,
                "primary too dim at hue {hue_step}: {:?}",
                palette.primary
            );
            assert!(
                contrast_ratio(rgb_parts(palette.secondary), PALETTE_REFERENCE_BACKGROUND)
                    >= PALETTE_TEXT_MIN_CONTRAST - 0.1,
                "secondary too dim at hue {hue_step}: {:?}",
                palette.secondary
            );
            assert!(
                contrast_ratio(rgb_parts(palette.bright), PALETTE_REFERENCE_BACKGROUND)
                    >= PALETTE_EMPHASIS_MIN_CONTRAST - 0.1,
                "bright too dim at hue {hue_step}: {:?}",
                palette.bright
            );
            assert!(
                contrast_ratio(rgb_parts(palette.muted), PALETTE_REFERENCE_BACKGROUND)
                    >= PALETTE_STRUCTURE_MIN_CONTRAST - 0.1,
                "muted too dim at hue {hue_step}: {:?}",
                palette.muted
            );
        }
    }

    /// This is the regression guard for the "everything looks like one accent"
    /// bug. The previous HSV-value derivation produced a primary/bright contrast
    /// of only 1.33 for saturated hues, which reads as a single flat color.
    #[test]
    fn palette_roles_are_visibly_separated_for_every_hue() {
        for hue_step in 0..24 {
            let base = hsv_to_rgb(hue_step as f32 * 15.0, 0.85, 0.30);
            let palette = ArtPalette::from_parts(base, None);
            let pairs = [
                ("muted/secondary", palette.muted, palette.secondary),
                ("secondary/primary", palette.secondary, palette.primary),
                ("primary/bright", palette.primary, palette.bright),
            ];
            for (label, lower, upper) in pairs {
                let ratio = contrast_ratio(rgb_parts(lower), rgb_parts(upper));
                assert!(
                    ratio >= PALETTE_MIN_ROLE_SEPARATION,
                    "{label} at hue {hue_step} only {ratio:.2}, need {PALETTE_MIN_ROLE_SEPARATION}"
                );
            }
        }
    }

    #[test]
    fn palette_luminance_order_is_strict_for_every_hue() {
        // muted < secondary < primary < bright, with no inversions. The old
        // implementation inverted this for dark art, where muted came out
        // brighter than primary.
        for hue_step in 0..24 {
            let base = hsv_to_rgb(hue_step as f32 * 15.0, 0.85, 0.30);
            let palette = ArtPalette::from_parts(base, None);
            let luminance = |color: ratatui::style::Color| {
                let (r, g, b) = rgb_parts(color);
                relative_luminance(r, g, b)
            };
            let muted = luminance(palette.muted);
            let secondary = luminance(palette.secondary);
            let primary = luminance(palette.primary);
            let bright = luminance(palette.bright);
            assert!(
                muted < secondary && secondary < primary && primary < bright,
                "hue {hue_step} out of order: muted {muted:.3} secondary {secondary:.3} \
                 primary {primary:.3} bright {bright:.3}"
            );
        }
    }

    #[test]
    fn palette_stays_separated_even_for_greyscale_art() {
        // Greyscale art has no hue to rotate, so separation must come from
        // luminance alone. This previously collapsed primary and secondary to
        // exactly the same color.
        let palette = ArtPalette::from_parts((128, 128, 128), None);
        assert_ne!(palette.primary, palette.secondary);
        assert!(
            contrast_ratio(rgb_parts(palette.primary), rgb_parts(palette.secondary))
                >= PALETTE_MIN_ROLE_SEPARATION,
            "greyscale primary/secondary collapsed: {:?} vs {:?}",
            palette.primary,
            palette.secondary
        );
    }

    #[test]
    fn palette_survives_xterm_256_quantization() {
        // Not every terminal renders truecolor. Under the xterm 6x6x6 cube the
        // adjacent roles must still land in different cells, otherwise the
        // hierarchy silently disappears on those terminals.
        const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
        fn quantize(value: u8) -> u8 {
            LEVELS
                .iter()
                .copied()
                .min_by_key(|level| (i32::from(*level) - i32::from(value)).abs())
                .unwrap_or(0)
        }
        let cell = |color: ratatui::style::Color| {
            let (r, g, b) = rgb_parts(color);
            (quantize(r), quantize(g), quantize(b))
        };

        for hue_step in 0..24 {
            let base = hsv_to_rgb(hue_step as f32 * 15.0, 0.85, 0.30);
            let palette = ArtPalette::from_parts(base, None);
            assert_ne!(
                cell(palette.primary),
                cell(palette.bright),
                "primary and bright share an xterm cell at hue {hue_step}"
            );
            assert_ne!(
                cell(palette.muted),
                cell(palette.primary),
                "muted and primary share an xterm cell at hue {hue_step}"
            );
        }
    }

    #[test]
    fn palette_secondary_is_a_distinct_hue_from_primary() {
        let palette = ArtPalette::from_parts((200, 60, 60), None);
        let (primary_hue, _, _) = {
            let p = rgb_parts(palette.primary);
            rgb_to_hsv(p.0, p.1, p.2)
        };
        let (secondary_hue, _, _) = {
            let s = rgb_parts(palette.secondary);
            rgb_to_hsv(s.0, s.1, s.2)
        };
        assert!(
            hue_distance(primary_hue, secondary_hue) > 10.0,
            "secondary should not collapse onto primary: {primary_hue} vs {secondary_hue}"
        );
    }

    #[test]
    fn palette_prefers_a_second_art_hue_over_the_analogous_fallback() {
        let base = (200u8, 60u8, 60u8);
        let distinct_second = (60u8, 80u8, 210u8);
        let with_art_hue = ArtPalette::from_parts(base, Some(distinct_second));
        let fallback = ArtPalette::from_parts(base, None);
        assert_ne!(
            with_art_hue.secondary, fallback.secondary,
            "a well-separated art hue should be used instead of the fallback"
        );
    }

    #[test]
    fn palette_rejects_a_second_hue_too_close_to_the_primary() {
        let base = (200u8, 60u8, 60u8);
        // Nearly the same hue as the base, so it must be ignored.
        let near = (205u8, 65u8, 62u8);
        assert_eq!(
            ArtPalette::from_parts(base, Some(near)).secondary,
            ArtPalette::from_parts(base, None).secondary,
            "a near-identical hue should fall back to the analogous shift"
        );
    }

    #[test]
    fn palette_from_base_color_separates_roles_around_a_pinned_primary() {
        // The pending placeholder colors are dark, and pinning primary to them
        // used to leave secondary within a 1.04 contrast ratio: invisible.
        for url in ["a", "b", "c", "d", "e", "f"] {
            let palette = ArtPalette::from_base_color(pending_color(url));
            let pairs = [
                ("muted/secondary", palette.muted, palette.secondary),
                ("secondary/primary", palette.secondary, palette.primary),
                ("primary/bright", palette.primary, palette.bright),
            ];
            for (label, a, b) in pairs {
                let ratio = contrast_ratio(rgb_parts(a), rgb_parts(b));
                assert!(
                    ratio >= PALETTE_MIN_ROLE_SEPARATION - 0.05,
                    "{label} for pending url {url} only {ratio:.2}"
                );
            }
        }
    }

    #[test]
    fn palette_from_base_color_keeps_roles_separated_for_dark_and_light_pins() {
        // Sweep the full luminance range of possible pinned primaries.
        for level in [10u8, 40, 80, 128, 190, 240] {
            let palette =
                ArtPalette::from_base_color(ratatui::style::Color::Rgb(level, level / 2, 200));
            let ratio = contrast_ratio(rgb_parts(palette.secondary), rgb_parts(palette.primary));
            assert!(
                ratio >= PALETTE_MIN_ROLE_SEPARATION - 0.05,
                "secondary/primary at level {level} only {ratio:.2}"
            );
        }
    }

    #[test]
    fn palette_from_base_color_preserves_the_requested_primary() {
        let color = ratatui::style::Color::Rgb(7, 200, 199);
        assert_eq!(ArtPalette::from_base_color(color).primary, color);
    }

    #[test]
    fn palette_from_non_rgb_color_collapses_without_inventing_channels() {
        let palette = ArtPalette::from_base_color(ratatui::style::Color::Yellow);
        assert_eq!(palette.primary, ratatui::style::Color::Yellow);
        assert_eq!(palette.secondary, ratatui::style::Color::Yellow);
        assert_eq!(palette.muted, ratatui::style::Color::Yellow);
        assert_eq!(palette.bright, ratatui::style::Color::Yellow);
    }

    #[test]
    fn palette_extraction_is_deterministic_for_identical_art() {
        // HashMap iteration order varies per process, so the ranking must be
        // fully ordered for the palette to be stable.
        let image = two_tone_image((190, 70, 60), (50, 90, 200));
        let first = extract_accent_palette(&image).expect("palette");
        for _ in 0..8 {
            assert_eq!(
                extract_accent_palette(&image).expect("palette"),
                first,
                "identical artwork must yield an identical palette"
            );
        }
    }

    #[test]
    fn palette_extraction_complements_the_dominant_art_hue() {
        // A predominantly red cover should not hand back a red primary.
        let image = two_tone_image((200, 40, 40), (200, 40, 40));
        let palette = extract_accent_palette(&image).expect("palette");
        let (hue, _, _) = {
            let p = rgb_parts(palette.primary);
            rgb_to_hsv(p.0, p.1, p.2)
        };
        // Red is hue 0, so the complement sits near cyan at 180.
        assert!(
            hue_distance(hue, 180.0) < 30.0,
            "expected a cyan-ish complement of red, got hue {hue}"
        );
    }

    #[test]
    fn palette_extraction_uses_the_second_art_color_when_present() {
        // Same dominant color, different secondary: the palettes must differ,
        // proving the second hue really comes from the artwork.
        let red_and_blue =
            extract_accent_palette(&two_tone_image((200, 40, 40), (40, 60, 200))).expect("palette");
        let red_only =
            extract_accent_palette(&two_tone_image((200, 40, 40), (200, 40, 40))).expect("palette");
        assert_eq!(
            red_and_blue.primary, red_only.primary,
            "the dominant color is unchanged between the two covers"
        );
        assert_ne!(
            red_and_blue.secondary, red_only.secondary,
            "a real second art color should change the secondary"
        );
    }

    #[test]
    fn palette_extraction_rejects_empty_art() {
        assert!(extract_accent_palette(&DynamicImage::new_rgb8(0, 0)).is_none());
    }

    #[test]
    fn palette_extraction_survives_flat_greyscale_art() {
        // Fully desaturated art scores zero everywhere; it must not panic and
        // must still produce readable colors if it produces any at all.
        let image = two_tone_image((128, 128, 128), (128, 128, 128));
        if let Some(palette) = extract_accent_palette(&image) {
            assert!(
                contrast_ratio(rgb_parts(palette.primary), PALETTE_REFERENCE_BACKGROUND)
                    >= PALETTE_TEXT_MIN_CONTRAST
            );
        }
    }

    #[test]
    fn source_cache_reuses_same_url_without_growing() {
        let image = DynamicImage::new_rgb8(1, 1);
        let mut cache = SourceCache::new();
        cache.insert(Source {
            url: "same".into(),
            image: Arc::new(image),
            palette: Some(ArtPalette::from_base_color(ratatui::style::Color::Blue)),
        });
        assert!(cache.get("same").is_some());
        assert!(cache.contains("same"));
        assert_eq!(cache.entries.len(), 1);
    }

    #[test]
    fn source_cache_hits_share_the_decoded_image() {
        let mut cache = SourceCache::new();
        cache.insert(Source {
            url: "same".into(),
            image: Arc::new(DynamicImage::new_rgb8(1, 1)),
            palette: None,
        });
        let first = Arc::as_ptr(&cache.entries[0].image);
        let hit = cache.get("same").expect("cache hit");
        assert_eq!(first, Arc::as_ptr(&hit.image));
    }

    #[test]
    fn pending_color_is_stable_and_not_playback_green() {
        assert_eq!(pending_color("url"), pending_color("url"));
        assert_ne!(pending_color("url"), ratatui::style::Color::Green);
        if let ratatui::style::Color::Rgb(r, g, b) = pending_color("url") {
            assert!(!(g > r.saturating_mul(2) && g > b.saturating_mul(2)));
        }
    }

    #[test]
    fn source_limits_reject_oversized_dimensions() {
        assert!(validate_source_dimensions(
            MAX_SOURCE_DIMENSION,
            MAX_SOURCE_DIMENSION
        ));
        assert!(!validate_source_dimensions(MAX_SOURCE_DIMENSION + 1, 1));
        assert!(!validate_source_dimensions(1, MAX_SOURCE_DIMENSION + 1));
        assert!(validate_source_dimensions(4096, 4096));
    }

    #[test]
    fn fit_dimensions_stay_nonzero_and_bounded_for_extreme_aspects() {
        assert_eq!(fit_dimensions((4000, 1), (100, 50), false), (100, 1));
        assert_eq!(fit_dimensions((1, 4000), (100, 50), false), (1, 50));
        let (cover_w, cover_h) = fit_dimensions((4000, 1), (100, 50), true);
        assert_eq!(cover_h, 50);
        assert!(cover_w >= 100);
        let (tall_w, tall_h) = fit_dimensions((1, 4000), (100, 50), true);
        assert_eq!(tall_w, 100);
        assert!(tall_h >= 50);
    }

    #[test]
    fn retained_protocol_requires_exact_current_target() {
        assert!(demanded_target_matches(
            Size::new(20, 10),
            Some(Size::new(20, 10))
        ));
        assert!(!demanded_target_matches(
            Size::new(20, 10),
            Some(Size::new(10, 20))
        ));
        assert!(!demanded_target_matches(Size::new(20, 10), None));
    }

    #[test]
    fn stale_generation_is_ignored() {
        let mut art = AlbumArt::new();
        art.current_url = Some("current".into());
        art.generation = 2;
        art.apply_response(Response {
            generation: 1,
            url: "current".into(),
            background_target: None,
            foreground_target: None,
            background: None,
            foreground: None,
            palette: Some(ArtPalette::from_base_color(ratatui::style::Color::Red)),
            source_ready: true,
        });
        assert_eq!(art.accent_color(), None);
    }

    #[test]
    fn different_url_does_not_reuse_previous_accent() {
        let mut art = AlbumArt::new();
        art.current_url = Some("old".into());
        art.palette = Some(ArtPalette::from_base_color(ratatui::style::Color::Red));
        art.sync(Some("new"), None, None);
        assert_eq!(art.accent_color(), None);
        assert_ne!(art.display_color(), ratatui::style::Color::Red);
    }
}
