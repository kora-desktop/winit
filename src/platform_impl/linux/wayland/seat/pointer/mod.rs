//! The pointer events.

use std::ops::Deref;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tracing::warn;

use sctk::reexports::client::delegate_dispatch;
use sctk::reexports::client::protocol::wl_pointer::{AxisSource, WlPointer};
use sctk::reexports::client::protocol::wl_seat::WlSeat;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::{Connection, Proxy, QueueHandle, Dispatch};
use sctk::reexports::protocols::wp::pointer_constraints::zv1::client::zwp_confined_pointer_v1::ZwpConfinedPointerV1;
use sctk::reexports::protocols::wp::pointer_constraints::zv1::client::zwp_locked_pointer_v1::ZwpLockedPointerV1;
use sctk::reexports::protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::WpCursorShapeDeviceV1;
use sctk::reexports::protocols::wp::cursor_shape::v1::client::wp_cursor_shape_manager_v1::WpCursorShapeManagerV1;
use sctk::reexports::protocols::wp::pointer_constraints::zv1::client::zwp_pointer_constraints_v1::{Lifetime, ZwpPointerConstraintsV1};
use sctk::reexports::client::globals::{BindError, GlobalList};
use sctk::reexports::csd_frame::FrameClick;
use sctk::reexports::protocols::wp::viewporter::client::wp_viewport::WpViewport;

use sctk::compositor::SurfaceData;
use sctk::globals::GlobalData;
use sctk::seat::pointer::{
    AxisScroll, PointerData, PointerDataExt, PointerEvent, PointerEventKind, PointerHandler,
};
use sctk::seat::SeatState;

use crate::dpi::{LogicalPosition, PhysicalPosition};
use crate::event::{ElementState, MouseButton, MouseScrollDelta, TouchPhase, WindowEvent};

use crate::platform_impl::wayland::seat::Held;
use crate::platform_impl::wayland::state::WinitState;
use crate::platform_impl::wayland::{self, DeviceId, WindowId};

pub mod relative_pointer;

impl PointerHandler for WinitState {
    fn pointer_frame(
        &mut self,
        connection: &Connection,
        _: &QueueHandle<Self>,
        pointer: &WlPointer,
        events: &[PointerEvent],
    ) {
        let seat = pointer.winit_data().seat();
        let seat_state = match self.seats.get(&seat.id()) {
            Some(seat_state) => seat_state,
            None => {
                warn!("Received pointer event without seat");
                return;
            },
        };

        let themed_pointer = match seat_state.pointer.as_ref() {
            Some(pointer) => pointer,
            None => {
                warn!("Received pointer event without pointer");
                return;
            },
        };

        let device_id = crate::event::DeviceId(crate::platform_impl::DeviceId::Wayland(DeviceId));

        for event in events {
            let scroll_phase =
                themed_pointer.pointer().winit_data().inner.lock().unwrap().follow(&event.kind);
            let surface = &event.surface;

            // The parent surface.
            let parent_surface = match event.surface.data::<SurfaceData>() {
                Some(data) => data.parent_surface().unwrap_or(surface),
                None => {
                    continue;
                },
            };

            let window_id = wayland::make_wid(parent_surface);

            // Check if this is a popup surface by looking through active popups
            let popup_match = self
                .popups
                .iter()
                .find(|(_, ps)| ps.popup.wl_surface() == surface)
                .map(|(id, ps)| (*id, ps.parent_id));

            if let Some((popup_id, parent_window_id)) = popup_match {
                // This is a pointer event on a popup surface - forward as popup event
                use super::super::types::xdg_popup::PopupEvent as PE;
                match event.kind {
                    PointerEventKind::Enter { .. } => {
                        // Re-register the themed pointer on the parent window so cursor
                        // setting works. The parent's pointer_left() already removed it
                        // when the pointer left the parent surface for the popup.
                        if let Some(window) = self.windows.get_mut().get_mut(&parent_window_id) {
                            let mut window = window.lock().unwrap();
                            window.pointer_entered(Arc::downgrade(themed_pointer));
                        }
                        self.popup_events.push(PE::PointerEnter {
                            id: popup_id,
                            x: event.position.0,
                            y: event.position.1,
                        });
                    },
                    PointerEventKind::Leave { .. } => {
                        // Remove the pointer from the parent window (it was re-added
                        // on popup enter). If the pointer re-enters the parent surface,
                        // the normal Enter handler will add it back.
                        if let Some(window) = self.windows.get_mut().get_mut(&parent_window_id) {
                            let mut window = window.lock().unwrap();
                            window.pointer_left(Arc::downgrade(themed_pointer));
                        }
                        self.popup_events.push(PE::PointerLeave { id: popup_id });
                    },
                    PointerEventKind::Motion { .. } => {
                        self.popup_events.push(PE::PointerMotion {
                            id: popup_id,
                            x: event.position.0,
                            y: event.position.1,
                        });
                    },
                    ref kind @ PointerEventKind::Press { button, serial, .. }
                    | ref kind @ PointerEventKind::Release { button, serial, .. } => {
                        pointer.winit_data().inner.lock().unwrap().latest_button_serial = serial;
                        self.popup_events.push(PE::PointerButton {
                            id: popup_id,
                            button,
                            pressed: matches!(kind, PointerEventKind::Press { .. }),
                        });
                    },
                    PointerEventKind::Axis { horizontal, vertical, source, .. } => {
                        self.popup_events.push(PE::PointerWheel {
                            id: popup_id,
                            delta: scroll_delta(&horizontal, &vertical, source, 1.),
                            phase: scroll_phase,
                        });
                    },
                }
                self.dispatched_events = true;
                continue;
            }

            // Ensure that window exists.
            let mut window = match self.windows.get_mut().get_mut(&window_id) {
                Some(window) => window.lock().unwrap(),
                None => continue,
            };

            let scale_factor = window.scale_factor();
            let position: PhysicalPosition<f64> =
                LogicalPosition::new(event.position.0, event.position.1).to_physical(scale_factor);

            match event.kind {
                // Pointer movements on decorations.
                PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. }
                    if parent_surface != surface =>
                {
                    if let Some(icon) = window.frame_point_moved(
                        seat,
                        surface,
                        Duration::ZERO,
                        event.position.0,
                        event.position.1,
                    ) {
                        let _ = themed_pointer.set_cursor(connection, icon);
                    }
                },
                PointerEventKind::Leave { .. } if parent_surface != surface => {
                    window.frame_point_left();
                },
                ref kind @ PointerEventKind::Press { button, serial, time }
                | ref kind @ PointerEventKind::Release { button, serial, time }
                    if parent_surface != surface =>
                {
                    let click = match wayland_button_to_winit(button) {
                        MouseButton::Left => FrameClick::Normal,
                        MouseButton::Right => FrameClick::Alternate,
                        _ => continue,
                    };
                    let pressed = matches!(kind, PointerEventKind::Press { .. });

                    // Emulate click on the frame.
                    window.frame_click(
                        click,
                        pressed,
                        seat,
                        serial,
                        Duration::from_millis(time as u64),
                        window_id,
                        &mut self.window_compositor_updates,
                    );
                },
                // Regular events on the main surface.
                PointerEventKind::Enter { .. } => {
                    self.events_sink
                        .push_window_event(WindowEvent::CursorEntered { device_id }, window_id);

                    window.pointer_entered(Arc::downgrade(themed_pointer));

                    // Set the currently focused surface.
                    pointer.winit_data().inner.lock().unwrap().surface = Some(window_id);

                    self.events_sink.push_window_event(
                        WindowEvent::CursorMoved { device_id, position },
                        window_id,
                    );
                },
                PointerEventKind::Leave { .. } => {
                    window.pointer_left(Arc::downgrade(themed_pointer));

                    // Remove the active surface.
                    pointer.winit_data().inner.lock().unwrap().surface = None;

                    self.events_sink
                        .push_window_event(WindowEvent::CursorLeft { device_id }, window_id);
                },
                PointerEventKind::Motion { .. } => {
                    self.events_sink.push_window_event(
                        WindowEvent::CursorMoved { device_id, position },
                        window_id,
                    );
                },
                ref kind @ PointerEventKind::Press { button, serial, .. }
                | ref kind @ PointerEventKind::Release { button, serial, .. } => {
                    // Update the last button serial.
                    pointer.winit_data().inner.lock().unwrap().latest_button_serial = serial;

                    let button = wayland_button_to_winit(button);
                    let state = if matches!(kind, PointerEventKind::Press { .. }) {
                        ElementState::Pressed
                    } else {
                        ElementState::Released
                    };
                    self.events_sink.push_window_event(
                        WindowEvent::MouseInput { device_id, state, button },
                        window_id,
                    );
                },
                PointerEventKind::Axis { horizontal, vertical, source, .. } => {
                    let delta = scroll_delta(&horizontal, &vertical, source, scale_factor);

                    self.events_sink.push_window_event(
                        WindowEvent::MouseWheel { device_id, delta, phase: scroll_phase },
                        window_id,
                    )
                },
            }
        }
    }
}

/// Whether a scroll begins and ends, as that of fingers on a touchpad does. A compositor need not
/// tell when a wheel or a pointing stick, whose source is `continuous`, stops.
fn has_phases(horizontal: &AxisScroll, vertical: &AxisScroll, source: Option<AxisSource>) -> bool {
    !matches!(source, Some(AxisSource::Wheel | AxisSource::WheelTilt | AxisSource::Continuous))
        && horizontal.discrete == 0
        && vertical.discrete == 0
}

/// The phase of one pointer frame's scroll, after a frame of phase `previous`.
fn scroll_phase(
    previous: TouchPhase,
    horizontal: &AxisScroll,
    vertical: &AxisScroll,
    source: Option<AxisSource>,
) -> TouchPhase {
    if horizontal.stop || vertical.stop {
        TouchPhase::Ended
    } else if !has_phases(horizontal, vertical, source)
        || matches!(previous, TouchPhase::Started | TouchPhase::Moved)
    {
        TouchPhase::Moved
    } else {
        TouchPhase::Started
    }
}

/// The `wl_pointer.axis` distance of one classic wheel notch: libinput's 15 degree click
/// angle, which compositors pass through as the pixel value.
const WHEEL_NOTCH_PIXELS: f64 = 15.0;

/// Turns one pointer frame's scroll into winit's delta.
///
/// Before `wl_seat` version 8 a high-resolution wheel reaches us as small `axis` values, with an
/// `axis_discrete` only on the frame where they add up to a notch. Reading a wheel's lines from
/// `axis` keeps every frame a line delta, so a smooth-scrolling client eases them all alike
/// instead of jumping by pixels between notches. Touchpads stay pixel deltas.
fn scroll_delta(
    horizontal: &AxisScroll,
    vertical: &AxisScroll,
    source: Option<AxisSource>,
    scale_factor: f64,
) -> MouseScrollDelta {
    let lines = |axis: &AxisScroll| {
        if axis.absolute != 0.0 {
            axis.absolute / WHEEL_NOTCH_PIXELS
        } else {
            f64::from(axis.discrete)
        }
    };

    // NOTE: Wayland sign convention is the inverse of winit.
    match source {
        Some(AxisSource::Wheel | AxisSource::WheelTilt) => {
            MouseScrollDelta::LineDelta(-lines(horizontal) as f32, -lines(vertical) as f32)
        },
        // Without a source, mice events have both pixel and discrete deltas at the same time,
        // so prefer the discrete values if they are present.
        _ if horizontal.discrete != 0 || vertical.discrete != 0 => {
            MouseScrollDelta::LineDelta((-horizontal.discrete) as f32, (-vertical.discrete) as f32)
        },
        _ => MouseScrollDelta::PixelDelta(
            LogicalPosition::new(-horizontal.absolute, -vertical.absolute)
                .to_physical(scale_factor),
        ),
    }
}

#[derive(Debug)]
pub struct WinitPointerData {
    /// The inner winit data associated with the pointer.
    inner: Mutex<WinitPointerDataInner>,

    /// The data required by the sctk.
    sctk_data: PointerData,

    /// Viewport for fractional cursor.
    viewport: Option<WpViewport>,
}

impl WinitPointerData {
    pub fn new(seat: WlSeat, viewport: Option<WpViewport>) -> Self {
        Self {
            inner: Mutex::new(WinitPointerDataInner::default()),
            sctk_data: PointerData::new(seat),
            viewport,
        }
    }

    pub fn lock_pointer(
        &self,
        pointer_constraints: &PointerConstraintsState,
        surface: &WlSurface,
        pointer: &WlPointer,
        queue_handle: &QueueHandle<WinitState>,
    ) {
        let mut inner = self.inner.lock().unwrap();
        if inner.locked_pointer.is_none() {
            inner.locked_pointer = Some(pointer_constraints.lock_pointer(
                surface,
                pointer,
                None,
                Lifetime::Persistent,
                queue_handle,
                GlobalData,
            ));
        }
    }

    pub fn unlock_pointer(&self) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(locked_pointer) = inner.locked_pointer.take() {
            locked_pointer.destroy();
        }
    }

    pub fn confine_pointer(
        &self,
        pointer_constraints: &PointerConstraintsState,
        surface: &WlSurface,
        pointer: &WlPointer,
        queue_handle: &QueueHandle<WinitState>,
    ) {
        self.inner.lock().unwrap().confined_pointer = Some(pointer_constraints.confine_pointer(
            surface,
            pointer,
            None,
            Lifetime::Persistent,
            queue_handle,
            GlobalData,
        ));
    }

    pub fn unconfine_pointer(&self) {
        let inner = self.inner.lock().unwrap();
        if let Some(confined_pointer) = inner.confined_pointer.as_ref() {
            confined_pointer.destroy();
        }
    }

    /// Seat associated with this pointer.
    pub fn seat(&self) -> &WlSeat {
        self.sctk_data.seat()
    }

    /// Active window.
    pub fn focused_window(&self) -> Option<WindowId> {
        self.inner.lock().unwrap().surface
    }

    /// Last button serial.
    pub fn latest_button_serial(&self) -> u32 {
        self.sctk_data.latest_button_serial().unwrap_or_default()
    }

    /// Serial of the press a drag may be asked for with.
    pub fn held_serial(&self) -> Option<u32> {
        self.inner.lock().unwrap().held.serial()
    }

    /// A drag or a menu of the compositor took what is held.
    pub fn let_go(&self) {
        self.inner.lock().unwrap().held.clear();
    }

    /// Last enter serial.
    pub fn latest_enter_serial(&self) -> u32 {
        self.sctk_data.latest_enter_serial().unwrap_or_default()
    }

    pub fn set_locked_cursor_position(&self, surface_x: f64, surface_y: f64) {
        let inner = self.inner.lock().unwrap();
        if let Some(locked_pointer) = inner.locked_pointer.as_ref() {
            locked_pointer.set_cursor_position_hint(surface_x, surface_y);
        }
    }

    pub fn viewport(&self) -> Option<&WpViewport> {
        self.viewport.as_ref()
    }
}

impl Drop for WinitPointerData {
    fn drop(&mut self) {
        if let Some(viewport) = self.viewport.take() {
            viewport.destroy();
        }
    }
}

impl PointerDataExt for WinitPointerData {
    fn pointer_data(&self) -> &PointerData {
        &self.sctk_data
    }
}

#[derive(Debug)]
pub struct WinitPointerDataInner {
    /// The associated locked pointer.
    locked_pointer: Option<ZwpLockedPointerV1>,

    /// The associated confined pointer.
    confined_pointer: Option<ZwpConfinedPointerV1>,

    /// Serial of the last button event.
    latest_button_serial: u32,

    /// The buttons that are down.
    held: Held<u32>,

    /// Currently focused window.
    surface: Option<WindowId>,

    /// Current axis phase.
    phase: TouchPhase,
}

impl WinitPointerDataInner {
    /// Follows what is held and the scroll of fingers through every pointer event, and returns
    /// the phase of one that scrolls.
    fn follow(&mut self, event: &PointerEventKind) -> TouchPhase {
        match event {
            PointerEventKind::Press { button, serial, .. } => self.held.press(*button, *serial),
            PointerEventKind::Release { button, .. } => self.held.release(button),
            // The pointer leaves nothing while a button is held but for a drag.
            PointerEventKind::Leave { .. } => self.held.clear(),
            _ => {},
        }
        match event {
            PointerEventKind::Axis { horizontal, vertical, source, .. } => {
                let phase = scroll_phase(self.phase, horizontal, vertical, *source);

                // Only fingers have a scroll under way, so one after a wheel starts anew.
                self.phase = if has_phases(horizontal, vertical, *source) {
                    phase
                } else {
                    TouchPhase::Ended
                };
                phase
            },
            // The next surface gets the end.
            PointerEventKind::Leave { .. } => {
                self.phase = TouchPhase::Ended;
                self.phase
            },
            _ => self.phase,
        }
    }
}

impl Drop for WinitPointerDataInner {
    fn drop(&mut self) {
        if let Some(locked_pointer) = self.locked_pointer.take() {
            locked_pointer.destroy();
        }

        if let Some(confined_pointer) = self.confined_pointer.take() {
            confined_pointer.destroy();
        }
    }
}

impl Default for WinitPointerDataInner {
    fn default() -> Self {
        Self {
            surface: None,
            locked_pointer: None,
            confined_pointer: None,
            latest_button_serial: 0,
            held: Held::default(),
            phase: TouchPhase::Ended,
        }
    }
}

/// Convert the Wayland button into winit.
fn wayland_button_to_winit(button: u32) -> MouseButton {
    // These values are coming from <linux/input-event-codes.h>.
    const BTN_LEFT: u32 = 0x110;
    const BTN_RIGHT: u32 = 0x111;
    const BTN_MIDDLE: u32 = 0x112;
    const BTN_SIDE: u32 = 0x113;
    const BTN_EXTRA: u32 = 0x114;
    const BTN_FORWARD: u32 = 0x115;
    const BTN_BACK: u32 = 0x116;

    match button {
        BTN_LEFT => MouseButton::Left,
        BTN_RIGHT => MouseButton::Right,
        BTN_MIDDLE => MouseButton::Middle,
        BTN_BACK | BTN_SIDE => MouseButton::Back,
        BTN_FORWARD | BTN_EXTRA => MouseButton::Forward,
        button => MouseButton::Other(button as u16),
    }
}

pub trait WinitPointerDataExt {
    fn winit_data(&self) -> &WinitPointerData;
}

impl WinitPointerDataExt for WlPointer {
    fn winit_data(&self) -> &WinitPointerData {
        self.data::<WinitPointerData>().expect("failed to get pointer data.")
    }
}

pub struct PointerConstraintsState {
    pointer_constraints: ZwpPointerConstraintsV1,
}

impl PointerConstraintsState {
    pub fn new(
        globals: &GlobalList,
        queue_handle: &QueueHandle<WinitState>,
    ) -> Result<Self, BindError> {
        let pointer_constraints = globals.bind(queue_handle, 1..=1, GlobalData)?;
        Ok(Self { pointer_constraints })
    }
}

impl Deref for PointerConstraintsState {
    type Target = ZwpPointerConstraintsV1;

    fn deref(&self) -> &Self::Target {
        &self.pointer_constraints
    }
}

impl Dispatch<ZwpPointerConstraintsV1, GlobalData, WinitState> for PointerConstraintsState {
    fn event(
        _state: &mut WinitState,
        _proxy: &ZwpPointerConstraintsV1,
        _event: <ZwpPointerConstraintsV1 as wayland_client::Proxy>::Event,
        _data: &GlobalData,
        _conn: &Connection,
        _qhandle: &QueueHandle<WinitState>,
    ) {
    }
}

impl Dispatch<ZwpLockedPointerV1, GlobalData, WinitState> for PointerConstraintsState {
    fn event(
        _state: &mut WinitState,
        _proxy: &ZwpLockedPointerV1,
        _event: <ZwpLockedPointerV1 as wayland_client::Proxy>::Event,
        _data: &GlobalData,
        _conn: &Connection,
        _qhandle: &QueueHandle<WinitState>,
    ) {
    }
}

impl Dispatch<ZwpConfinedPointerV1, GlobalData, WinitState> for PointerConstraintsState {
    fn event(
        _state: &mut WinitState,
        _proxy: &ZwpConfinedPointerV1,
        _event: <ZwpConfinedPointerV1 as wayland_client::Proxy>::Event,
        _data: &GlobalData,
        _conn: &Connection,
        _qhandle: &QueueHandle<WinitState>,
    ) {
    }
}

impl Dispatch<WpCursorShapeDeviceV1, GlobalData, WinitState> for SeatState {
    fn event(
        _: &mut WinitState,
        _: &WpCursorShapeDeviceV1,
        _: <WpCursorShapeDeviceV1 as Proxy>::Event,
        _: &GlobalData,
        _: &Connection,
        _: &QueueHandle<WinitState>,
    ) {
        unreachable!("wp_cursor_shape_manager has no events")
    }
}

impl Dispatch<WpCursorShapeManagerV1, GlobalData, WinitState> for SeatState {
    fn event(
        _: &mut WinitState,
        _: &WpCursorShapeManagerV1,
        _: <WpCursorShapeManagerV1 as Proxy>::Event,
        _: &GlobalData,
        _: &Connection,
        _: &QueueHandle<WinitState>,
    ) {
        unreachable!("wp_cursor_device_manager has no events")
    }
}

delegate_dispatch!(WinitState: [ WlPointer: WinitPointerData] => SeatState);
delegate_dispatch!(WinitState: [ WpCursorShapeManagerV1: GlobalData] => SeatState);
delegate_dispatch!(WinitState: [ WpCursorShapeDeviceV1: GlobalData] => SeatState);
delegate_dispatch!(WinitState: [ZwpPointerConstraintsV1: GlobalData] => PointerConstraintsState);
delegate_dispatch!(WinitState: [ZwpLockedPointerV1: GlobalData] => PointerConstraintsState);
delegate_dispatch!(WinitState: [ZwpConfinedPointerV1: GlobalData] => PointerConstraintsState);

#[cfg(test)]
mod tests {
    use super::*;

    /// One `wl_pointer` frame's scroll as SCTK merges it: vertical `axis`, `axis_discrete`, and
    /// `axis_source`.
    fn frame(absolute: f64, discrete: i32, source: AxisSource) -> MouseScrollDelta {
        let vertical = AxisScroll { absolute, discrete, stop: false };
        scroll_delta(&AxisScroll::default(), &vertical, Some(source), 1.5)
    }

    fn lines(delta: MouseScrollDelta) -> f32 {
        let MouseScrollDelta::LineDelta(x, y) = delta else {
            panic!("expected a line delta, got {delta:?}");
        };
        assert_eq!(x, 0.0);
        y
    }

    // What a `wl_seat` v7 client gets from cosmic-comp (smithay) for one notch down.

    #[test]
    fn a_classic_wheel_notch_is_one_line() {
        // libinput: value120 120, 15 px; smithay sends `axis_discrete` 1 with it.
        assert_eq!(lines(frame(15.0, 1, AxisSource::Wheel)), -1.0);
    }

    #[test]
    fn a_high_resolution_notch_is_eight_eighth_lines() {
        // libinput: value120 15 eight times, 1.875 px each; smithay sends `axis_discrete` 1
        // only once the eighth adds up to 120.
        let notch: Vec<f32> =
            (1..=8).map(|i| lines(frame(1.875, i32::from(i == 8), AxisSource::Wheel))).collect();

        assert_eq!(notch, [-0.125; 8]);
    }

    #[test]
    fn a_tilted_wheel_is_lines() {
        let horizontal = AxisScroll { absolute: 15.0, discrete: 1, stop: false };
        let delta =
            scroll_delta(&horizontal, &AxisScroll::default(), Some(AxisSource::WheelTilt), 1.0);

        assert_eq!(delta, MouseScrollDelta::LineDelta(-1.0, 0.0));
    }

    #[test]
    fn a_reduced_scroll_speed_scales_the_lines() {
        // cosmic-comp scales value120 and the pixels by its scroll factor, here 0.5, so
        // `axis_discrete` only comes every second notch.
        let deltas: Vec<f32> = [(7.5, 0), (7.5, 1)]
            .map(|(absolute, discrete)| lines(frame(absolute, discrete, AxisSource::Wheel)))
            .to_vec();

        assert_eq!(deltas, [-0.5, -0.5]);
    }

    #[test]
    fn a_touchpad_stays_physical_pixels() {
        let swipe: Vec<MouseScrollDelta> =
            [3.2, 5.0, 4.0].map(|absolute| frame(absolute, 0, AxisSource::Finger)).to_vec();

        assert_eq!(swipe, [3.2, 5.0, 4.0].map(|y: f64| pixels(-y * 1.5)).to_vec());
    }

    #[test]
    fn a_frame_without_a_source_keeps_preferring_discrete() {
        let notch = AxisScroll { absolute: 15.0, discrete: 1, stop: false };
        let nudge = AxisScroll { absolute: 2.0, discrete: 0, stop: false };
        let none = AxisScroll::default();

        assert_eq!(scroll_delta(&none, &notch, None, 1.0), MouseScrollDelta::LineDelta(0.0, -1.0));
        assert_eq!(scroll_delta(&none, &nudge, None, 1.0), pixels(-2.0));
    }

    #[test]
    fn only_fingers_begin_a_scroll() {
        let turn = AxisScroll { absolute: 4.0, discrete: 0, stop: false };
        let none = AxisScroll::default();
        let phase = |previous, source| scroll_phase(previous, &none, &turn, Some(source));

        assert_eq!(phase(TouchPhase::Ended, AxisSource::Finger), TouchPhase::Started);
        assert_eq!(phase(TouchPhase::Started, AxisSource::Finger), TouchPhase::Moved);
        for source in [AxisSource::Wheel, AxisSource::WheelTilt, AxisSource::Continuous] {
            assert_eq!(phase(TouchPhase::Ended, source), TouchPhase::Moved, "{source:?}");
            assert!(!has_phases(&none, &turn, Some(source)), "{source:?}");
        }

        // A swipe along one axis stops on that one alone.
        let stop = AxisScroll { stop: true, ..AxisScroll::default() };
        let ended = scroll_phase(TouchPhase::Moved, &none, &stop, Some(AxisSource::Finger));
        assert_eq!(ended, TouchPhase::Ended);
    }

    #[test]
    fn a_drag_needs_a_button_that_is_held() {
        const LEFT: u32 = 0x110;
        let press = |serial| PointerEventKind::Press { time: 0, button: LEFT, serial };
        let mut pointer = WinitPointerDataInner::default();

        let _ = pointer.follow(&press(3));
        let _ = pointer.follow(&PointerEventKind::Motion { time: 0 });
        assert_eq!(pointer.held.serial(), Some(3));
        let _ = pointer.follow(&PointerEventKind::Release { time: 0, button: LEFT, serial: 4 });
        assert_eq!(pointer.held.serial(), None);

        // A drag that someone else began took the pointer away, and its release too.
        let _ = pointer.follow(&press(5));
        let _ = pointer.follow(&PointerEventKind::Leave { serial: 6 });
        assert_eq!(pointer.held.serial(), None);
    }

    #[test]
    fn a_swipe_begins_anew_after_the_pointer_left() {
        let axis = |source, stop| PointerEventKind::Axis {
            time: 0,
            horizontal: AxisScroll::default(),
            vertical: AxisScroll { absolute: if stop { 0.0 } else { 4.0 }, discrete: 0, stop },
            source: Some(source),
        };
        let swipe = axis(AxisSource::Finger, false);
        let mut pointer = WinitPointerDataInner::default();

        assert_eq!(pointer.follow(&swipe), TouchPhase::Started);
        let _ = pointer.follow(&PointerEventKind::Motion { time: 0 });
        assert_eq!(pointer.follow(&swipe), TouchPhase::Moved);
        // Another app's window gets the end.
        let _ = pointer.follow(&PointerEventKind::Leave { serial: 0 });
        let _ = pointer.follow(&PointerEventKind::Enter { serial: 0 });
        assert_eq!(pointer.follow(&swipe), TouchPhase::Started);
        assert_eq!(pointer.follow(&axis(AxisSource::Finger, true)), TouchPhase::Ended);

        // A wheel's is no swipe under way.
        assert_eq!(pointer.follow(&axis(AxisSource::Wheel, false)), TouchPhase::Moved);
        assert_eq!(pointer.follow(&swipe), TouchPhase::Started);
    }

    fn pixels(y: f64) -> MouseScrollDelta {
        MouseScrollDelta::PixelDelta(PhysicalPosition::new(-0.0, y))
    }
}
