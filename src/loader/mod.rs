//! Background image loading with a priority queue, de-duplication, and stale
//! job cancellation.

pub mod decoder;

use std::any::Any;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{
    AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering as AtomicOrdering,
};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use winit::event_loop::EventLoopProxy;

use crate::app::UserEvent;
use crate::loader::decoder::{DecodedFit, FullImage, Thumbnail};

/// Full images more than this many entries away from the current one are
/// considered stale and skipped before decoding.
const STALE_FULL_RADIUS: usize = 5;
/// Thumbnails are useful across a wider window because the filmstrip can show
/// dozens of images at once.
const STALE_THUMB_RADIUS: usize = 48;
/// Upper bound on the summed raw decode allocations of the worker pool.
/// Each worker reserves its next decode's header-sized estimate before
/// allocating; a single image larger than the whole budget is rejected
/// without decoding. Individual decoders additionally keep their own
/// 512 MiB limit (see `decoder::decode_rgba`).
/// Default in-flight decode reservation budget (512 MiB). The live
/// value is the `decode_budget` atomic in `Shared`, seeded from this
/// and tunable via preferences (`decode_budget_mb`).
const DECODE_MEMORY_BUDGET: u64 = 512 * 1024 * 1024;
/// Placeholder fit target used until the window/viewport exists and the
/// real fit box (viewport × fit fractions) is pushed via
/// [`Loader::set_fit_target`].
const DEFAULT_FIT_TARGET: (u32, u32) = (1920, 1080);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JobKind {
    Full,
    /// Full-resolution level for a photo already shown at fit size
    /// (requested on zoom past fit); attached alongside the fit level.
    FullRes,
    Thumb,
    /// Decode every frame of the current animated GIF/WebP.
    Animation,
}

#[derive(Debug)]
pub enum LoaderEvent {
    Full(DecodedFit),
    FullRes(FullImage),
    Thumb(Thumbnail),
    Animation(decoder::Animation),
    Error {
        path: PathBuf,
        kind: JobKind,
        message: String,
    },
    Stale {
        path: PathBuf,
        kind: JobKind,
    },
}

struct Job {
    path: PathBuf,
    index: usize,
    kind: JobKind,
    priority: u8,
    sequence: u64,
}

impl PartialEq for Job {
    fn eq(&self, other: &Self) -> bool {
        self.priority == other.priority && self.sequence == other.sequence
    }
}

impl Eq for Job {}

impl PartialOrd for Job {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Job {
    fn cmp(&self, other: &Self) -> Ordering {
        // Higher priority first. For equal priorities, lower sequence numbers
        // (older requests) come first.
        self.priority
            .cmp(&other.priority)
            .then_with(|| other.sequence.cmp(&self.sequence))
    }
}

/// Lock a mutex even if a previous holder panicked. A poisoned queue or
/// in-flight set is still structurally valid, and refusing to use it would
/// stop every later image from loading.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Sentinel folder index for map hover thumbnails: they are requested by
/// path, not by viewer position, so distance-based staleness must ignore
/// them (the map may show photos from any folder, or none in the listing).
pub(crate) const MAP_THUMB_INDEX: usize = usize::MAX;

/// A job is stale when the viewer has moved further than the kind's radius.
/// Thumbnails inside the visible filmstrip range stay useful even when the
/// current photo is far away.
fn is_stale(
    index: usize,
    current: usize,
    kind: JobKind,
    thumb_viewport: Option<Range<usize>>,
) -> bool {
    match kind {
        JobKind::Full | JobKind::FullRes => index.abs_diff(current) > STALE_FULL_RADIUS,
        JobKind::Thumb => {
            index != MAP_THUMB_INDEX
                && index.abs_diff(current) > STALE_THUMB_RADIUS
                && !thumb_viewport.is_some_and(|range| range.contains(&index))
        }
        // Animation is only useful for the photo currently on screen.
        JobKind::Animation => index != current,
    }
}

/// Decode-memory estimate for a fit-level job. The DCT-scaled size is
/// charged only for JPEGs once a WIC scaled decode has succeeded in
/// this process (`wic_proven`): until then the software fallback may
/// transiently allocate the full native image, so the full header
/// probe is charged instead. Non-JPEGs never have a DCT path and also
/// charge the full probe; an unreadable header yields the probe
/// result as-is (`None` = proceed untracked).
fn fit_decode_estimate(
    is_jpeg: bool,
    wic_proven: bool,
    oriented_native: Option<(u32, u32)>,
    target: (u32, u32),
    full_probe: Option<u64>,
) -> Option<u64> {
    if is_jpeg
        && wic_proven
        && let Some((width, height)) = oriented_native
    {
        let (scaled_w, scaled_h) = decoder::scaled_dimensions(width, height, target.0, target.1);
        return Some(
            (scaled_w as u64)
                .saturating_mul(scaled_h as u64)
                .saturating_mul(4),
        );
    }
    full_probe
}

/// Whether `path` starts with the JPEG SOI marker (`FF D8`). Cheap
/// two-byte sniff used to decide budget charging: only JPEG fit
/// decodes may take the WIC scaled path, so only they may charge the
/// scaled estimate. Any read error reports `false` (the caller then
/// falls back to the full header-probe charge).
fn has_jpeg_soi(path: &Path) -> bool {
    use std::io::Read;

    let mut soi = [0u8; 2];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut soi))
        .is_ok()
        && soi == [0xFF, 0xD8]
}

fn option_viewport(start: usize, end: usize) -> Option<Range<usize>> {
    (start < end).then_some(start..end)
}

/// The live claim for one `(path, kind)` pair: which queued job currently
/// owns decoding it, at what priority and folder index.
#[derive(Clone, Copy)]
struct Claim {
    priority: u8,
    sequence: u64,
}

type InFlight = Mutex<HashMap<(PathBuf, JobKind), Claim>>;

/// Claim `(path, kind)` for decoding with the given sequence. Returns false
/// when an equal- or higher-priority job is already claimed. A strictly
/// higher-priority re-request upgrades the claim: the older queued job is
/// superseded (identifiable by its older sequence at pop time) and the
/// caller enqueues a replacement at the new priority/index.
fn claim_or_upgrade(
    in_flight: &InFlight,
    path: &Path,
    kind: JobKind,
    priority: u8,
    sequence: u64,
) -> bool {
    let mut claims = lock(in_flight);
    let key = (path.to_path_buf(), kind);
    if claims
        .get(&key)
        .is_some_and(|claim| claim.priority >= priority)
    {
        return false;
    }
    claims.insert(key, Claim { priority, sequence });
    true
}

fn claim_sequence(in_flight: &InFlight, path: &Path, kind: JobKind) -> Option<u64> {
    lock(in_flight)
        .get(&(path.to_path_buf(), kind))
        .map(|claim| claim.sequence)
}

/// Release a claim only if it still belongs to `sequence`; a superseded
/// job finishing must not clear its replacement's claim.
fn clear_claim(in_flight: &InFlight, path: &Path, kind: JobKind, sequence: u64) {
    let mut claims = lock(in_flight);
    let key = (path.to_path_buf(), kind);
    if claims
        .get(&key)
        .is_some_and(|claim| claim.sequence == sequence)
    {
        claims.remove(&key);
    }
}

fn panic_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "image decoder panicked".to_string()
    }
}

struct JobQueue {
    heap: Mutex<BinaryHeap<Job>>,
    available: Condvar,
    shutdown: AtomicBool,
}

impl JobQueue {
    fn new() -> Self {
        Self {
            heap: Mutex::new(BinaryHeap::new()),
            available: Condvar::new(),
            shutdown: AtomicBool::new(false),
        }
    }

    fn push(&self, job: Job) -> bool {
        if self.shutdown.load(AtomicOrdering::SeqCst) {
            return false;
        }
        lock(&self.heap).push(job);
        self.available.notify_one();
        true
    }

    fn pop(&self) -> Option<Job> {
        let mut heap = lock(&self.heap);
        loop {
            if self.shutdown.load(AtomicOrdering::SeqCst) {
                return None;
            }
            if let Some(job) = heap.pop() {
                return Some(job);
            }
            heap = self
                .available
                .wait(heap)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    fn is_shutdown(&self) -> bool {
        self.shutdown.load(AtomicOrdering::SeqCst)
    }

    fn shutdown(&self) {
        // Hold the heap lock while flagging and notifying: a worker checks
        // the flag and waits on the condvar under this same lock, so the
        // store either happens-before its wait (and it sees the flag) or
        // wakes it explicitly. Without the lock the notification can be
        // lost between check and wait, hanging `Loader::drop`'s join.
        let _guard = lock(&self.heap);
        self.shutdown.store(true, AtomicOrdering::SeqCst);
        self.available.notify_all();
    }
}

struct Shared {
    queue: Arc<JobQueue>,
    in_flight: InFlight,
    current_index: AtomicUsize,
    /// Filmstrip viewport packed as `(start << 32) | end` so readers never
    /// observe a torn pair (two relaxed atomics could mix a new start with
    /// an old end and wrongly drop a visible thumbnail as stale).
    thumb_viewport: AtomicU64,
    sequence: AtomicU64,
    /// Updated once the real GPU limit is known. The loader starts before the
    /// renderer so the first decode can overlap adapter/device creation.
    max_texture_dim: AtomicU32,
    /// Fit-target box (physical px) `Full` jobs decode to. Read by a
    /// worker when a job starts, so a resize only affects jobs that
    /// start after it; already-decoded levels keep their old size and
    /// the sampler stretches them until they are re-decoded. The loader
    /// starts before the window, so this holds a placeholder until
    /// `try_resumed` sets the real fit box.
    fit_target_w: AtomicU32,
    fit_target_h: AtomicU32,
    /// Raw decode bytes currently reserved by workers (see
    /// `DECODE_MEMORY_BUDGET`), with the condvar workers wait on while the
    /// pool is saturated.
    decode_reserved: Mutex<u64>,
    decode_budget_wait: Condvar,
    /// Live reservation budget in bytes, seeded from
    /// `DECODE_MEMORY_BUDGET` and tunable via preferences.
    decode_budget: AtomicU64,
}

impl Shared {
    fn thumb_viewport(&self) -> Option<Range<usize>> {
        let packed = self.thumb_viewport.load(AtomicOrdering::Relaxed);
        option_viewport((packed >> 32) as usize, packed as u32 as usize)
    }

    /// Reserve `estimate` bytes of decode memory, waiting (in short polls
    /// so shutdown is noticed promptly) until the pool has room. An estimate
    /// larger than the whole budget is rejected outright; during shutdown
    /// the decode proceeds untracked and its cancellation token stops it.
    fn decode_budget(&self) -> u64 {
        self.decode_budget.load(AtomicOrdering::Relaxed).max(1)
    }

    fn reserve_bytes(
        &self,
        estimate: u64,
    ) -> Result<Option<DecodeReservationGuard<'_>>, ReserveError> {
        if estimate > self.decode_budget() {
            return Err(ReserveError::TooLarge);
        }
        let mut reserved = lock(&self.decode_reserved);
        loop {
            if self.queue.is_shutdown() {
                return Ok(None);
            }
            // Re-read per iteration: a budget raised while this worker
            // waits (preferences) takes effect without a restart.
            let budget = self.decode_budget();
            if *reserved + estimate <= budget {
                *reserved += estimate;
                log::info!(
                    "decode memory: {} bytes in flight (budget {budget})",
                    *reserved
                );
                return Ok(Some(DecodeReservationGuard {
                    shared: self,
                    bytes: estimate,
                }));
            }
            reserved = match self
                .decode_budget_wait
                .wait_timeout(reserved, Duration::from_millis(50))
            {
                Ok((guard, _)) => guard,
                Err(poisoned) => poisoned.into_inner().0,
            };
        }
    }

    /// Current fit target, clamped to at least 1x1.
    fn fit_target(&self) -> (u32, u32) {
        (
            self.fit_target_w.load(AtomicOrdering::Relaxed).max(1),
            self.fit_target_h.load(AtomicOrdering::Relaxed).max(1),
        )
    }

    fn reserve_decode(
        &self,
        path: &Path,
        kind: JobKind,
    ) -> Result<Option<DecodeReservationGuard<'_>>, ReserveError> {
        // Animation jobs collect frames up to the animation byte cap, not
        // one frame's worth: charge the cap so concurrent decodes cannot
        // stack past the budget during collection.
        if kind == JobKind::Animation {
            return self.reserve_bytes(decoder::MAX_ANIMATION_BYTES as u64);
        }
        // Fit jobs charge `fit_decode_estimate`: the DCT-scaled size
        // only for JPEGs once a WIC scaled decode has succeeded in
        // this process. Until then (and for every format without a
        // DCT path) the full header probe is charged, because the
        // software fallback transiently allocates the full native
        // image before downscaling — charging the scaled size there
        // would undercharge by up to the 512 MiB per-decode ceiling
        // per worker. Full-res and thumbnail jobs likewise charge
        // their full header-sized decode below.
        if kind == JobKind::Full {
            let estimate = fit_decode_estimate(
                has_jpeg_soi(path),
                decoder::wic_scaled_decode_proven(),
                decoder::probe_dimensions(path),
                self.fit_target(),
                decoder::probe_rgba_bytes(path),
            );
            return match estimate {
                Some(estimate) => self.reserve_bytes(estimate),
                // Header unreadable: decode proceeds untracked (it will
                // error on its own if the file is truly undecodable).
                None => Ok(None),
            };
        }
        match decoder::probe_rgba_bytes(path) {
            Some(estimate) => self.reserve_bytes(estimate),
            // Header unreadable: decode proceeds untracked (it will error
            // on its own if the file is truly undecodable).
            None => Ok(None),
        }
    }
}

/// Why a decode reservation was refused.
#[derive(Debug)]
enum ReserveError {
    /// One frame larger than the whole budget: do not decode at all.
    TooLarge,
}

/// A worker's hold on the global decode-memory budget. Dropping it (after
/// the decode finishes) returns the bytes and wakes waiting workers.
struct DecodeReservationGuard<'a> {
    shared: &'a Shared,
    bytes: u64,
}

impl Drop for DecodeReservationGuard<'_> {
    fn drop(&mut self) {
        let mut reserved = lock(&self.shared.decode_reserved);
        *reserved = reserved.saturating_sub(self.bytes);
        self.shared.decode_budget_wait.notify_all();
    }
}

pub struct Loader {
    shared: Arc<Shared>,
    /// Decoded results are delivered through this channel. The event-loop
    /// proxy is only a wake-up signal, so results that finish before the GPU
    /// is ready can be drained synchronously at startup.
    receiver: Receiver<LoaderEvent>,
    threads: Vec<JoinHandle<()>>,
}

impl Loader {
    pub fn new(proxy: EventLoopProxy<UserEvent>, max_texture_dim: u32) -> Self {
        let shared = Arc::new(Shared {
            queue: Arc::new(JobQueue::new()),
            in_flight: Mutex::new(HashMap::new()),
            current_index: AtomicUsize::new(0),
            thumb_viewport: AtomicU64::new(0),
            sequence: AtomicU64::new(0),
            max_texture_dim: AtomicU32::new(max_texture_dim.max(1)),
            fit_target_w: AtomicU32::new(DEFAULT_FIT_TARGET.0),
            fit_target_h: AtomicU32::new(DEFAULT_FIT_TARGET.1),
            decode_reserved: Mutex::new(0),
            decode_budget_wait: Condvar::new(),
            decode_budget: AtomicU64::new(DECODE_MEMORY_BUDGET),
        });

        let worker_count = std::thread::available_parallelism()
            .map(|count| (count.get().saturating_sub(1)).clamp(1, 4))
            .unwrap_or(2);

        let (sender, receiver) = mpsc::channel();
        let mut threads = Vec::with_capacity(worker_count);
        for worker_index in 0..worker_count {
            let shared = Arc::clone(&shared);
            let proxy = proxy.clone();
            let sender = sender.clone();
            match std::thread::Builder::new()
                .name(format!("picasa-loader-{worker_index}"))
                .spawn(move || worker_loop(shared, proxy, sender))
            {
                Ok(handle) => threads.push(handle),
                Err(error) => {
                    log::warn!("could not start loader worker {worker_index}: {error}")
                }
            }
        }
        if threads.is_empty() {
            panic!("failed to start any image loader thread");
        }

        log::info!("started {} image loader threads", threads.len());

        Self {
            shared,
            receiver,
            threads,
        }
    }

    /// Take every result that has finished decoding so far. Called from the
    /// event loop, including once during startup before the window is shown.
    pub fn drain_events(&self) -> Vec<LoaderEvent> {
        let mut events = Vec::new();
        while let Ok(event) = self.receiver.try_recv() {
            events.push(event);
        }
        events
    }

    /// Replace the in-flight decode budget (bytes) and wake waiting
    /// workers so a raised budget takes effect immediately.
    pub fn set_decode_budget(&self, bytes: u64) {
        self.shared
            .decode_budget
            .store(bytes.max(1), AtomicOrdering::Relaxed);
        let _guard = lock(&self.shared.decode_reserved);
        self.shared.decode_budget_wait.notify_all();
    }

    pub fn set_current(&self, index: usize) {
        self.shared
            .current_index
            .store(index, AtomicOrdering::Relaxed);
    }

    /// Record the filmstrip's prefetch range so thumbnails inside it are not
    /// discarded as stale when the current photo is elsewhere in the folder.
    pub fn set_thumb_viewport(&self, viewport: Option<Range<usize>>) {
        let (start, end) = viewport.map_or((0, 0), |range| (range.start, range.end));
        let packed = ((start as u64) << 32) | end as u64;
        self.shared
            .thumb_viewport
            .store(packed, AtomicOrdering::Relaxed);
    }

    /// Apply the renderer's real texture limit after GPU initialization.
    pub fn set_max_texture_dim(&self, max_texture_dim: u32) {
        self.shared
            .max_texture_dim
            .store(max_texture_dim.max(1), AtomicOrdering::Relaxed);
    }

    /// Set the fit-to-viewport box `Full` jobs decode to (physical px,
    /// clamped to at least 1x1 on store and read). Only jobs that start
    /// after this call see the new target.
    pub fn set_fit_target(&self, width: u32, height: u32) {
        self.shared
            .fit_target_w
            .store(width.max(1), AtomicOrdering::Relaxed);
        self.shared
            .fit_target_h
            .store(height.max(1), AtomicOrdering::Relaxed);
    }

    pub fn request_full(&self, path: &Path, index: usize, priority: u8) {
        self.request(path, index, JobKind::Full, priority);
    }

    /// Full-resolution level for a photo already on screen at fit size
    /// (zoomed past fit). Distinct job kind, so it does not dedup
    /// against concurrent `Full` requests for the same path.
    pub fn request_full_res(&self, path: &Path, index: usize, priority: u8) {
        self.request(path, index, JobKind::FullRes, priority);
    }

    pub fn request_thumb(&self, path: &Path, index: usize, priority: u8) {
        self.request(path, index, JobKind::Thumb, priority);
    }

    /// Thumbnail for a map hover preview: requested by path with no folder
    /// index, so it is never stale and dedups against filmstrip requests
    /// for the same path through the shared claim map.
    pub fn request_map_thumb(&self, path: &Path, priority: u8) {
        self.request(path, MAP_THUMB_INDEX, JobKind::Thumb, priority);
    }

    pub fn request_animation(&self, path: &Path, index: usize, priority: u8) {
        self.request(path, index, JobKind::Animation, priority);
    }

    fn request(&self, path: &Path, index: usize, kind: JobKind, priority: u8) {
        let sequence = self.shared.sequence.fetch_add(1, AtomicOrdering::Relaxed);
        if !claim_or_upgrade(&self.shared.in_flight, path, kind, priority, sequence) {
            return;
        }

        let pushed = self.shared.queue.push(Job {
            path: path.to_path_buf(),
            index,
            kind,
            priority,
            sequence,
        });
        if !pushed {
            // Queue is shutting down; roll the claim back so it cannot leak.
            clear_claim(&self.shared.in_flight, path, kind, sequence);
        }
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        self.shared.queue.shutdown();
        // Detach the workers instead of joining them: a worker may be
        // blocked inside a synchronous decode/file read that cannot be
        // timed out, and joining would hang process exit after the
        // window has closed (e.g. quit while a huge image on a stalled
        // network share is decoding). Workers observe shutdown at the
        // next queue pop and between decode stages; process exit reaps
        // any stragglers. PreviewWindow keeps its join — its thread
        // paints an HWND it must not outlive.
        self.threads.clear();
    }
}

fn worker_loop(shared: Arc<Shared>, proxy: EventLoopProxy<UserEvent>, sender: Sender<LoaderEvent>) {
    while let Some(job) = shared.queue.pop() {
        // Superseded by a higher-priority re-request while queued: the
        // replacement job carries the newer sequence and will run instead.
        if claim_sequence(&shared.in_flight, &job.path, job.kind) != Some(job.sequence) {
            continue;
        }
        let current = shared.current_index.load(AtomicOrdering::Relaxed);
        let thumb_viewport = shared.thumb_viewport();
        // Reserve against the global decode-memory budget before allocating
        // (the guard releases the bytes when this iteration ends). Stale
        // jobs skip the reservation entirely.
        let reservation = if is_stale(job.index, current, job.kind, thumb_viewport.clone()) {
            Ok(None)
        } else {
            shared.reserve_decode(&job.path, job.kind)
        };
        let event = if is_stale(job.index, current, job.kind, thumb_viewport) {
            LoaderEvent::Stale {
                path: job.path.clone(),
                kind: job.kind,
            }
        } else if reservation.is_err() {
            log::warn!(
                "skipping {}: frame exceeds the decode memory budget",
                job.path.display()
            );
            LoaderEvent::Error {
                path: job.path.clone(),
                kind: job.kind,
                message: "image is too large to decode safely".to_string(),
            }
        } else {
            decode_job(&shared, &job)
        };

        // Clear in-flight before waking the UI so a handler that re-requests
        // this file is not rejected as a duplicate. Only our own claim: a
        // priority upgrade during decoding owns the slot now.
        clear_claim(&shared.in_flight, &job.path, job.kind, job.sequence);
        let _ = sender.send(event);
        let _ = proxy.send_event(UserEvent::LoaderReady);
    }
}

fn decode_job(shared: &Shared, job: &Job) -> LoaderEvent {
    let result = catch_unwind(AssertUnwindSafe(|| match job.kind {
        JobKind::Full => {
            let (target_w, target_h) = shared.fit_target();
            decoder::decode_fit(&job.path, target_w, target_h, &|| {
                shared.queue.is_shutdown()
            })
            .map(LoaderEvent::Full)
        }
        JobKind::FullRes => {
            let max_texture_dim = shared.max_texture_dim.load(AtomicOrdering::Relaxed);
            decoder::decode_full(&job.path, max_texture_dim, &|| shared.queue.is_shutdown())
                .map(LoaderEvent::FullRes)
        }
        JobKind::Thumb => decoder::decode_thumbnail(&job.path, &|| shared.queue.is_shutdown())
            .map(LoaderEvent::Thumb),
        JobKind::Animation => {
            let (target_w, target_h) = shared.fit_target();
            let limit = target_w.max(target_h);
            // Animations are only useful for the current photo; stop
            // decoding frames once the viewer has navigated away.
            decoder::decode_animation(&job.path, limit, &|| {
                shared.queue.is_shutdown()
                    || shared.current_index.load(AtomicOrdering::Relaxed) != job.index
            })
            .map(LoaderEvent::Animation)
        }
    }));

    let message = match result {
        Ok(Ok(event)) => return event,
        Ok(Err(error)) => format!("{error:#}"),
        Err(payload) => panic_message(payload),
    };

    if message == "decode cancelled" {
        return LoaderEvent::Stale {
            path: job.path.clone(),
            kind: job.kind,
        };
    }

    log::warn!(
        "failed to load {} ({:?}): {message}",
        job.path.display(),
        job.kind
    );
    LoaderEvent::Error {
        path: job.path.clone(),
        kind: job.kind,
        message,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn job(path: &str, kind: JobKind, priority: u8, sequence: u64) -> Job {
        Job {
            path: PathBuf::from(path),
            index: 0,
            kind,
            priority,
            sequence,
        }
    }

    #[test]
    fn jobs_are_ordered_by_priority_then_age() {
        let mut heap = BinaryHeap::new();
        heap.push(job("low-old", JobKind::Full, 0, 1));
        heap.push(job("high-new", JobKind::Full, 10, 5));
        heap.push(job("high-old", JobKind::Full, 10, 2));
        heap.push(job("low-new", JobKind::Full, 0, 9));

        let order: Vec<String> = std::iter::from_fn(|| heap.pop())
            .map(|job| job.path.to_string_lossy().into_owned())
            .collect();
        assert_eq!(order, ["high-old", "high-new", "low-old", "low-new"]);
    }

    #[test]
    fn queue_pops_jobs_and_stops_after_shutdown() {
        let queue = JobQueue::new();
        queue.push(job("low", JobKind::Full, 1, 0));
        queue.push(job("high", JobKind::Thumb, 5, 1));

        assert_eq!(queue.pop().unwrap().path, PathBuf::from("high"));
        assert_eq!(queue.pop().unwrap().path, PathBuf::from("low"));

        queue.shutdown();
        assert!(queue.pop().is_none());

        queue.push(job("ignored", JobKind::Full, 0, 0));
        assert!(queue.pop().is_none());
    }

    #[test]
    fn queue_recovers_from_a_poisoned_mutex() {
        let queue = JobQueue::new();
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _guard = queue.heap.lock().unwrap();
            panic!("poison the queue");
        }));

        queue.push(job("after-panic", JobKind::Full, 0, 0));
        assert_eq!(queue.pop().unwrap().path, PathBuf::from("after-panic"));
    }

    #[test]
    fn in_flight_jobs_are_claimed_once() {
        let in_flight: InFlight = Mutex::new(HashMap::new());
        let path = Path::new("photo.jpg");

        assert!(claim_or_upgrade(&in_flight, path, JobKind::Full, 1, 1));
        assert!(!claim_or_upgrade(&in_flight, path, JobKind::Full, 1, 2));
        assert!(!claim_or_upgrade(&in_flight, path, JobKind::Full, 0, 3));
        assert!(claim_or_upgrade(&in_flight, path, JobKind::Thumb, 1, 4));

        clear_claim(&in_flight, path, JobKind::Full, 1);
        assert!(claim_or_upgrade(&in_flight, path, JobKind::Full, 1, 5));
    }

    #[test]
    fn higher_priority_re_request_upgrades_the_claim() {
        let in_flight: InFlight = Mutex::new(HashMap::new());
        let path = Path::new("photo.jpg");

        // First queued as distant prefetch, then re-requested as current.
        assert!(claim_or_upgrade(&in_flight, path, JobKind::Full, 1, 10));
        assert!(claim_or_upgrade(&in_flight, path, JobKind::Full, 3, 11));

        let claim = lock(&in_flight)[&(path.to_path_buf(), JobKind::Full)];
        assert_eq!(claim.sequence, 11);
        assert_eq!(claim.priority, 3);

        // The superseded job's completion must not clear the newer claim.
        clear_claim(&in_flight, path, JobKind::Full, 10);
        assert_eq!(claim_sequence(&in_flight, path, JobKind::Full), Some(11));
        clear_claim(&in_flight, path, JobKind::Full, 11);
        assert_eq!(claim_sequence(&in_flight, path, JobKind::Full), None);
    }

    #[test]
    fn shutdown_wakes_workers_blocked_in_pop() {
        let queue = Arc::new(JobQueue::new());
        let (sender, receiver) = mpsc::channel();
        let worker_queue = Arc::clone(&queue);
        let worker = std::thread::spawn(move || {
            let _ = worker_queue.pop();
            let _ = sender.send(());
        });
        std::thread::sleep(Duration::from_millis(50));
        queue.shutdown();
        receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("worker blocked in pop must wake on shutdown");
        worker.join().unwrap();
    }

    #[test]
    fn stale_radius_depends_on_job_kind() {
        assert!(!is_stale(5, 0, JobKind::Full, None));
        assert!(is_stale(6, 0, JobKind::Full, None));
        assert!(!is_stale(0, 5, JobKind::Full, None));
        // FullRes shares the Full radius.
        assert!(!is_stale(5, 0, JobKind::FullRes, None));
        assert!(is_stale(6, 0, JobKind::FullRes, None));
        assert!(!is_stale(48, 0, JobKind::Thumb, None));
        assert!(is_stale(49, 0, JobKind::Thumb, None));
        assert!(!is_stale(0, 0, JobKind::Animation, None));
        assert!(is_stale(1, 0, JobKind::Animation, None));
    }

    #[test]
    fn thumb_staleness_accepts_a_visible_filmstrip_range() {
        assert!(is_stale(100, 0, JobKind::Thumb, None));
        assert!(!is_stale(100, 0, JobKind::Thumb, Some(80..120)));
        assert!(is_stale(120, 0, JobKind::Thumb, Some(80..120)));
        assert!(!is_stale(48, 0, JobKind::Thumb, None));
        assert!(is_stale(49, 0, JobKind::Thumb, None));
        assert!(!is_stale(0, 0, JobKind::Animation, None));
        assert!(is_stale(1, 0, JobKind::Animation, None));
        // The viewport only rescues thumbnail jobs.
        assert!(is_stale(100, 0, JobKind::Full, Some(80..120)));
    }

    #[test]
    fn sentinel_map_thumb_is_never_stale_and_dedups() {
        // Map hover thumbnails carry the usize::MAX sentinel index: the
        // viewer may be anywhere (or in Map mode), so distance-based
        // staleness must never drop them.
        assert!(!is_stale(usize::MAX, 0, JobKind::Thumb, None));
        assert!(!is_stale(usize::MAX, 10_000, JobKind::Thumb, Some(0..3)));
        // Same claim/dedup path as filmstrip thumbs (see request_map_thumb).
        let in_flight: InFlight = Mutex::new(HashMap::new());
        let path = Path::new("hovered.jpg");
        assert!(claim_or_upgrade(&in_flight, path, JobKind::Thumb, 1, 7));
        assert!(!claim_or_upgrade(&in_flight, path, JobKind::Thumb, 1, 8));
    }

    #[test]
    fn empty_viewport_bounds_mean_no_viewport() {
        assert_eq!(option_viewport(0, 0), None);
        assert_eq!(option_viewport(4, 4), None);
        assert_eq!(option_viewport(4, 9), Some(4..9));
    }

    #[test]
    fn fit_charge_is_scaled_only_for_jpeg_with_proven_wic() {
        let native = Some((4000, 3000));
        let target = (1689, 864);
        let full_probe = Some(4000u64 * 3000 * 4);
        // JPEG + WIC proven in this process: DCT-scaled estimate
        // (smallest /2,/4,/8 covering the target -> 2000x1500).
        assert_eq!(
            fit_decode_estimate(true, true, native, target, full_probe),
            Some(2000u64 * 1500 * 4)
        );
        // JPEG without proof (WIC unavailable/failed so far): the
        // software fallback transiently allocates full-size, so the
        // charge must be the full probe, never the scaled guess.
        assert_eq!(
            fit_decode_estimate(true, false, native, target, full_probe),
            full_probe
        );
        // Non-JPEG never has a DCT path: always the full probe.
        assert_eq!(
            fit_decode_estimate(false, true, native, target, full_probe),
            full_probe
        );
        // Unreadable header: fall back to the probe result as-is.
        assert_eq!(
            fit_decode_estimate(true, true, None, target, full_probe),
            full_probe
        );
        assert_eq!(
            fit_decode_estimate(true, true, native, target, None),
            Some(2000u64 * 1500 * 4)
        );
    }

    #[test]
    fn decode_reservations_are_accounted_against_the_budget() {
        let shared = Shared {
            queue: Arc::new(JobQueue::new()),
            in_flight: Mutex::new(HashMap::new()),
            current_index: AtomicUsize::new(0),
            thumb_viewport: AtomicU64::new(0),
            sequence: AtomicU64::new(0),
            max_texture_dim: AtomicU32::new(8192),
            fit_target_w: AtomicU32::new(1920),
            fit_target_h: AtomicU32::new(1080),
            decode_reserved: Mutex::new(0),
            decode_budget_wait: Condvar::new(),
            decode_budget: AtomicU64::new(DECODE_MEMORY_BUDGET),
        };

        // A single frame larger than the whole budget is rejected without
        // reserving anything.
        assert!(matches!(
            shared.reserve_bytes(DECODE_MEMORY_BUDGET + 1),
            Err(ReserveError::TooLarge)
        ));
        assert_eq!(*lock(&shared.decode_reserved), 0);

        let held = shared.reserve_bytes(400 * 1024 * 1024).unwrap();
        assert!(held.is_some());
        assert_eq!(*lock(&shared.decode_reserved), 400 * 1024 * 1024);
        drop(held);
        assert_eq!(*lock(&shared.decode_reserved), 0);
    }

    #[test]
    fn decode_budget_can_be_tuned_down_and_up() {
        let shared = Shared {
            queue: Arc::new(JobQueue::new()),
            in_flight: Mutex::new(HashMap::new()),
            current_index: AtomicUsize::new(0),
            thumb_viewport: AtomicU64::new(0),
            sequence: AtomicU64::new(0),
            max_texture_dim: AtomicU32::new(8192),
            fit_target_w: AtomicU32::new(1920),
            fit_target_h: AtomicU32::new(1080),
            decode_reserved: Mutex::new(0),
            decode_budget_wait: Condvar::new(),
            decode_budget: AtomicU64::new(DECODE_MEMORY_BUDGET),
        };

        // At the default budget a 200 MB reservation is fine...
        let held = shared.reserve_bytes(200 * 1024 * 1024).unwrap();
        assert!(held.is_some());
        drop(held);

        // ...but after tuning the budget down to 100 MB the same
        // estimate exceeds the whole budget and is refused outright.
        shared
            .decode_budget
            .store(100 * 1024 * 1024, AtomicOrdering::Relaxed);
        assert!(matches!(
            shared.reserve_bytes(200 * 1024 * 1024),
            Err(ReserveError::TooLarge)
        ));
        assert_eq!(*lock(&shared.decode_reserved), 0);

        // Raising it again admits the reservation once more.
        shared
            .decode_budget
            .store(1024 * 1024 * 1024, AtomicOrdering::Relaxed);
        let held = shared.reserve_bytes(200 * 1024 * 1024).unwrap();
        assert!(held.is_some());
        drop(held);
    }

    #[test]
    fn animation_jobs_reserve_the_full_animation_cap() {
        let shared = Shared {
            queue: Arc::new(JobQueue::new()),
            in_flight: Mutex::new(HashMap::new()),
            current_index: AtomicUsize::new(0),
            thumb_viewport: AtomicU64::new(0),
            sequence: AtomicU64::new(0),
            max_texture_dim: AtomicU32::new(8192),
            fit_target_w: AtomicU32::new(1920),
            fit_target_h: AtomicU32::new(1080),
            decode_reserved: Mutex::new(0),
            decode_budget_wait: Condvar::new(),
            decode_budget: AtomicU64::new(DECODE_MEMORY_BUDGET),
        };

        // Even with an unreadable header (no probe), an animation job must
        // charge its whole 256 MiB cap: it collects frames until the cap,
        // not one frame's worth.
        let held = shared
            .reserve_decode(Path::new("missing.gif"), JobKind::Animation)
            .unwrap();
        assert!(held.is_some());
        assert_eq!(
            *lock(&shared.decode_reserved),
            decoder::MAX_ANIMATION_BYTES as u64
        );
        drop(held);
        assert_eq!(*lock(&shared.decode_reserved), 0);
    }

    #[test]
    fn panic_payloads_become_messages() {
        assert_eq!(panic_message(Box::new("boom")), "boom");
        assert_eq!(panic_message(Box::new(String::from("boom"))), "boom");
        assert_eq!(panic_message(Box::new(7_u8)), "image decoder panicked");
    }
}
