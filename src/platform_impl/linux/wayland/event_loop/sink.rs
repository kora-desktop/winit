//! An event loop's sink to deliver events from the Wayland event callbacks.

use std::vec::Drain;

use crate::event::{DeviceEvent, DeviceId as RootDeviceId, DndWindowEvent, Event, WindowEvent};
use crate::platform_impl::platform::DeviceId as PlatformDeviceId;
use crate::window::WindowId as RootWindowId;

use super::{DeviceId, WindowId};

/// An event loop's sink to deliver events from the Wayland event callbacks
/// to the winit's user.
#[derive(Default)]
pub struct EventSink {
    pub window_events: Vec<Event<()>>,
}

impl EventSink {
    pub fn new() -> Self {
        Default::default()
    }

    /// Return `true` if there're pending events.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.window_events.is_empty()
    }

    /// Add new device event to a queue.
    #[inline]
    pub fn push_device_event(&mut self, event: DeviceEvent, device_id: DeviceId) {
        self.window_events.push(Event::DeviceEvent {
            event,
            device_id: RootDeviceId(PlatformDeviceId::Wayland(device_id)),
        });
    }

    /// Add new window event to a queue.
    #[inline]
    pub fn push_window_event(&mut self, event: WindowEvent, window_id: WindowId) {
        self.window_events.push(Event::WindowEvent { event, window_id: RootWindowId(window_id) });
    }

    /// Keeps the events up to a drag that comes over a window right after another was dropped,
    /// and returns the rest: the window answers for the drop first, which it does once it was
    /// told all there is, so what it asks for then is not the next drag's.
    pub fn hold_next_drag(&mut self) -> Vec<Event<()>> {
        let mut dropped = false;
        let next = self.window_events.iter().position(|event| match event {
            Event::WindowEvent { event: WindowEvent::Dnd(DndWindowEvent::Drop), .. } => {
                dropped = true;
                false
            },
            Event::WindowEvent {
                event: WindowEvent::Dnd(DndWindowEvent::Enter { .. }), ..
            } => dropped,
            _ => false,
        });
        next.map_or_else(Vec::new, |next| self.window_events.split_off(next))
    }

    #[inline]
    pub fn append(&mut self, other: &mut Self) {
        self.window_events.append(&mut other.window_events);
    }

    #[inline]
    pub fn drain(&mut self) -> Drain<'_, Event<()>> {
        self.window_events.drain(..)
    }
}
