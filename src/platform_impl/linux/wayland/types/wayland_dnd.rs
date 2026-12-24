//! Wayland drag-and-drop (DnD) implementation using `wl_data_device_manager`.
//!
//! This module provides DnD support through the standard Wayland data-device protocol.
//! It handles both the **source** side (initiating drags) and the **destination** side
//! (receiving drag-enter / motion / leave / drop events).

use std::io;
use std::os::unix::io::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

use crate::event::{DndWindowEvent, WindowEvent};
use crate::platform_impl::wayland::state::WinitState;
use crate::platform_impl::wayland::WindowId;

/// User-data attached to each `WlDataDevice`.
#[derive(Debug, Clone)]
pub struct DndDeviceData {
    /// The seat that owns this data device.
    pub seat: WlSeat,
}

/// User-data attached to each `WlDataOffer`.
#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct DndOfferData {
    /// MIME types offered by the drag source.
    pub mime_types: Vec<String>,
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
    pub data: Vec<Vec<u8>>,
}

/// How long the source of a drop may write nothing before its data is given up: some make it only
/// once it is asked for.
const SILENCE: Duration = Duration::from_secs(30);

/// A drag's offer, and the window it is over or was dropped on.
#[derive(Debug)]
struct DndOffer {
    offer: WlDataOffer,
    window: WindowId,
    /// The window asked for its data, so it is there to finish the drop.
    asked: bool,
}

/// The offers of the drags over our windows and dropped on them.
///
/// This is wrapped in `Arc<Mutex<...>>` and shared between WinitState and WindowState
/// so that window methods can answer them.
#[derive(Debug, Default)]
pub struct SharedDndOfferState {
    /// The drag over one of our windows.
    hovering: Option<DndOffer>,
    /// The last drop on one of our windows, until it is finished or another takes its place.
    dropped: Option<DndOffer>,
    /// The window heard of that drop, so it had its chance to ask for the data.
    told: bool,
    /// Data read for a window that asked for it, which the event loop hands over as
    /// `DataReceived`.
    pub pending_data: Vec<(WindowId, String, Vec<u8>)>,
    /// The newest drag one of our windows started. What becomes of an older one, which a slow
    /// window can still finish, says nothing about it.
    pub source: Option<WlDataSource>,
}

impl SharedDndOfferState {
    /// A drag comes over `window`.
    fn enter(&mut self, offer: Option<WlDataOffer>, window: WindowId) {
        self.leave();
        // A drop the window heard of and asked nothing of is not wanted: its source hears so.
        if self.told && self.dropped.as_ref().is_some_and(|dropped| !dropped.asked) {
            self.forget_drop();
        }
        self.hovering = offer.map(|offer| DndOffer { offer, window, asked: false });
    }

    /// The drag goes, unless it was dropped.
    fn leave(&mut self) {
        if let Some(gone) = self.hovering.take() {
            gone.offer.destroy();
        }
    }

    /// The drag is dropped on the window it is over.
    fn drop_here(&mut self) {
        self.forget_drop();
        self.dropped = self.hovering.take();
        self.told = false;
    }

    fn forget_drop(&mut self) {
        if let Some(unfinished) = self.dropped.take() {
            unfinished.offer.destroy();
        }
    }

    /// The windows heard of everything so far.
    pub fn told(&mut self) {
        self.told = true;
    }

    /// The offer `window` answers with a MIME type or actions: the drag over it, else the drop,
    /// whose action it may still choose.
    pub fn answered(&self, window: WindowId) -> Option<&WlDataOffer> {
        [&self.hovering, &self.dropped]
            .into_iter()
            .flatten()
            .find(|offer| offer.window == window)
            .map(|offer| &offer.offer)
    }

    /// The offer `window` asks the data of: the drop on it, or the drag over it.
    ///
    /// None when it can be either, as for a window that fell a whole drag behind: the data of
    /// the wrong one would be taken for a file that was never dropped.
    fn asked(&mut self, window: WindowId) -> Option<WlDataOffer> {
        let here = |offer: &&mut DndOffer| offer.window == window;
        let offer = match (self.hovering.as_mut().filter(here), self.dropped.as_mut().filter(here))
        {
            (Some(_), Some(dropped)) if !dropped.asked => return None,
            (Some(hovering), _) => hovering,
            (None, dropped) => dropped?,
        };
        offer.asked = true;
        Some(offer.offer.clone())
    }

    /// `window` is done with the drop on it.
    pub fn finish(&mut self, window: WindowId) -> bool {
        if self.dropped.as_ref().map_or(true, |dropped| dropped.window != window) {
            return false;
        }
        if let Some(done) = self.dropped.take() {
            done.offer.finish();
            done.offer.destroy();
        }
        true
    }

    /// The window over which `offer` is, or was dropped on.
    fn window_of(&self, offer: &WlDataOffer) -> Option<WindowId> {
        let offers = [&self.hovering, &self.dropped].into_iter().flatten();
        offers.into_iter().find(|known| known.offer == *offer).map(|known| known.window)
    }
}

/// Asks for the data `window` wants of its drag, as `mime_type`, and leaves it in `pending_data`
/// once it is there, then calls `wake`. Data that comes once the drag is gone is dropped.
///
/// It is read on a thread of its own: its source may be slow, or this very process, which writes
/// it on the event loop's thread.
pub fn request_data(
    shared: &Arc<Mutex<SharedDndOfferState>>,
    connection: &Connection,
    window: WindowId,
    mime_type: &str,
    wake: impl FnOnce() + Send + 'static,
) {
    let Some(offer) = shared.lock().unwrap().asked(window) else {
        tracing::warn!("DnD: request_data called with no offer it can mean");
        return;
    };
    // Closed in the programs we start: one would keep the pipe open.
    let (read, write) = match pipe_with(PipeFlags::CLOEXEC) {
        Ok(ends) => ends,
        Err(e) => {
            tracing::error!(?e, "DnD: failed to create pipe for receive");
            return;
        },
    };
    tracing::trace!(?mime_type, "DnD: requesting data via receive");
    offer.receive(mime_type.to_owned(), write.as_fd());
    // With ours closed, the pipe ends when the source closes its own.
    drop(write);
    let _ = connection.flush();

    let (shared, mime_type) = (shared.clone(), mime_type.to_owned());
    let connection = connection.clone();
    let reading = std::thread::Builder::new().name("winit-dnd".into()).spawn(move || {
        let data = read_to_end(&read, SILENCE);
        let mut shared = shared.lock().unwrap();
        match data {
            // The window would take it for the drop that came in its place.
            Ok(_) if shared.window_of(&offer).is_none() => {
                tracing::debug!("DnD: the drag the data is of is gone");
            },
            Ok(data) => {
                tracing::trace!(mime_type, bytes = data.len(), "DnD: received data");
                shared.pending_data.push((window, mime_type, data));
                drop(shared);
                wake();
            },
            Err(e) => {
                tracing::error!(?e, "DnD: failed to read the data");
                // Nobody will finish that drop.
                if shared.dropped.as_ref().is_some_and(|dropped| dropped.offer == offer) {
                    shared.forget_drop();
                    let _ = connection.flush();
                }
            },
        }
    });
    if let Err(e) = reading {
        tracing::error!(?e, "DnD: failed to start reading the data");
    }
}

/// All that is written to the pipe `from` is the end of, given up once nothing came for
/// `silence`.
fn read_to_end(from: &OwnedFd, silence: Duration) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    let mut chunk = vec![0; 64 << 10];
    let silence = silence.as_millis().try_into().unwrap_or(i32::MAX);
    loop {
        match poll(&mut [PollFd::new(from, PollFlags::IN)], silence) {
            Ok(0) => return Err(io::ErrorKind::TimedOut.into()),
            Ok(_) => {},
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => return Err(e.into()),
        }
        match rustix::io::read(from, &mut chunk) {
            Ok(0) => return Ok(data),
            Ok(read) => data.extend_from_slice(&chunk[..read]),
            Err(rustix::io::Errno::INTR) => {},
            Err(e) => return Err(e.into()),
        }
    }
}

/// Shared mutable state for the current DnD session.
///
/// This is stored in `WinitState` and modified by the Dispatch impls.
#[derive(Debug, Default)]
pub struct DndSessionState {
    /// The offers of the drags on our windows.
    /// This is wrapped in Arc<Mutex<>> so WindowState can also access them.
    pub shared_offer: Arc<Mutex<SharedDndOfferState>>,
    /// The new offers and their MIME types, until an event says what each is for.
    /// The clipboard is offered on the same device, whenever the keyboard focus comes to a
    /// window: on a drop too, while the drag's own offer is still needed.
    announced: Vec<(WlDataOffer, Vec<String>)>,
    /// The window currently under the drag cursor.
    focused_window: Option<WindowId>,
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
            DeviceEvent::DataOffer { id } => {
                tracing::debug!("DnD: new data offer");
                self.announced.push((id, Vec::new()));
                None
            },
            DeviceEvent::Enter { surface, x, y, id, .. } => {
                let window_id = crate::platform_impl::wayland::make_wid(&surface);
                self.focused_window = Some(window_id);
                let mime_types = id.as_ref().and_then(|id| self.named(id)).unwrap_or_default();
                self.shared_offer.lock().unwrap().enter(id, window_id);
                tracing::info!(?window_id, x, y, ?mime_types, "DnD: enter");
                Some((window_id, DndWindowEvent::Enter { x, y, mime_types }))
            },
            DeviceEvent::Motion { x, y, .. } => {
                self.focused_window.map(|wid| (wid, DndWindowEvent::Motion { x, y }))
            },
            DeviceEvent::Leave => {
                // A drop is no longer over the window: its offer stays until it is finished.
                self.shared_offer.lock().unwrap().leave();
                let wid = self.focused_window.take()?;
                tracing::debug!(?wid, "DnD: leave");
                Some((wid, DndWindowEvent::Leave))
            },
            DeviceEvent::Drop => {
                self.shared_offer.lock().unwrap().drop_here();
                let wid = self.focused_window?;
                tracing::debug!(?wid, "DnD: drop");
                Some((wid, DndWindowEvent::Drop))
            },
            DeviceEvent::Selection { id: Some(offer) } => {
                // The clipboard's offer is not a drag's, and nothing here reads it.
                if self.named(&offer).is_some() {
                    offer.destroy();
                }
                None
            },
            _ => None,
        }
    }

    /// The MIME types of `offer`, now that an event says what it is for.
    fn named(&mut self, offer: &WlDataOffer) -> Option<Vec<String>> {
        let at = self.announced.iter().position(|(new, _)| new == offer)?;
        Some(self.announced.remove(at).1)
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

    /// `offer` holds `mime_type` too.
    fn on_offered(&mut self, offer: &WlDataOffer, mime_type: String) {
        if let Some((_, types)) = self.announced.iter_mut().find(|(new, _)| new == offer) {
            types.push(mime_type);
        }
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
        if let Some((window_id, told)) = state.dnd_session.on_device_event(event) {
            state.events_sink.push_window_event(WindowEvent::Dnd(told), window_id);
        }
    }

    fn event_created_child(opcode: u16, qhandle: &QueueHandle<WinitState>) -> Arc<dyn ObjectData> {
        match opcode {
            // Opcode 0 = data_offer: creates a new wl_data_offer child object.
            0 => qhandle.make_data::<WlDataOffer, _>(()),
            _ => unreachable!("unknown wl_data_device child event opcode: {opcode}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Dispatch: WlDataOffer
// ---------------------------------------------------------------------------

impl Dispatch<WlDataOffer, (), WinitState> for WaylandDndManager {
    fn event(
        state: &mut WinitState,
        proxy: &WlDataOffer,
        event: <WlDataOffer as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<WinitState>,
    ) {
        use wayland_client::protocol::wl_data_offer::Event as OfferEvent;

        match event {
            OfferEvent::Offer { mime_type } => {
                tracing::trace!(mime_type, "DnD offer: mime type");
                state.dnd_session.on_offered(proxy, mime_type);
            },
            OfferEvent::SourceActions { source_actions } => {
                tracing::trace!(?source_actions, "DnD offer: source actions");
            },
            OfferEvent::Action { dnd_action } => {
                let action_bits = dnd_action.into();
                let window = state.dnd_session.shared_offer.lock().unwrap().window_of(proxy);
                if let Some(wid) = window {
                    state.events_sink.push_window_event(
                        WindowEvent::Dnd(DndWindowEvent::SelectedAction(action_bits)),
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
                        // Write synchronously (small data).
                        // SAFETY: We borrow the fd for the write but must NOT close it —
                        // wayland-client owns the fd and will close it after this callback.
                        let mut file = unsafe { std::fs::File::from_raw_fd(fd.as_raw_fd()) };
                        let _ = std::io::Write::write_all(&mut file, blob);
                        // Leak the File so it does NOT close the fd on drop.
                        std::mem::forget(file);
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
delegate_dispatch!(WinitState: [WlDataOffer: ()] => WaylandDndManager);
delegate_dispatch!(WinitState: [WlDataSource: DndSourceData] => WaylandDndManager);

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;

    use wayland_client::protocol::wl_registry::WlRegistry;

    use super::*;
    use crate::platform_impl::wayland::make_wid;

    struct Proxies;
    wayland_client::delegate_noop!(Proxies: ignore WlRegistry);
    wayland_client::delegate_noop!(Proxies: ignore WlSurface);
    wayland_client::delegate_noop!(Proxies: ignore WlDataOffer);
    wayland_client::delegate_noop!(Proxies: ignore WlDataSource);

    struct Drag {
        session: DndSessionState,
        window: WlSurface,
        file: WlDataOffer,
        other_file: WlDataOffer,
        copied: WlDataOffer,
        source: WlDataSource,
        newer_source: WlDataSource,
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
            let registry = connection.display().get_registry(&queue.handle(), ());
            Some(Self {
                session: DndSessionState::default(),
                window: registry.bind(1, 1, &queue.handle(), ()),
                file: registry.bind(2, 3, &queue.handle(), ()),
                other_file: registry.bind(3, 3, &queue.handle(), ()),
                copied: registry.bind(4, 3, &queue.handle(), ()),
                source: registry.bind(5, 3, &queue.handle(), ()),
                newer_source: registry.bind(6, 3, &queue.handle(), ()),
                server,
                connection,
            })
        }

        fn event(&mut self, event: DeviceEvent) -> Option<(WindowId, DndWindowEvent)> {
            self.session.on_device_event(event)
        }

        fn offered(&mut self, offer: &WlDataOffer, mime_type: &str) {
            assert!(self.event(DeviceEvent::DataOffer { id: offer.clone() }).is_none());
            self.session.on_offered(offer, mime_type.into());
        }

        /// `offer` comes over the window, with these MIME types.
        fn comes(&mut self, offer: &WlDataOffer) -> Vec<String> {
            let (id, surface) = (Some(offer.clone()), self.window.clone());
            let entered = DeviceEvent::Enter { serial: 1, surface, x: 4., y: 5., id };
            match self.event(entered) {
                Some((window, DndWindowEvent::Enter { mime_types, .. })) => {
                    assert_eq!(window, make_wid(&self.window));
                    mime_types
                },
                told => panic!("{told:?}"),
            }
        }

        /// A file is dragged onto the window.
        fn enters(&mut self, offer: &WlDataOffer) {
            self.offered(offer, "text/uri-list");
            assert_eq!(self.comes(offer), ["text/uri-list"]);
        }

        fn drops(&mut self) {
            let window = make_wid(&self.window);
            assert_eq!(self.event(DeviceEvent::Drop), Some((window, DndWindowEvent::Drop)));
        }

        fn leaves(&mut self) {
            let window = make_wid(&self.window);
            assert_eq!(self.event(DeviceEvent::Leave), Some((window, DndWindowEvent::Leave)));
        }

        /// The keyboard focus comes to the window, and the clipboard with it.
        fn focused(&mut self) {
            let id = self.copied.clone();
            self.offered(&id, "text/plain");
            assert!(self.event(DeviceEvent::Selection { id: Some(id) }).is_none());
        }

        fn shared(&self) -> std::sync::MutexGuard<'_, SharedDndOfferState> {
            self.session.shared_offer.lock().unwrap()
        }

        /// The offer whose data the window gets.
        fn asked(&self) -> Option<WlDataOffer> {
            self.shared().asked(make_wid(&self.window))
        }

        fn finish(&self) -> bool {
            self.shared().finish(make_wid(&self.window))
        }

        /// The opcodes of what the compositor was asked of `offer` so far.
        fn requests(&self, offer: &WlDataOffer) -> Vec<u16> {
            use std::io::Read;
            self.connection.flush().unwrap();
            self.server.set_nonblocking(true).unwrap();
            let mut bytes = Vec::new();
            let _ = (&self.server).read_to_end(&mut bytes);
            let word = |at: usize| u32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap());
            let (mut at, mut requests) = (0, Vec::new());
            while at + 8 <= bytes.len() {
                if word(at) == offer.id().protocol_id() {
                    requests.push(word(at + 4) as u16);
                }
                at += (word(at + 4) >> 16) as usize;
            }
            requests
        }
    }

    const FINISH_THEN_DESTROY: [u16; 2] = [3, 2];

    #[test]
    fn a_drop_that_focuses_the_window_keeps_the_drags_offer() {
        let Some(mut drag) = Drag::new() else { return };
        let file = drag.file.clone();
        // As a drop on another app's window comes, and one its compositor held back.
        drag.enters(&file);
        drag.drops();
        drag.leaves();
        drag.focused();
        assert_eq!(drag.asked(), Some(file.clone()));
        assert!(!drag.copied.is_alive(), "nothing reads the clipboard's here");
        assert!(drag.finish());
        assert_eq!(drag.requests(&file), FINISH_THEN_DESTROY);
    }

    #[test]
    fn a_window_focused_under_a_drag_keeps_the_drags_offer() {
        let Some(mut drag) = Drag::new() else { return };
        let file = drag.file.clone();
        drag.enters(&file);
        drag.focused();
        assert_eq!(drag.shared().answered(make_wid(&drag.window)), Some(&file));
        drag.drops();
        drag.leaves();
        assert_eq!(drag.asked(), Some(file.clone()));
        assert!(drag.finish());
        assert!(!drag.finish(), "it is finished once");
        assert_eq!(drag.requests(&file), FINISH_THEN_DESTROY);
    }

    #[test]
    fn a_drag_that_leaves_takes_its_offer_with_it() {
        let Some(mut drag) = Drag::new() else { return };
        let file = drag.file.clone();
        drag.enters(&file);
        drag.leaves();
        assert!(!file.is_alive());
        assert_eq!(drag.asked(), None);
        assert!(!drag.finish(), "nothing was dropped");
    }

    #[test]
    fn a_drop_nobody_wanted_is_not_taken_for_the_next() {
        let Some(mut drag) = Drag::new() else { return };
        let (file, other_file) = (drag.file.clone(), drag.other_file.clone());
        // As one that the app itself started, whose drop it takes from what it knows of it.
        drag.shared().source = Some(drag.source.clone());
        drag.enters(&file);
        drag.drops();
        drag.leaves();
        drag.shared().told();
        drag.enters(&other_file);
        assert!(!file.is_alive(), "its source hears that it ended");
        assert_eq!(drag.asked(), Some(other_file.clone()));
        drag.drops();
        drag.leaves();
        assert_eq!(drag.asked(), Some(other_file.clone()));
        assert!(drag.finish());
        assert_eq!(drag.requests(&other_file), FINISH_THEN_DESTROY);
    }

    #[test]
    fn a_drop_is_finished_and_not_the_drag_that_came_since() {
        let Some(mut drag) = Drag::new() else { return };
        let (file, other_file) = (drag.file.clone(), drag.other_file.clone());
        drag.enters(&file);
        drag.drops();
        drag.leaves();
        assert_eq!(drag.asked(), Some(file.clone()));
        drag.shared().told();
        drag.enters(&other_file);
        assert_eq!(drag.asked(), Some(other_file.clone()), "it reads the one over it");
        assert!(drag.finish());
        assert!(!drag.finish());
        assert!(!file.is_alive());
        assert!(other_file.is_alive());
        assert!(!drag.requests(&other_file).contains(&FINISH_THEN_DESTROY[0]));
    }

    #[test]
    fn a_window_that_fell_a_drag_behind_gets_no_data_rather_than_the_wrong() {
        let Some(mut drag) = Drag::new() else { return };
        let (file, other_file) = (drag.file.clone(), drag.other_file.clone());
        drag.enters(&file);
        drag.drops();
        drag.leaves();
        drag.enters(&other_file);
        assert_eq!(drag.asked(), None);
        drag.drops();
        assert!(!file.is_alive());
        assert_eq!(drag.asked(), Some(other_file));
    }

    #[test]
    fn the_end_of_an_older_drag_of_ours_is_not_the_newer_ones() {
        let Some(mut drag) = Drag::new() else { return };
        let (older, newer) = (drag.source.clone(), drag.newer_source.clone());
        let file = drag.file.clone();
        drag.shared().source = Some(newer.clone());
        drag.enters(&file);
        assert_eq!(drag.session.on_source_event(&older, &SourceEvent::DndFinished), None);
        assert!(!older.is_alive());
        assert_eq!(drag.shared().source, Some(newer.clone()));
        assert_eq!(drag.shared().answered(make_wid(&drag.window)), Some(&file));
        // Its own end is told, and touches no drag over the window.
        for (event, told) in [
            (SourceEvent::DndDropPerformed, DndWindowEvent::SourceDropPerformed),
            (SourceEvent::Cancelled, DndWindowEvent::SourceCancelled),
        ] {
            assert_eq!(drag.session.on_source_event(&newer, &event), Some(told));
        }
        assert!(!newer.is_alive());
        assert_eq!(drag.shared().source, None);
        assert_eq!(drag.shared().answered(make_wid(&drag.window)), Some(&file));
    }

    #[test]
    fn the_clipboard_takes_only_its_own_offer() {
        for clipboard in [false, true] {
            let Some(mut drag) = Drag::new() else { return };
            let (file, copied) = (drag.file.clone(), drag.copied.clone());
            drag.offered(&file, "text/uri-list");
            if clipboard {
                drag.offered(&copied, "text/plain");
            }
            let id = clipboard.then(|| copied.clone());
            assert!(drag.event(DeviceEvent::Selection { id }).is_none());
            assert_eq!(copied.is_alive(), !clipboard);
            assert_eq!(drag.comes(&file), ["text/uri-list"]);
            assert!(file.is_alive());
            assert!(drag.session.announced.is_empty());
        }
    }

    #[test]
    fn a_window_does_not_wait_for_the_data_it_asks() {
        let Some(mut drag) = Drag::new() else { return };
        let (file, window) = (drag.file.clone(), make_wid(&drag.window));
        drag.enters(&file);
        drag.drops();
        let (wake, woken) = std::sync::mpsc::channel();
        let shared = drag.session.shared_offer.clone();
        // Here it returns while the source, which holds the pipe, says nothing.
        request_data(&shared, &drag.connection, window, "text/uri-list", move || {
            wake.send(()).unwrap();
        });
        assert!(woken.try_recv().is_err());
        assert!(shared.lock().unwrap().pending_data.is_empty());
        // The source goes, and closes its end.
        drop(drag);
        woken.recv_timeout(Duration::from_secs(60)).unwrap();
        let read = std::mem::take(&mut shared.lock().unwrap().pending_data);
        assert_eq!(read, [(window, "text/uri-list".to_owned(), Vec::new())]);
    }

    #[test]
    fn data_that_comes_after_another_drop_is_not_its_data() {
        let Some(mut drag) = Drag::new() else { return };
        let (file, other_file) = (drag.file.clone(), drag.other_file.clone());
        drag.enters(&file);
        drag.drops();
        let (wake, woken) = std::sync::mpsc::channel::<()>();
        let (shared, window) = (drag.session.shared_offer.clone(), make_wid(&drag.window));
        request_data(&shared, &drag.connection, window, "text/uri-list", move || {
            wake.send(()).unwrap();
        });
        drag.leaves();
        drag.enters(&other_file);
        drag.drops();
        assert_eq!(drag.asked(), Some(other_file));
        // The slow source of the first is done only now.
        drop(drag);
        let ended = std::sync::mpsc::RecvTimeoutError::Disconnected;
        assert_eq!(woken.recv_timeout(Duration::from_secs(60)), Err(ended));
        assert!(shared.lock().unwrap().pending_data.is_empty());
    }

    #[test]
    fn data_is_read_to_its_end_unless_its_source_falls_silent() {
        let (read, write) = pipe_with(PipeFlags::CLOEXEC).unwrap();
        let sent: Vec<u8> = (0..200_000_u32).map(|n| n as u8).collect();
        let parts = sent.clone();
        let writing = std::thread::spawn(move || {
            let mut write = std::fs::File::from(write);
            for part in parts.chunks(90_000) {
                std::io::Write::write_all(&mut write, part).unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        assert_eq!(read_to_end(&read, Duration::from_secs(60)).unwrap(), sent);
        writing.join().unwrap();

        let (read, _write) = pipe_with(PipeFlags::CLOEXEC).unwrap();
        let given_up = read_to_end(&read, Duration::from_millis(20)).unwrap_err();
        assert_eq!(given_up.kind(), io::ErrorKind::TimedOut);
    }
}
