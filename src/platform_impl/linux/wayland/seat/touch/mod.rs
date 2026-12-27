//! Touch handling.

use tracing::warn;

use sctk::reexports::client::protocol::wl_seat::WlSeat;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::protocol::wl_touch::WlTouch;
use sctk::reexports::client::{Connection, Proxy, QueueHandle};

use sctk::seat::touch::{TouchData, TouchHandler};

use crate::dpi::LogicalPosition;
use crate::event::{Touch, TouchPhase, WindowEvent};

use crate::platform_impl::wayland::state::WinitState;
use crate::platform_impl::wayland::types::xdg_popup::{PopupEvent, PopupId};
use crate::platform_impl::wayland::{self, DeviceId, WindowId};

impl TouchHandler for WinitState {
    fn down(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        touch: &WlTouch,
        serial: u32,
        _: u32,
        surface: WlSurface,
        id: i32,
        position: (f64, f64),
    ) {
        let on_popup = self.popups.iter().find(|(_, popup)| popup.popup.wl_surface() == &surface);
        let (popup, window) = match on_popup {
            Some((popup, state)) => (Some(*popup), state.parent_id),
            None => (None, wayland::make_wid(&surface)),
        };
        match self.windows.get_mut().get(&window) {
            Some(window) => window.lock().unwrap().finger_down(id, touch.seat().clone(), serial),
            None => return,
        }

        let point = TouchPoint { window, popup, location: position.into() };
        self.tell_touch(id, &point, TouchPhase::Started);

        match self.seats.get_mut(&touch.seat().id()) {
            Some(seat_state) => {
                seat_state.touch_map.insert(id, point);
            },
            None => warn!("Received wl_touch::down without seat"),
        }
    }

    fn up(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        touch: &WlTouch,
        _: u32,
        _: u32,
        id: i32,
    ) {
        let seat_state = match self.seats.get_mut(&touch.seat().id()) {
            Some(seat_state) => seat_state,
            None => {
                warn!("Received wl_touch::up without seat");
                return;
            },
        };

        if let Some(point) = seat_state.touch_map.remove(&id) {
            self.tell_touch(id, &point, TouchPhase::Ended);
        }
    }

    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        touch: &WlTouch,
        _: u32,
        id: i32,
        position: (f64, f64),
    ) {
        let seat_state = match self.seats.get_mut(&touch.seat().id()) {
            Some(seat_state) => seat_state,
            None => {
                warn!("Received wl_touch::motion without seat");
                return;
            },
        };

        if let Some(point) = seat_state.touch_map.get_mut(&id) {
            point.location = position.into();
            let point = *point;
            self.tell_touch(id, &point, TouchPhase::Moved);
        }
    }

    fn cancel(&mut self, _: &Connection, _: &QueueHandle<Self>, touch: &WlTouch) {
        let seat_state = match self.seats.get_mut(&touch.seat().id()) {
            Some(seat_state) => seat_state,
            None => {
                warn!("Received wl_touch::cancel without seat");
                return;
            },
        };

        for (id, point) in std::mem::take(&mut seat_state.touch_map) {
            self.tell_touch(id, &point, TouchPhase::Cancelled);
        }
    }

    fn shape(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlTouch,
        _: i32,
        _: f64,
        _: f64,
    ) {
        // Blank.
    }

    fn orientation(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlTouch, _: i32, _: f64) {
        // Blank.
    }
}

impl WinitState {
    /// Tells of the fingers that a drag took as cancelled. Whatever the compositor still says of
    /// them, such as where the drag is, is not for the widgets under them.
    pub fn let_go_of_taken_fingers(&mut self) {
        let mut taken = Vec::new();
        for (window, state) in self.windows.get_mut() {
            let fingers = state.lock().unwrap().take_fingers_taken();
            taken.extend(fingers.into_iter().map(|finger| (*window, finger)));
        }
        if taken.is_empty() {
            return;
        }

        let mut points = Vec::new();
        for seat in self.seats.values_mut() {
            seat.touch_map.retain(|id, point| {
                let is_taken = taken.contains(&(point.window, *id));
                points.extend(is_taken.then_some((*id, *point)));
                !is_taken
            });
        }
        for (id, point) in points {
            self.tell_touch(id, &point, TouchPhase::Cancelled);
        }
    }

    /// Tells the window or the popup that `point` is on what became of it.
    fn tell_touch(&mut self, id: i32, point: &TouchPoint, phase: TouchPhase) {
        let Some(window) = self.windows.get_mut().get(&point.window) else { return };
        let mut window = window.lock().unwrap();
        if matches!(phase, TouchPhase::Ended | TouchPhase::Cancelled) {
            window.finger_up(id);
        }

        let (location, finger) = (point.location, id as u64);
        if let Some(id) = point.popup {
            let (x, y) = location.into();
            self.popup_events.push(PopupEvent::Touch { id, finger, phase, x, y });
            self.dispatched_events = true;
            return;
        }
        self.events_sink.push_window_event(
            WindowEvent::Touch(Touch {
                device_id: crate::event::DeviceId(crate::platform_impl::DeviceId::Wayland(
                    DeviceId,
                )),
                phase,
                location: location.to_physical(window.scale_factor()),
                force: None,
                id: finger,
            }),
            point.window,
        );
    }
}

/// The state of the touch point.
#[derive(Debug, Clone, Copy)]
pub struct TouchPoint {
    /// The window it went down on, or the one whose popup it did.
    window: WindowId,

    /// The popup it went down on.
    popup: Option<PopupId>,

    /// Where it is, from the origin of the surface it went down on.
    location: LogicalPosition<f64>,
}

pub trait TouchDataExt {
    fn seat(&self) -> &WlSeat;
}

impl TouchDataExt for WlTouch {
    fn seat(&self) -> &WlSeat {
        self.data::<TouchData>().expect("failed to get touch data.").seat()
    }
}

sctk::delegate_touch!(WinitState);
