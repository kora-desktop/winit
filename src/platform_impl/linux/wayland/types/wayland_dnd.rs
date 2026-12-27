//! Wayland drag-and-drop (DnD) implementation using `wl_data_device_manager`.
//!
//! This module provides DnD support through the standard Wayland data-device protocol.
//! It handles both the **source** side (initiating drags) and the **destination** side
//! (receiving drag-enter / motion / leave / drop events).

use std::collections::VecDeque;
use std::io;
use std::os::unix::io::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use calloop::timer::{TimeoutAction, Timer};
use rustix::event::{poll, PollFd, PollFlags};
use rustix::pipe::{pipe_with, PipeFlags};

use sctk::globals::GlobalData;
use sctk::reexports::client::globals::{BindError, GlobalList};
use sctk::reexports::client::protocol::wl_seat::WlSeat;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::{delegate_dispatch, Connection, Dispatch, Proxy, QueueHandle};
use wayland_backend::client::ObjectData;
use wayland_client::protocol::wl_data_device::{Event as DeviceEvent, WlDataDevice};
use wayland_client::protocol::wl_data_device_manager::WlDataDeviceManager;
use wayland_client::protocol::wl_data_offer::WlDataOffer;
use wayland_client::protocol::wl_data_source::{Event as SourceEvent, WlDataSource};

use crate::event::{DndWindowEvent, Event, WindowEvent};
use crate::platform_impl::wayland::event_loop::sink::EventSink;
use crate::platform_impl::wayland::state::WinitState;
use crate::platform_impl::wayland::WindowId;

/// User-data attached to each `WlDataDevice`.
#[derive(Debug, Clone)]
pub struct DndDeviceData {
    /// The seat that owns this data device.
    pub seat: WlSeat,
}

/// User-data attached to each `WlDataOffer`: what its source said of it.
#[derive(Debug, Default)]
pub struct DndOfferData {
    /// MIME types offered by the drag source.
    mime_types: Mutex<Vec<String>>,
    /// The action agreed on is to ask the person, so the window may still choose it after the
    /// drop.
    asks: AtomicBool,
}

/// User-data attached to each `WlDataSource`.
///
/// Contains the pre-serialized drag payload so the `Send` handler can write
/// data to the compositor without needing access to external state.
#[derive(Debug, Clone)]
pub struct DndSourceData {
    /// The window that started the drag, which hears what becomes of it.
    pub window: WindowId,
    /// MIME types offered by this source.
    pub mime_types: Vec<String>,
    /// Pre-serialized data for each MIME type (parallel to `mime_types`).
    pub data: Arc<[Vec<u8>]>,
}

/// What the source of a drag may take to give its data, which some make only once it is asked
/// for.
#[derive(Debug, Clone, Copy)]
struct Limits {
    /// How long it may write nothing.
    silence: Duration,
    /// How long it may take in all.
    time: Duration,
    /// How many bytes it may give.
    bytes: usize,
}

const LIMITS: Limits =
    Limits { silence: Duration::from_secs(30), time: Duration::from_secs(120), bytes: 256 << 20 };

/// How long whoever takes our drag may read nothing of its data. It is not told when we give up, so
/// it is long.
const READER_SILENCE: Duration = Duration::from_secs(300);

/// How long a window may leave a drop as it is before its source hears that nobody took it.
const UNTOUCHED: Duration = Duration::from_secs(10);

/// What a window is told of a drag.
type Told = (WindowId, DndWindowEvent);

/// A drop on a window, until it is finished.
#[derive(Debug)]
struct Dropped {
    offer: WlDataOffer,
    window: WindowId,
    since: Instant,
    /// The window refused the drag as the last thing before the drop: the compositor had made it
    /// by then.
    refused: bool,
    /// The window asked for its data since the drop, so it is there to finish it.
    asked: bool,
    /// The window is done with it. The source hears so once nothing is read of it any more: one
    /// part of a window can be done with a drop before another asked for its data.
    finished: bool,
    /// Some of the data the window asked for came, if only to say that there is none.
    given: bool,
    /// The window was given all it asked for, and had its turn to finish the drop.
    settled: bool,
}

impl Dropped {
    /// Whether the window asks the person what to do with it.
    fn asks(&self) -> bool {
        let data = self.offer.data::<DndOfferData>();
        data.is_some_and(|data| data.asks.load(Ordering::Relaxed))
    }
}

/// Data a window asked for.
#[derive(Debug)]
struct Read {
    /// Dropped with the read, which tells its thread to stop.
    id: Arc<()>,
    /// None where there was no offer to ask.
    offer: Option<WlDataOffer>,
    window: WindowId,
    mime_type: String,
    /// The data once it came, or none once it is known not to.
    ended: Option<Option<Vec<u8>>>,
}

/// The drags over our windows and dropped on them, as far as the windows were told of them: what
/// a window asks for is about the last thing it heard, however far the compositor is ahead.
///
/// This is wrapped in `Arc<Mutex<...>>` and shared between WinitState and WindowState
/// so that window methods can answer them.
#[derive(Debug, Default)]
pub struct SharedDndOfferState {
    /// The drag over one of our windows.
    hovering: Option<(WlDataOffer, WindowId)>,
    /// The window refused it, with the last it said.
    refused: bool,
    /// The drops on our windows that are not finished, the oldest first.
    drops: Vec<Dropped>,
    /// What the windows asked for and were not given yet.
    reads: Vec<Read>,
    /// The newest drag one of our windows started. What becomes of an older one, which a slow
    /// window can still finish, says nothing about it.
    pub source: Option<WlDataSource>,
}

impl SharedDndOfferState {
    /// A drag comes over `window`. Returns what is to be told first: the drops on that window
    /// are over, with what came of their data.
    fn enter(&mut self, offer: Option<WlDataOffer>, window: WindowId) -> Vec<Told> {
        let mut told = self.leave();
        told.extend(self.end_reads(|read| read.window == window));
        // A drop its window asked nothing of is not wanted.
        self.let_go(|drop| !drop.asked);
        self.hovering = offer.map(|offer| (offer, window));
        self.refused = false;
        told
    }

    /// The drag goes, unless it was dropped. Returns what is to be told first.
    fn leave(&mut self) -> Vec<Told> {
        let Some((gone, _)) = self.hovering.take() else { return Vec::new() };
        let told = self.end_reads(|read| read.offer.as_ref() == Some(&gone));
        gone.destroy();
        told
    }

    /// The drag is dropped on the window it is over.
    fn drop_here(&mut self) {
        if let Some((offer, window)) = self.hovering.take() {
            // Its window would take the end of the one before for this one's.
            self.let_go(|drop| drop.window == window);
            self.drops.push(Dropped {
                offer,
                window,
                since: Instant::now(),
                refused: self.refused,
                asked: false,
                finished: false,
                given: false,
                settled: false,
            });
        }
    }

    /// Ends the drops `of` picks that their window left as they are.
    fn let_go(&mut self, of: impl Fn(&Dropped) -> bool) {
        self.drops.retain(|drop| {
            let gone = drop.settled && of(drop);
            if gone {
                drop.offer.destroy();
            }
            !gone
        });
    }

    /// Ends the reads `of` picks: each is answered with its data if it came, else with nothing.
    fn end_reads(&mut self, of: impl Fn(&Read) -> bool) -> Vec<Told> {
        let (ended, reads) = std::mem::take(&mut self.reads).into_iter().partition(of);
        self.reads = reads;
        let ended: Vec<Read> = ended;
        ended.into_iter().map(|read| self.answer(read)).collect()
    }

    fn answer(&mut self, read: Read) -> Told {
        let data = read.ended.flatten();
        let dropped = self.drops.iter_mut().find(|drop| Some(&drop.offer) == read.offer.as_ref());
        if let Some(dropped) = dropped {
            dropped.asked = true;
            dropped.given |= data.is_some();
        }
        let data = data.unwrap_or_default();
        (read.window, DndWindowEvent::DataReceived { mime_type: read.mime_type, data })
    }

    /// The answers to what the windows asked for, as far as they are there.
    fn answers(&mut self) -> Vec<Told> {
        self.end_reads(|read| read.ended.is_some())
    }

    /// The windows did what they do about all they were told: ends the drops they are done with,
    /// those they refused, and those that gave nothing of what was asked.
    fn settle(&mut self) {
        let reads = &self.reads;
        self.drops.retain_mut(|drop| {
            drop.settled = !reads.iter().any(|read| read.offer.as_ref() == Some(&drop.offer));
            let failed = drop.asked && !drop.given;
            let refused = drop.refused && !drop.asked;
            let over = drop.settled && (drop.finished || failed || refused);
            if over {
                if drop.finished && !failed {
                    drop.offer.finish();
                }
                drop.offer.destroy();
            }
            !over
        });
    }

    /// Ends the drops their windows left as they are for too long. Returns when to look again.
    fn end_untouched(&mut self, now: Instant) -> Option<Duration> {
        let left = |drop: &Dropped| UNTOUCHED.saturating_sub(now.duration_since(drop.since));
        // Where the person is asked first, they may take their time.
        let is_untouched = |drop: &Dropped| !drop.asked && !drop.finished && !drop.asks();
        self.let_go(|drop| is_untouched(drop) && left(drop).is_zero());
        let untouched = self.drops.iter().filter(|drop| is_untouched(drop));
        // One that is still read from hears of that first.
        untouched.map(left).filter(|left| !left.is_zero()).min()
    }

    /// `window` is gone, and what was dropped on it with it.
    pub fn window_closed(&mut self, window: WindowId) {
        self.reads.retain(|read| read.window != window);
        if self.hovering.as_ref().is_some_and(|(_, over)| *over == window) {
            self.leave();
        }
        self.drops.retain(|drop| {
            if drop.window == window {
                drop.offer.destroy();
            }
            drop.window != window
        });
    }

    /// The offer of the drag over `window`, which it may accept or refuse.
    pub fn hovering(&self, window: WindowId) -> Option<&WlDataOffer> {
        self.hovering.as_ref().filter(|(_, over)| *over == window).map(|(offer, _)| offer)
    }

    /// The same, now that the window accepts it, or refuses it.
    pub fn accepting(&mut self, window: WindowId, accepts: bool) -> Option<&WlDataOffer> {
        if self.hovering(window).is_some() {
            self.refused = !accepts;
        }
        self.hovering(window)
    }

    /// The offer whose action `window` chooses: the drag's over it, else the last drop's if that
    /// is to be asked. Any other drop keeps the action it was made with.
    pub fn choosing(&self, window: WindowId) -> Option<&WlDataOffer> {
        let asks = |drop: &&Dropped| drop.window == window && drop.asks();
        self.hovering(window).or_else(|| self.drops.iter().rev().find(asks).map(|drop| &drop.offer))
    }

    /// The offer whose data `window` asks for: the drag's over it, else the last drop's.
    fn ask(&mut self, window: WindowId) -> Option<WlDataOffer> {
        if let Some(offer) = self.hovering(window) {
            return Some(offer.clone());
        }
        let dropped = self.drops.iter_mut().rev().find(|drop| drop.window == window)?;
        dropped.asked = true;
        Some(dropped.offer.clone())
    }

    /// `window` is done with the drop on it: with the first, where it is behind.
    pub fn finish(&mut self, window: WindowId) -> bool {
        let dropped = self.drops.iter_mut().find(|drop| drop.window == window);
        dropped.map(|dropped| dropped.finished = true).is_some()
    }
}

/// Asks for the data of `window`'s drag, as `mime_type`. It is always answered, once: with the
/// data, or with none when it does not come. `wake` is called when the answer is there.
///
/// It is read on a thread of its own: its source may be slow, or this very process, which writes
/// it on the event loop's thread.
pub fn request_data(
    shared: &Arc<Mutex<SharedDndOfferState>>,
    connection: &Connection,
    window: WindowId,
    mime_type: &str,
    wake: impl Fn() + Clone + Send + 'static,
) {
    let (id, mime_type) = (Arc::new(()), mime_type.to_owned());
    let reading = Arc::downgrade(&id);
    let offer = {
        let mut state = shared.lock().unwrap();
        let (offer, ended) = (state.ask(window), None);
        let (mime_type, offer_read) = (mime_type.clone(), offer.clone());
        state.reads.push(Read { id, offer: offer_read, window, mime_type, ended });
        offer
    };
    let ends = {
        // Weak: the read goes with the event loop and its windows.
        let (shared, reading) = (Arc::downgrade(shared), reading.clone());
        move |data: io::Result<Vec<u8>>| {
            if let Err(e) = &data {
                tracing::warn!(?e, "DnD: no data came");
            }
            let Some(shared) = shared.upgrade() else { return };
            let mut state = shared.lock().unwrap();
            // Answered already, where its drag went meanwhile.
            let Some(id) = reading.upgrade() else { return };
            if let Some(read) = state.reads.iter_mut().find(|read| Arc::ptr_eq(&read.id, &id)) {
                read.ended = Some(data.ok());
            }
            drop(state);
            wake();
        }
    };

    let Some(offer) = offer else {
        return ends(Err(io::Error::new(io::ErrorKind::NotFound, "there is no drag to ask")));
    };
    // Closed in the programs we start: one would keep the pipe open.
    let (read, write) = match pipe_with(PipeFlags::CLOEXEC) {
        Ok(pipe) => pipe,
        Err(e) => return ends(Err(e.into())),
    };
    tracing::trace!(?mime_type, "DnD: requesting data via receive");
    offer.receive(mime_type, write.as_fd());
    // With ours closed, the pipe ends when the source closes its own.
    drop(write);
    let _ = connection.flush();

    let failed = ends.clone();
    let thread = std::thread::Builder::new().name("winit-dnd".into());
    let started = thread.spawn(move || {
        let data = read_to_end(&read, LIMITS, || reading.strong_count() > 0);
        // The source is let go of first: the window may take what it is told of as over.
        drop(read);
        ends(data);
    });
    if let Err(e) = started {
        failed(Err(e));
    }
}

/// All that is written to the pipe `from` is the end of, given up past `limits` and once it is
/// not `wanted` any more.
fn read_to_end(from: &OwnedFd, limits: Limits, wanted: impl Fn() -> bool) -> io::Result<Vec<u8>> {
    /// How often to look whether it is still wanted.
    const LOOK: Duration = Duration::from_millis(200);
    let error = |kind, why| Err(io::Error::new(kind, why));
    let mut data = Vec::new();
    let mut chunk = vec![0; 64 << 10];
    let began = Instant::now();
    let mut heard = began;
    loop {
        if !wanted() {
            return error(io::ErrorKind::Interrupted, "nobody waits for the data any more");
        }
        let left = limits.silence.saturating_sub(heard.elapsed());
        let left = left.min(limits.time.saturating_sub(began.elapsed()));
        if left.is_zero() {
            return error(io::ErrorKind::TimedOut, "the source takes too long");
        }
        let wait = left.min(LOOK).as_millis().max(1).try_into().unwrap_or(i32::MAX);
        match poll(&mut [PollFd::new(from, PollFlags::IN)], wait) {
            Ok(0) | Err(rustix::io::Errno::INTR) => continue,
            Ok(_) => {},
            Err(e) => return Err(e.into()),
        }
        match rustix::io::read(from, &mut chunk) {
            Ok(0) => return Ok(data),
            Ok(read) if data.len() + read > limits.bytes => {
                return error(io::ErrorKind::InvalidData, "the source gives too much");
            },
            Ok(read) => data.extend_from_slice(&chunk[..read]),
            Err(rustix::io::Errno::INTR) => {},
            Err(e) => return Err(e.into()),
        }
        heard = Instant::now();
    }
}

/// Gives `data[index]` to whoever takes our drag, through the pipe `to`. It reads that at its own
/// pace, or never, so what the pipe does not hold is written on a thread of its own.
fn give(to: OwnedFd, data: Arc<[Vec<u8>]>, index: usize) -> io::Result<()> {
    rustix::io::ioctl_fionbio(&to, true)?;
    let began = write_to(&to, &data[index], Duration::ZERO)?;
    if began == data[index].len() {
        return Ok(());
    }
    let thread = std::thread::Builder::new().name("winit-dnd".into());
    thread.spawn(move || {
        let left = &data[index][began..];
        match write_to(&to, left, READER_SILENCE) {
            Ok(written) if written == left.len() => {},
            ended => tracing::warn!(?ended, all = left.len(), "DnD: not all data was taken"),
        }
    })?;
    Ok(())
}

/// Writes `data` to `to`, which does not block, until it takes no more for the time of `silence`.
/// Returns how much it took.
fn write_to(to: &OwnedFd, data: &[u8], silence: Duration) -> io::Result<usize> {
    let wait = silence.as_millis().try_into().unwrap_or(i32::MAX);
    let mut written = 0;
    while written < data.len() {
        match rustix::io::write(to, &data[written..]) {
            Ok(more) => written += more,
            Err(rustix::io::Errno::INTR) => {},
            Err(rustix::io::Errno::AGAIN) => {
                match poll(&mut [PollFd::new(to, PollFlags::OUT)], wait) {
                    Ok(0) => break,
                    Ok(_) | Err(rustix::io::Errno::INTR) => {},
                    Err(e) => return Err(e.into()),
                }
            },
            Err(e) => return Err(e.into()),
        }
    }
    Ok(written)
}

/// What a window is told of next, and what that changes once it is.
#[derive(Debug)]
enum Step {
    Enter(Option<WlDataOffer>),
    Leave,
    Drop,
}

/// Shared mutable state for the current DnD session.
///
/// This is stored in `WinitState` and modified by the Dispatch impls.
#[derive(Debug, Default)]
pub struct DndSessionState {
    /// The drags as the windows know them.
    /// This is wrapped in Arc<Mutex<>> so WindowState can also access them.
    pub shared_offer: Arc<Mutex<SharedDndOfferState>>,
    /// The drag over a window as the compositor last said.
    over: Option<(Option<WlDataOffer>, WindowId)>,
    /// One for each `Enter`, `Leave` and `Drop` that waits to be told.
    steps: VecDeque<Step>,
}

impl DndSessionState {
    /// `window` is about to be told `event`. Returns what it is to be told before.
    fn telling(&mut self, event: &DndWindowEvent, window: WindowId) -> Vec<Told> {
        if !matches!(
            event,
            DndWindowEvent::Enter { .. } | DndWindowEvent::Leave | DndWindowEvent::Drop
        ) {
            return Vec::new();
        }
        let mut shared = self.shared_offer.lock().unwrap();
        match self.steps.pop_front() {
            Some(Step::Enter(offer)) => shared.enter(offer, window),
            Some(Step::Leave) => shared.leave(),
            Some(Step::Drop) => {
                shared.drop_here();
                Vec::new()
            },
            None => Vec::new(),
        }
    }

    /// Ends the drops no window took. Returns when to look again.
    fn end_untouched(&mut self, now: Instant) -> Option<Duration> {
        let untold = self.steps.iter().any(|step| matches!(step, Step::Drop));
        self.shared_offer.lock().unwrap().end_untouched(now).or(untold.then_some(UNTOUCHED))
    }

    /// The windows had their turn since [`tell_windows`]. Returns whether `events` holds back a
    /// drag, which can be told now that they dealt with the drop before it.
    pub fn end_turn(&mut self, events: &EventSink) -> bool {
        self.shared_offer.lock().unwrap().settle();
        !events.is_empty()
    }
}

/// Tells the windows, through `tell`, what came of a drag's data and then all that waits in the
/// events' sink. `parts` reaches the drags and that sink in `event_loop`, and `buffer` is empty.
///
/// A drag changes for its window when that is told of it, so between two events and not before.
pub fn tell_windows<L>(
    event_loop: &mut L,
    parts: for<'a> fn(&'a mut L) -> (&'a mut DndSessionState, &'a mut EventSink),
    buffer: &mut EventSink,
    mut tell: impl FnMut(&mut L, Event<()>),
) {
    let (session, events) = parts(event_loop);
    for (window, answer) in session.shared_offer.lock().unwrap().answers() {
        buffer.push_window_event(WindowEvent::Dnd(answer), window);
    }
    buffer.append(events);
    events.window_events.append(&mut buffer.hold_next_drag());

    for event in buffer.drain() {
        if let Event::WindowEvent { window_id, event: WindowEvent::Dnd(told) } = &event {
            let before = parts(event_loop).0.telling(told, window_id.0);
            for (window, told) in before {
                let window_id = crate::window::WindowId(window);
                tell(event_loop, Event::WindowEvent { window_id, event: WindowEvent::Dnd(told) });
            }
        }
        tell(event_loop, event);
    }
}

/// Manager for the `wl_data_device_manager` global.
#[derive(Debug, Clone)]
pub struct WaylandDndManager {
    manager: WlDataDeviceManager,
}

impl WaylandDndManager {
    /// Bind the `wl_data_device_manager` global (version 3).
    pub fn new(
        globals: &GlobalList,
        queue_handle: &QueueHandle<WinitState>,
    ) -> Result<Self, BindError> {
        let manager = globals.bind(queue_handle, 3..=3, GlobalData)?;
        Ok(Self { manager })
    }

    /// Create a `wl_data_device` for the given seat.
    pub fn get_data_device(
        &self,
        seat: &WlSeat,
        queue_handle: &QueueHandle<WinitState>,
    ) -> WlDataDevice {
        self.manager.get_data_device(seat, queue_handle, DndDeviceData { seat: seat.clone() })
    }

    /// Create a `wl_data_source` for starting a drag.
    pub fn create_data_source(
        &self,
        queue_handle: &QueueHandle<WinitState>,
        payload: DndSourceData,
    ) -> WlDataSource {
        self.manager.create_data_source(queue_handle, payload)
    }

    /// Get reference to the underlying `WlDataDeviceManager`.
    pub fn wl_manager(&self) -> &WlDataDeviceManager {
        &self.manager
    }
}

/// Create an icon surface from caller-provided ARGB pixel data.
///
/// `pixels` must be exactly `width * height * 4` bytes in pre-multiplied
/// ARGB (little-endian) format — the native Wayland `Argb8888` format.
///
/// Returns `(WlSurface, Buffer)` that must be kept alive for the drag.
pub fn create_dnd_icon_from_pixels(
    compositor: &sctk::compositor::CompositorState,
    pool: &mut sctk::shm::slot::SlotPool,
    queue_handle: &QueueHandle<WinitState>,
    width: u32,
    height: u32,
    pixels: &[u8],
    buffer_scale: i32,
) -> Option<(WlSurface, sctk::shm::slot::Buffer)> {
    let expected = (width * height * 4) as usize;
    if pixels.len() != expected {
        tracing::error!(expected, actual = pixels.len(), "DnD icon pixel data size mismatch");
        return None;
    }

    let surface = compositor.create_surface(queue_handle);
    let (buffer, canvas) = pool
        .create_buffer(
            width as i32,
            height as i32,
            (width * 4) as i32,
            wayland_client::protocol::wl_shm::Format::Argb8888,
        )
        .ok()?;

    canvas[..expected].copy_from_slice(pixels);

    // Set buffer scale for HiDPI support.
    if buffer_scale > 1 {
        surface.set_buffer_scale(buffer_scale);
    }

    surface.attach(Some(buffer.wl_buffer()), 0, 0);
    surface.damage_buffer(0, 0, width as i32, height as i32);
    surface.commit();

    Some((surface, buffer))
}

// ---------------------------------------------------------------------------
// Dispatch: WlDataDeviceManager
// ---------------------------------------------------------------------------

impl Dispatch<WlDataDeviceManager, GlobalData, WinitState> for WaylandDndManager {
    fn event(
        _state: &mut WinitState,
        _proxy: &WlDataDeviceManager,
        _event: <WlDataDeviceManager as Proxy>::Event,
        _data: &GlobalData,
        _conn: &Connection,
        _qhandle: &QueueHandle<WinitState>,
    ) {
        // No events on the manager.
    }
}

// ---------------------------------------------------------------------------
// Dispatch: WlDataDevice
// ---------------------------------------------------------------------------

impl DndSessionState {
    /// What a data device's event changes, and what the window under the drag is told of it.
    fn on_device_event(&mut self, event: DeviceEvent) -> Option<(WindowId, DndWindowEvent)> {
        match event {
            DeviceEvent::Enter { surface, x, y, id, .. } => {
                let window_id = crate::platform_impl::wayland::make_wid(&surface);
                let mime_types = id
                    .as_ref()
                    .and_then(|offer| offer.data::<DndOfferData>())
                    .map(|data| data.mime_types.lock().unwrap().clone())
                    .unwrap_or_default();
                self.steps.push_back(Step::Enter(id.clone()));
                self.over = Some((id, window_id));
                tracing::info!(?window_id, x, y, ?mime_types, "DnD: enter");
                Some((window_id, DndWindowEvent::Enter { x, y, mime_types }))
            },
            DeviceEvent::Motion { x, y, .. } => {
                self.over.as_ref().map(|(_, wid)| (*wid, DndWindowEvent::Motion { x, y }))
            },
            DeviceEvent::Leave => {
                let (_, wid) = self.over.take()?;
                tracing::debug!(?wid, "DnD: leave");
                self.steps.push_back(Step::Leave);
                Some((wid, DndWindowEvent::Leave))
            },
            DeviceEvent::Drop => {
                let (_, wid) = *self.over.as_ref()?;
                tracing::debug!(?wid, "DnD: drop");
                self.steps.push_back(Step::Drop);
                Some((wid, DndWindowEvent::Drop))
            },
            DeviceEvent::Selection { id: Some(offer) } => {
                // The clipboard is offered on the same device, whenever the keyboard focus comes
                // to a window, on a drop too. It is not a drag, and nothing here reads it.
                offer.destroy();
                None
            },
            _ => None,
        }
    }

    /// What the window that dragged `source` away is told of `event`, if it is still its drag.
    fn on_source_event(
        &mut self,
        source: &WlDataSource,
        event: &SourceEvent,
    ) -> Option<DndWindowEvent> {
        let mut shared = self.shared_offer.lock().unwrap();
        let ours = shared.source.as_ref() == Some(source);
        let told = match event {
            SourceEvent::Cancelled => DndWindowEvent::SourceCancelled,
            SourceEvent::DndFinished => DndWindowEvent::SourceFinished,
            SourceEvent::DndDropPerformed => DndWindowEvent::SourceDropPerformed,
            SourceEvent::Action { dnd_action } => {
                DndWindowEvent::SourceAction((*dnd_action).into())
            },
            _ => return None,
        };
        if matches!(event, SourceEvent::Cancelled | SourceEvent::DndFinished) {
            source.destroy();
            if ours {
                shared.source = None;
            }
        }
        ours.then_some(told)
    }

    /// The action agreed on for `offer` is `action` now. Returns the window it is over: a drop
    /// keeps the action it was made with, so its window hears of no other.
    fn on_action(&self, offer: &WlDataOffer, action: u32) -> Option<WindowId> {
        if let Some(data) = offer.data::<DndOfferData>() {
            data.asks.store(action == crate::event::dnd_action::ASK, Ordering::Relaxed);
        }
        self.over.as_ref().filter(|(over, _)| over.as_ref() == Some(offer)).map(|(_, wid)| *wid)
    }
}

impl Dispatch<WlDataDevice, DndDeviceData, WinitState> for WaylandDndManager {
    fn event(
        state: &mut WinitState,
        _proxy: &WlDataDevice,
        event: <WlDataDevice as Proxy>::Event,
        _data: &DndDeviceData,
        _conn: &Connection,
        _qhandle: &QueueHandle<WinitState>,
    ) {
        if matches!(event, DeviceEvent::Drop) {
            let look = Timer::from_duration(UNTOUCHED);
            let _ = state.loop_handle.insert_source(look, |_, _, state| {
                match state.dnd_session.end_untouched(Instant::now()) {
                    Some(left) => TimeoutAction::ToDuration(left),
                    None => TimeoutAction::Drop,
                }
            });
        }
        if let Some((window_id, told)) = state.dnd_session.on_device_event(event) {
            state.events_sink.push_window_event(WindowEvent::Dnd(told), window_id);
        }
    }

    fn event_created_child(opcode: u16, qhandle: &QueueHandle<WinitState>) -> Arc<dyn ObjectData> {
        match opcode {
            // Opcode 0 = data_offer: creates a new wl_data_offer child object.
            0 => qhandle.make_data::<WlDataOffer, _>(DndOfferData::default()),
            _ => unreachable!("unknown wl_data_device child event opcode: {opcode}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Dispatch: WlDataOffer
// ---------------------------------------------------------------------------

impl Dispatch<WlDataOffer, DndOfferData, WinitState> for WaylandDndManager {
    fn event(
        state: &mut WinitState,
        proxy: &WlDataOffer,
        event: <WlDataOffer as Proxy>::Event,
        data: &DndOfferData,
        _conn: &Connection,
        _qhandle: &QueueHandle<WinitState>,
    ) {
        use wayland_client::protocol::wl_data_offer::Event as OfferEvent;

        match event {
            OfferEvent::Offer { mime_type } => {
                tracing::trace!(mime_type, "DnD offer: mime type");
                data.mime_types.lock().unwrap().push(mime_type);
            },
            OfferEvent::SourceActions { source_actions } => {
                tracing::trace!(?source_actions, "DnD offer: source actions");
            },
            OfferEvent::Action { dnd_action } => {
                let action = dnd_action.into();
                if let Some(wid) = state.dnd_session.on_action(proxy, action) {
                    state.events_sink.push_window_event(
                        WindowEvent::Dnd(DndWindowEvent::SelectedAction(action)),
                        wid,
                    );
                }
            },
            _ => {},
        }
    }
}

// ---------------------------------------------------------------------------
// Dispatch: WlDataSource
// ---------------------------------------------------------------------------

impl Dispatch<WlDataSource, DndSourceData, WinitState> for WaylandDndManager {
    fn event(
        state: &mut WinitState,
        proxy: &WlDataSource,
        event: <WlDataSource as Proxy>::Event,
        data: &DndSourceData,
        _conn: &Connection,
        _qhandle: &QueueHandle<WinitState>,
    ) {
        if let Some(told) = state.dnd_session.on_source_event(proxy, &event) {
            tracing::debug!(?told, "DnD source");
            state.events_sink.push_window_event(WindowEvent::Dnd(told), data.window);
        }

        match event {
            SourceEvent::Target { mime_type } => {
                tracing::debug!(?mime_type, "DnD source: target accepted");
            },
            SourceEvent::Send { mime_type, fd } => {
                tracing::debug!(mime_type, "DnD source: send requested");
                // Write pre-serialized data for the requested MIME type from user_data.
                if let Some(idx) = data.mime_types.iter().position(|m| m == &mime_type) {
                    if let Some(blob) = data.data.get(idx) {
                        tracing::debug!(bytes = blob.len(), "DnD source: writing data to fd");
                        if let Err(e) = give(fd, data.data.clone(), idx) {
                            tracing::warn!(?e, "DnD source: the data was not taken");
                        }
                    } else {
                        tracing::error!("DnD source: no data for mime index {idx}");
                    }
                } else {
                    tracing::error!(
                        available = ?data.mime_types,
                        "DnD source: unknown mime_type requested"
                    );
                }
            },
            _ => {},
        }
    }
}

// ---------------------------------------------------------------------------
// delegate_dispatch macros
// ---------------------------------------------------------------------------

delegate_dispatch!(WinitState: [WlDataDeviceManager: GlobalData] => WaylandDndManager);
delegate_dispatch!(WinitState: [WlDataDevice: DndDeviceData] => WaylandDndManager);
delegate_dispatch!(WinitState: [WlDataOffer: DndOfferData] => WaylandDndManager);
delegate_dispatch!(WinitState: [WlDataSource: DndSourceData] => WaylandDndManager);

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::{ErrorKind, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};

    use rustix::net::{recvmsg, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags};
    use wayland_client::protocol::wl_registry::WlRegistry;

    use super::*;
    use crate::platform_impl::wayland::make_wid;

    struct Proxies;
    wayland_client::delegate_noop!(Proxies: ignore WlRegistry);
    wayland_client::delegate_noop!(Proxies: ignore WlSurface);
    wayland_client::delegate_noop!(Proxies: ignore WlDataSource);

    impl Dispatch<WlDataOffer, DndOfferData> for Proxies {
        fn event(
            _: &mut Self,
            _: &WlDataOffer,
            _: <WlDataOffer as Proxy>::Event,
            _: &DndOfferData,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    const FILES: &str = "text/uri-list";
    const WORDS: &str = "text/plain";
    const FINISHED: [u16; 2] = [3, 2];
    const CANCELLED: [u16; 1] = [2];

    /// A window and what a compositor sends it, with the event loop's part of a turn.
    struct Drag {
        session: DndSessionState,
        sink: EventSink,
        window: WlSurface,
        other_window: WlSurface,
        file: WlDataOffer,
        other_file: WlDataOffer,
        copied: WlDataOffer,
        source: WlDataSource,
        newer_source: WlDataSource,
        /// The requests the compositor got, by the object they are of.
        requests: Vec<(u32, u16)>,
        /// The ends the sources write to, of the data asked for and not looked at yet.
        pipes: VecDeque<File>,
        /// The last turn left a drag to tell.
        more: bool,
        server: UnixStream,
        connection: Connection,
    }

    impl Drag {
        /// None without a libwayland-client to load, as on CI's 32-bit Linux runners.
        fn new() -> Option<Self> {
            let (client, server) = UnixStream::pair().unwrap();
            let connection = match Connection::from_socket(client) {
                Ok(connection) => connection,
                Err(wayland_client::ConnectError::NoWaylandLib) => {
                    eprintln!("SKIPPED: there is no libwayland-client to load");
                    return None;
                },
                Err(err) => panic!("{err}"),
            };
            let queue = connection.new_event_queue::<Proxies>();
            let handle = queue.handle();
            let registry = connection.display().get_registry(&handle, ());
            let offer = |name| registry.bind(name, 3, &handle, DndOfferData::default());
            Some(Self {
                session: DndSessionState::default(),
                sink: EventSink::new(),
                window: registry.bind(1, 1, &handle, ()),
                other_window: registry.bind(2, 1, &handle, ()),
                file: offer(3),
                other_file: offer(4),
                copied: offer(5),
                source: registry.bind(6, 3, &handle, ()),
                newer_source: registry.bind(7, 3, &handle, ()),
                requests: Vec::new(),
                pipes: VecDeque::new(),
                more: false,
                server,
                connection,
            })
        }

        fn id(&self) -> WindowId {
            make_wid(&self.window)
        }

        fn sent(&mut self, event: DeviceEvent) {
            if let Some((window, told)) = self.session.on_device_event(event) {
                self.sink.push_window_event(WindowEvent::Dnd(told), window);
            }
        }

        /// A file is dragged onto a window.
        fn enters_on(&mut self, surface: &WlSurface, offer: &WlDataOffer) {
            self.sent(DeviceEvent::DataOffer { id: offer.clone() });
            let data = offer.data::<DndOfferData>().unwrap();
            data.mime_types.lock().unwrap().push(FILES.into());
            let (id, surface) = (Some(offer.clone()), surface.clone());
            self.sent(DeviceEvent::Enter { serial: 1, surface, x: 4., y: 5., id });
        }

        fn enters(&mut self, offer: &WlDataOffer) {
            self.enters_on(&self.window.clone(), offer);
        }

        /// The compositor sends both at once.
        fn drops(&mut self) {
            self.sent(DeviceEvent::Drop);
            self.sent(DeviceEvent::Leave);
        }

        /// The keyboard focus comes to the window, and the clipboard with it.
        fn focused(&mut self) {
            let id = self.copied.clone();
            self.sent(DeviceEvent::DataOffer { id: id.clone() });
            self.sent(DeviceEvent::Selection { id: Some(id) });
        }

        /// What the windows are told in one turn of the event loop.
        fn told(&mut self) -> Vec<Told> {
            fn parts(drag: &mut Drag) -> (&mut DndSessionState, &mut EventSink) {
                (&mut drag.session, &mut drag.sink)
            }
            let mut told = Vec::new();
            tell_windows(self, parts, &mut EventSink::new(), |_, event| {
                let Event::WindowEvent { window_id, event: WindowEvent::Dnd(event) } = event else {
                    panic!("{event:?}");
                };
                told.push((window_id.0, event));
            });
            told
        }

        fn shared(&self) -> std::sync::MutexGuard<'_, SharedDndOfferState> {
            self.session.shared_offer.lock().unwrap()
        }

        /// The window asks for the data as `mime_type`. Its source is silent until it `gives`.
        fn asks_as(&mut self, mime_type: &str) -> Asked {
            let (wake, woken) = channel();
            let shared = &self.session.shared_offer;
            request_data(shared, &self.connection, self.id(), mime_type, move || {
                let _ = wake.send(());
            });
            self.receives();
            Asked { pipe: self.pipes.pop_front(), woken }
        }

        fn asks(&mut self) -> Asked {
            self.asks_as(FILES)
        }

        fn finishes(&self) -> bool {
            self.shared().finish(self.id())
        }

        /// Takes what the compositor was sent, and the pipes with it: read without them, they
        /// would be closed.
        fn receives(&mut self) {
            self.connection.flush().unwrap();
            let mut bytes = Vec::new();
            loop {
                let mut part = [0; 4096];
                let mut space = [0; rustix::cmsg_space!(ScmRights(8))];
                let mut control = RecvAncillaryBuffer::new(&mut space);
                let into = &mut [io::IoSliceMut::new(&mut part)];
                let flags = RecvFlags::DONTWAIT | RecvFlags::CMSG_CLOEXEC;
                let Ok(got) = recvmsg(&self.server, into, &mut control, flags) else { break };
                for message in control.drain() {
                    if let RecvAncillaryMessage::ScmRights(pipes) = message {
                        self.pipes.extend(pipes.map(File::from));
                    }
                }
                bytes.extend_from_slice(&part[..got.bytes]);
            }
            let word = |at: usize| u32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap());
            let mut at = 0;
            while at + 8 <= bytes.len() {
                self.requests.push((word(at), word(at + 4) as u16));
                at += (word(at + 4) >> 16) as usize;
            }
        }

        /// The turn is over. Returns the opcodes of what the compositor was asked of `offer` so
        /// far, but for the data.
        fn settled(&mut self, offer: &WlDataOffer) -> Vec<u16> {
            self.more = self.session.end_turn(&self.sink);
            self.receives();
            let of = offer.id().protocol_id();
            let requests = self.requests.iter().filter(|(id, code)| *id == of && *code != 1);
            requests.map(|(_, code)| *code).collect()
        }

        fn data(&self, data: &str) -> Told {
            let (mime_type, data) = (FILES.to_owned(), data.into());
            (self.id(), DndWindowEvent::DataReceived { mime_type, data })
        }

        fn enter(&self) -> Told {
            let mime_types = vec![FILES.to_owned()];
            (self.id(), DndWindowEvent::Enter { x: 4., y: 5., mime_types })
        }

        fn drop_and_leave(&self) -> [Told; 2] {
            [(self.id(), DndWindowEvent::Drop), (self.id(), DndWindowEvent::Leave)]
        }
    }

    /// Data the window asked for, as its source sees it.
    struct Asked {
        /// Where the source writes, or none where nothing could be asked.
        pipe: Option<File>,
        woken: Receiver<()>,
    }

    impl Asked {
        /// The source gives `data` and is done, and the event loop is woken.
        fn gives(self, data: &str) {
            self.pipe.unwrap().write_all(data.as_bytes()).unwrap();
            self.woken.recv_timeout(Duration::from_secs(60)).unwrap();
        }

        /// The read ends by itself, long before its silent source is given up, and wakes nobody.
        fn stops(self) {
            let woken = self.woken.recv_timeout(LIMITS.silence / 2);
            assert_eq!(woken, Err(RecvTimeoutError::Disconnected));
            let kept = self.pipe.unwrap().write_all(b"file:///b");
            assert_eq!(kept.unwrap_err().kind(), ErrorKind::BrokenPipe);
        }
    }

    #[test]
    fn a_drop_gives_its_data_in_either_order_our_compositor_sends_the_clipboard() {
        for clipboard_first in [false, true] {
            let Some(mut drag) = Drag::new() else { return };
            let file = drag.file.clone();
            drag.enters(&file);
            if clipboard_first {
                drag.focused();
            }
            assert_eq!(drag.told(), [drag.enter()]);
            drag.drops();
            if !clipboard_first {
                drag.focused();
            }
            assert!(!drag.copied.is_alive(), "nothing reads the clipboard's here");
            assert_eq!(drag.told(), drag.drop_and_leave());
            let asked = drag.asks();
            assert_eq!(drag.settled(&file), [0; 0]);
            asked.gives("file:///b");
            assert_eq!(drag.told(), [drag.data("file:///b")]);
            assert!(drag.finishes());
            assert_eq!(drag.settled(&file), FINISHED);
            assert!(!drag.finishes(), "it is finished once");
        }
    }

    #[test]
    fn a_part_that_is_done_with_a_drop_takes_it_from_no_other() {
        // One drop reaches every part of a window: one that does not want it says so before or
        // after another asked for its data.
        for done_first in [false, true] {
            let Some(mut drag) = Drag::new() else { return };
            let file = drag.file.clone();
            drag.enters(&file);
            drag.drops();
            drag.told();
            if done_first {
                assert!(drag.finishes());
            }
            let asked = drag.asks();
            if !done_first {
                assert!(drag.finishes());
            }
            assert_eq!(drag.settled(&file), [0; 0], "not while it is read");
            asked.gives("file:///b");
            assert_eq!(drag.told(), [drag.data("file:///b")]);
            assert_eq!(drag.settled(&file), FINISHED);
        }
    }

    #[test]
    fn a_drag_that_leaves_takes_its_offer_with_it() {
        let Some(mut drag) = Drag::new() else { return };
        let file = drag.file.clone();
        drag.enters(&file);
        drag.told();
        let asked = drag.asks();
        drag.sent(DeviceEvent::Leave);
        // What it asked for is answered, and first.
        assert_eq!(drag.told(), [drag.data(""), (drag.id(), DndWindowEvent::Leave)]);
        assert!(!drag.finishes(), "nothing was dropped");
        assert_eq!(drag.settled(&file), CANCELLED);
        asked.stops();
    }

    #[test]
    fn a_drop_nobody_wanted_is_not_taken_for_the_next() {
        let Some(mut drag) = Drag::new() else { return };
        let (file, other_file) = (drag.file.clone(), drag.other_file.clone());
        // As one that the app itself started, whose drop it takes from what it knows of it.
        drag.enters(&file);
        drag.drops();
        drag.told();
        assert_eq!(drag.settled(&file), [0; 0]);
        drag.enters(&other_file);
        drag.told();
        assert_eq!(drag.settled(&file), CANCELLED);
        drag.drops();
        drag.told();
        let asked = drag.asks();
        assert_eq!(drag.shared().reads[0].offer, Some(other_file.clone()));
        asked.gives("file:///other");
        assert_eq!(drag.told(), [drag.data("file:///other")]);
        assert!(drag.finishes());
        assert_eq!(drag.settled(&other_file), FINISHED);
    }

    #[test]
    fn a_drop_that_came_before_the_refusal_is_given_back() {
        for accepts in [true, false] {
            let Some(mut drag) = Drag::new() else { return };
            let (file, window) = (drag.file.clone(), drag.id());
            drag.enters(&file);
            drag.told();
            for accepts in [!accepts, accepts] {
                assert!(drag.shared().accepting(window, accepts).is_some());
            }
            drag.drops();
            drag.told();
            let expected: &[u16] = if accepts { &[] } else { &CANCELLED };
            assert_eq!(drag.settled(&file), expected);
        }
    }

    #[test]
    fn a_drop_no_window_takes_is_given_back_in_time() {
        use crate::event::dnd_action::ASK;
        let ends = |drag: &mut Drag, seconds| {
            drag.session.end_untouched(Instant::now() + Duration::from_secs(seconds)).is_none()
        };
        let Some(mut drag) = Drag::new() else { return };
        let file = drag.file.clone();
        drag.enters(&file);
        drag.drops();
        assert!(!ends(&mut drag, 11), "the window did not hear of it yet");
        drag.told();
        assert_eq!(drag.settled(&file), [0; 0]);
        assert!(!ends(&mut drag, 5));
        assert_eq!(drag.settled(&file), [0; 0]);
        assert!(ends(&mut drag, 11));
        assert_eq!(drag.settled(&file), CANCELLED);

        // One that is asked for, or that the person is asked about, may take longer.
        for asks_person in [false, true] {
            let Some(mut drag) = Drag::new() else { return };
            let file = drag.file.clone();
            drag.enters(&file);
            drag.drops();
            drag.told();
            if asks_person {
                drag.session.on_action(&file, ASK);
            } else {
                let asked = drag.asks();
                asked.gives("file:///b");
                drag.told();
            }
            drag.settled(&file);
            assert!(ends(&mut drag, 60), "there is nothing to wait for");
            assert_eq!(drag.settled(&file), [0; 0]);
        }
    }

    #[test]
    fn a_drag_over_the_window_ends_the_wait_for_the_drop_before() {
        for came in [false, true] {
            let Some(mut drag) = Drag::new() else { return };
            let (file, other_file) = (drag.file.clone(), drag.other_file.clone());
            drag.enters(&file);
            drag.drops();
            drag.told();
            let asked = drag.asks();
            drag.settled(&file);
            // The next is over the window, and dropped, before the window is told of the data.
            drag.enters(&other_file);
            drag.drops();
            let silent = if came {
                asked.gives("file:///b");
                None
            } else {
                Some(asked)
            };
            let data = if came { "file:///b" } else { "" };
            let told = drag.told();
            assert_eq!(told[..2], [drag.data(data), drag.enter()]);
            assert_eq!(told[2..], drag.drop_and_leave());
            // Two parts of the window are done with the first, and one asks for the second.
            assert!(drag.finishes() && drag.finishes());
            let asked = drag.asks();
            assert_eq!(drag.shared().reads[0].offer, Some(other_file.clone()));
            let ended: &[u16] = if came { &FINISHED } else { &CANCELLED };
            assert_eq!(drag.settled(&file), ended);
            assert_eq!(drag.settled(&other_file), [0; 0]);
            asked.gives("file:///other");
            assert_eq!(drag.told(), [drag.data("file:///other")]);
            assert!(drag.finishes());
            assert_eq!(drag.settled(&other_file), FINISHED);
            // Nobody hears of the first again, whatever its source still does.
            if let Some(silent) = silent {
                silent.stops();
            }
        }
    }

    #[test]
    fn a_window_that_fell_behind_answers_for_one_drag_at_a_time() {
        let Some(mut drag) = Drag::new() else { return };
        let (file, other_file) = (drag.file.clone(), drag.other_file.clone());
        drag.enters(&file);
        drag.told();
        // All of this happened while the window drew one frame.
        drag.drops();
        drag.enters(&other_file);
        drag.drops();
        assert_eq!(drag.told(), drag.drop_and_leave());
        let _asked = drag.asks();
        assert_eq!(drag.shared().reads[0].offer, Some(file.clone()));
        // What it still says to a drag is not for the drop, nor for the one it did not hear of.
        assert_eq!(drag.shared().hovering(drag.id()), None);
        assert_eq!(drag.shared().choosing(drag.id()), None);
        assert_eq!(drag.settled(&file), [0; 0]);
        assert!(drag.more, "the loop goes on at once");
        assert_eq!(drag.told()[..2], [drag.data(""), drag.enter()]);
        drag.settled(&file);
        assert!(!drag.more);
    }

    #[test]
    fn a_drop_keeps_its_action_unless_that_is_to_ask() {
        use crate::event::dnd_action::{ASK, COPY};
        let Some(mut drag) = Drag::new() else { return };
        let (file, window) = (drag.file.clone(), drag.id());
        drag.enters(&file);
        drag.told();
        assert_eq!(drag.session.on_action(&file, COPY), Some(window));
        assert_eq!(drag.shared().choosing(window), Some(&file));
        drag.drops();
        assert_eq!(drag.session.on_action(&file, COPY), None, "it is over no window");
        drag.told();
        assert_eq!(drag.shared().choosing(window), None);
        drag.session.on_action(&file, ASK);
        assert_eq!(drag.shared().choosing(window), Some(&file));
        assert_eq!(drag.shared().hovering(window), None);
    }

    #[test]
    fn the_drop_on_one_window_is_not_the_next_windows() {
        let Some(mut drag) = Drag::new() else { return };
        let (file, other_file) = (drag.file.clone(), drag.other_file.clone());
        let other_window = make_wid(&drag.other_window);
        drag.enters(&file);
        drag.drops();
        drag.told();
        let asked = drag.asks();
        drag.settled(&file);
        drag.enters_on(&drag.other_window.clone(), &other_file);
        drag.drops();
        drag.told();
        assert!(drag.shared().finish(other_window));
        assert_eq!(drag.settled(&other_file), FINISHED);
        asked.gives("file:///b");
        assert_eq!(drag.told(), [drag.data("file:///b")]);
        assert!(drag.finishes());
        assert_eq!(drag.settled(&file), FINISHED);
    }

    #[test]
    fn a_window_that_closes_ends_its_drop() {
        let Some(mut drag) = Drag::new() else { return };
        let file = drag.file.clone();
        drag.enters(&file);
        drag.drops();
        drag.told();
        let asked = drag.asks();
        let window = drag.id();
        drag.shared().window_closed(window);
        assert_eq!(drag.settled(&file), CANCELLED);
        assert!(drag.told().is_empty());
        asked.stops();
    }

    #[test]
    fn a_read_goes_with_the_event_loop() {
        let Some(mut drag) = Drag::new() else { return };
        let file = drag.file.clone();
        drag.enters(&file);
        drag.drops();
        drag.told();
        let asked = drag.asks();
        drop(drag);
        asked.stops();
    }

    #[test]
    fn asking_with_nothing_there_is_answered_too() {
        let Some(mut drag) = Drag::new() else { return };
        let asked = drag.asks();
        assert!(asked.pipe.is_none());
        assert_eq!(asked.woken.try_recv(), Ok(()));
        assert_eq!(drag.told(), [drag.data("")]);
        assert!(!drag.finishes());
    }

    #[test]
    fn data_that_fails_ends_its_drop_and_no_other() {
        let Some(mut drag) = Drag::new() else { return };
        let (file, other_file) = (drag.file.clone(), drag.other_file.clone());
        drag.enters(&file);
        drag.drops();
        drag.told();
        let _asked = drag.asks();
        drag.settled(&file);
        drag.shared().reads[0].ended = Some(None);
        drag.enters(&other_file);
        drag.drops();
        let told = drag.told();
        assert_eq!(told[..2], [drag.data(""), drag.enter()]);
        // It is done with the first, and wants nothing of the second.
        assert!(drag.finishes());
        assert_eq!(drag.settled(&file), CANCELLED, "nothing was taken");
        assert_eq!(drag.settled(&other_file), [0; 0]);
        assert_eq!(drag.shared().drops.len(), 1);
    }

    #[test]
    fn a_drop_fails_only_when_no_type_asked_of_it_comes() {
        for words_come in [true, false] {
            let Some(mut drag) = Drag::new() else { return };
            let file = drag.file.clone();
            drag.enters(&file);
            drag.drops();
            drag.told();
            let (_files, words) = (drag.asks(), drag.asks_as(WORDS));
            drag.settled(&file);
            drag.shared().reads[0].ended = Some(None);
            assert_eq!(drag.told(), [drag.data("")]);
            assert!(drag.finishes());
            assert_eq!(drag.settled(&file), [0; 0], "the other is still read");
            if words_come {
                words.gives("b");
            } else {
                drag.shared().reads[0].ended = Some(None);
            }
            assert_eq!(drag.told().len(), 1);
            let ended: &[u16] = if words_come { &FINISHED } else { &CANCELLED };
            assert_eq!(drag.settled(&file), ended);
        }
    }

    #[test]
    fn the_end_of_an_older_drag_of_ours_is_not_the_newer_ones() {
        let Some(mut drag) = Drag::new() else { return };
        let (older, newer) = (drag.source.clone(), drag.newer_source.clone());
        let (file, window) = (drag.file.clone(), drag.id());
        drag.shared().source = Some(newer.clone());
        drag.enters(&file);
        drag.told();
        assert_eq!(drag.session.on_source_event(&older, &SourceEvent::DndFinished), None);
        assert!(!older.is_alive());
        assert_eq!(drag.shared().source, Some(newer.clone()));
        assert_eq!(drag.shared().hovering(window), Some(&file));
        // Its own end is told, and touches no drag over the window.
        for (event, told) in [
            (SourceEvent::DndDropPerformed, DndWindowEvent::SourceDropPerformed),
            (SourceEvent::Cancelled, DndWindowEvent::SourceCancelled),
        ] {
            assert_eq!(drag.session.on_source_event(&newer, &event), Some(told));
        }
        assert!(!newer.is_alive());
        assert_eq!(drag.shared().source, None);
        assert_eq!(drag.shared().hovering(window), Some(&file));
    }

    #[test]
    fn the_clipboard_takes_only_its_own_offer() {
        for id in [false, true] {
            let Some(mut drag) = Drag::new() else { return };
            let (file, copied) = (drag.file.clone(), drag.copied.clone());
            drag.sent(DeviceEvent::DataOffer { id: file.clone() });
            drag.sent(DeviceEvent::Selection { id: id.then(|| copied.clone()) });
            assert_eq!(copied.is_alive(), !id);
            drag.enters(&file);
            assert_eq!(drag.told(), [drag.enter()]);
            assert!(file.is_alive());
        }
    }

    #[test]
    fn a_window_does_not_wait_for_the_data_it_asks() {
        let Some(mut drag) = Drag::new() else { return };
        let file = drag.file.clone();
        drag.enters(&file);
        drag.drops();
        drag.told();
        // Here it returns while the source, which holds the pipe, says nothing.
        let asked = drag.asks();
        assert!(asked.woken.try_recv().is_err());
        assert!(drag.told().is_empty());
        // The source closes its end: it gives nothing, and said so.
        asked.gives("");
        assert_eq!(drag.told(), [drag.data("")]);
        assert!(drag.finishes());
        assert_eq!(drag.settled(&file), FINISHED);
    }

    #[test]
    fn data_is_read_to_its_end_within_limits() {
        const MINUTE: Duration = Duration::from_secs(60);
        const MOMENT: Duration = Duration::from_millis(20);
        let ample = Limits { silence: MINUTE, time: MINUTE, bytes: 1 << 20 };
        let sent: Vec<u8> = (0..200_000_u32).map(|n| n as u8).collect();
        let reads = |limits, wanted: bool, silent: bool| {
            let (read, write) = pipe_with(PipeFlags::CLOEXEC).unwrap();
            let parts = sent.clone();
            let writing = std::thread::spawn(move || {
                let mut write = File::from(write);
                for part in parts.chunks(90_000) {
                    if write.write_all(part).is_err() {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                silent.then_some(write)
            });
            let data = read_to_end(&read, limits, || wanted).map_err(|e| e.kind());
            drop(read);
            drop(writing.join().unwrap());
            data
        };
        assert_eq!(reads(ample, true, false), Ok(sent.clone()));
        let failed = |limits, wanted| reads(limits, wanted, true).unwrap_err();
        assert_eq!(failed(Limits { silence: MOMENT, ..ample }, true), ErrorKind::TimedOut);
        assert_eq!(failed(Limits { time: MOMENT, ..ample }, true), ErrorKind::TimedOut);
        assert_eq!(failed(Limits { bytes: 100_000, ..ample }, true), ErrorKind::InvalidData);
        assert_eq!(failed(ample, false), ErrorKind::Interrupted);
    }
}
