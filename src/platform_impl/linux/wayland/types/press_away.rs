//! Tells a window of a press that landed elsewhere, such as on its title bar or the desktop, and
//! leaves the keyboard where it is: what is open inside the window closes as a popup would.
//! XML mirrors cosmic-comp's layer_surface_dismiss.xml (version 2).

use sctk::globals::GlobalData;
use sctk::reexports::client::globals::{BindError, GlobalList};
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::{delegate_dispatch, Connection, Dispatch, Proxy, QueueHandle};

use crate::event::WindowEvent;
use crate::platform_impl::wayland::state::WinitState;
use crate::platform_impl::wayland::WindowId;

pub mod protocol {
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("resources/protocols/layer_surface_dismiss.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_client_code!("resources/protocols/layer_surface_dismiss.xml");
}

use protocol::zcosmic_layer_surface_dismiss_manager_v1::ZcosmicLayerSurfaceDismissManagerV1;
use protocol::zcosmic_layer_surface_dismiss_v1::{Event, ZcosmicLayerSurfaceDismissV1};

#[derive(Debug, Clone)]
pub struct PressAwayManager {
    manager: ZcosmicLayerSurfaceDismissManagerV1,
}

impl PressAwayManager {
    pub fn new(globals: &GlobalList, queue: &QueueHandle<WinitState>) -> Result<Self, BindError> {
        Ok(Self { manager: globals.bind(queue, 2..=2, GlobalData)? })
    }

    pub fn watch(
        &self,
        window: WindowId,
        surface: &WlSurface,
        queue: &QueueHandle<WinitState>,
    ) -> PressAway {
        let controller = self.manager.get_dismiss_controller(surface, queue, window);
        // An on-screen keyboard or a screenshot's overlay must not close what it is used on.
        controller.set_ignore_layer_clicks();
        PressAway { controller }
    }
}

/// Told of one press at a time, and only while the window has the keyboard.
#[derive(Debug)]
pub struct PressAway {
    controller: ZcosmicLayerSurfaceDismissV1,
}

impl PressAway {
    pub fn listen(&self, listen: bool) {
        if listen {
            self.controller.arm();
        } else {
            self.controller.disarm();
        }
    }

    #[cfg(test)]
    pub fn id(&self) -> u32 {
        self.controller.id().protocol_id()
    }

    /// Counts `popup` as part of the window while the returned value lives.
    pub fn include(&self, popup: &WlSurface) -> Included {
        self.controller.add_to_group(popup);
        Included { controller: self.controller.clone(), popup: popup.clone() }
    }
}

impl Drop for PressAway {
    fn drop(&mut self) {
        self.controller.destroy();
    }
}

#[derive(Debug)]
pub struct Included {
    controller: ZcosmicLayerSurfaceDismissV1,
    popup: WlSurface,
}

impl Drop for Included {
    fn drop(&mut self) {
        if self.controller.is_alive() {
            self.controller.remove_from_group(&self.popup);
        }
    }
}

impl Dispatch<ZcosmicLayerSurfaceDismissManagerV1, GlobalData, WinitState> for PressAwayManager {
    fn event(
        _state: &mut WinitState,
        _proxy: &ZcosmicLayerSurfaceDismissManagerV1,
        _event: <ZcosmicLayerSurfaceDismissManagerV1 as Proxy>::Event,
        _data: &GlobalData,
        _conn: &Connection,
        _queue: &QueueHandle<WinitState>,
    ) {
    }
}

impl Dispatch<ZcosmicLayerSurfaceDismissV1, WindowId, WinitState> for PressAwayManager {
    fn event(
        state: &mut WinitState,
        _proxy: &ZcosmicLayerSurfaceDismissV1,
        event: Event,
        window_id: &WindowId,
        _conn: &Connection,
        _queue: &QueueHandle<WinitState>,
    ) {
        let Event::DismissRequested = event;
        let Some(window) = state.windows.get_mut().get(window_id) else {
            return;
        };
        // The compositor stopped listening with this event.
        window.lock().unwrap().listen_for_presses_away();
        state.events_sink.push_window_event(WindowEvent::PressedAway, *window_id);
    }
}

delegate_dispatch!(WinitState: [ZcosmicLayerSurfaceDismissManagerV1: GlobalData] => PressAwayManager);
delegate_dispatch!(WinitState: [ZcosmicLayerSurfaceDismissV1: WindowId] => PressAwayManager);
