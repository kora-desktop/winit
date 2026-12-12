//! Picture-in-picture windows (`xdg-pip-v1`): an `xdg_surface` the compositor keeps small, in a
//! corner and above every window. XML mirrors wayland-protocols merge request 132.

use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};

use sctk::globals::GlobalData;
use sctk::reexports::csd_frame::{WindowManagerCapabilities, WindowState};
use sctk::shell::xdg::window::DecorationMode;
use wayland_client::globals::{BindError, GlobalList};
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{delegate_dispatch, Connection, Dispatch, QueueHandle};
use wayland_protocols::xdg::shell::client::xdg_surface::{self, XdgSurface};
use wayland_protocols::xdg::shell::client::xdg_wm_base::XdgWmBase;

use crate::platform_impl::wayland::state::WinitState;
use crate::platform_impl::wayland::window::Configure;

pub mod protocol {
    use wayland_client;
    use wayland_client::protocol::*;
    use wayland_protocols::xdg::shell::client::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        use wayland_protocols::xdg::shell::client::__interfaces::*;
        wayland_scanner::generate_interfaces!("resources/protocols/xdg-pip-v1.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_client_code!("resources/protocols/xdg-pip-v1.xml");
}

use protocol::xdg_pip_v1::{self, XdgPipV1};
use protocol::xdg_wm_pip_v1::{self, XdgWmPipV1};

#[derive(Debug, Clone)]
pub struct PipManager {
    manager: XdgWmPipV1,
}

impl PipManager {
    pub fn new(globals: &GlobalList, queue: &QueueHandle<WinitState>) -> Result<Self, BindError> {
        Ok(Self { manager: globals.bind(queue, 1..=1, GlobalData)? })
    }

    /// Gives `surface` the picture-in-picture role. Commit it to ask for the first configure.
    pub fn create(
        &self,
        wm_base: &XdgWmBase,
        surface: WlSurface,
        app_id: Option<String>,
        queue: &QueueHandle<WinitState>,
    ) -> PipWindow {
        let data =
            PipData(Arc::new(Shared { surface: surface.clone(), pending: Mutex::default() }));
        let xdg_surface = wm_base.get_xdg_surface(&surface, queue, data.clone());
        let pip = self.manager.get_pip(&xdg_surface, queue, data);
        if let Some(app_id) = app_id {
            pip.set_app_id(app_id);
        }
        PipWindow { inner: Arc::new(PipInner { surface, xdg_surface, pip }) }
    }
}

/// A window whose surface has the picture-in-picture role. The last clone destroys it.
#[derive(Debug, Clone)]
pub struct PipWindow {
    inner: Arc<PipInner>,
}

#[derive(Debug)]
struct PipInner {
    surface: WlSurface,
    xdg_surface: XdgSurface,
    pip: XdgPipV1,
}

impl Drop for PipInner {
    fn drop(&mut self) {
        self.pip.destroy();
        self.xdg_surface.destroy();
        self.surface.destroy();
    }
}

impl PipWindow {
    pub fn wl_surface(&self) -> &WlSurface {
        &self.inner.surface
    }

    pub fn xdg_surface(&self) -> &XdgSurface {
        &self.inner.xdg_surface
    }

    pub fn set_app_id(&self, app_id: String) {
        self.inner.pip.set_app_id(app_id);
    }

    /// Starts a move answering the press or touch with `serial`.
    pub fn move_(&self, seat: &WlSeat, serial: u32) {
        self.inner.pip._move(seat, serial);
    }
}

/// The user data of a pip's `xdg_surface` and `xdg_pip_v1`.
#[derive(Debug, Clone)]
pub struct PipData(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    surface: WlSurface,
    /// What the compositor said since the last `xdg_surface.configure`.
    pending: Mutex<Pending>,
}

#[derive(Debug, Default)]
struct Pending {
    size: Option<(i32, i32)>,
    bounds: Option<(i32, i32)>,
}

/// The configure a pip surface gets as a window's: no decorations, no states.
pub fn window_configure(size: Option<(i32, i32)>, bounds: Option<(i32, i32)>) -> Configure {
    let side = |value: i32| NonZeroU32::new(value.max(0) as u32);
    Configure {
        new_size: size.map_or((None, None), |(w, h)| (side(w), side(h))),
        suggested_bounds: bounds
            .filter(|(w, h)| *w > 0 && *h > 0)
            .map(|(w, h)| (w as u32, h as u32)),
        decoration_mode: DecorationMode::Server,
        state: WindowState::empty(),
        capabilities: WindowManagerCapabilities::empty(),
    }
}

impl Dispatch<XdgWmPipV1, GlobalData, WinitState> for PipManager {
    fn event(
        _: &mut WinitState,
        _: &XdgWmPipV1,
        event: xdg_wm_pip_v1::Event,
        _: &GlobalData,
        _: &Connection,
        _: &QueueHandle<WinitState>,
    ) {
        let xdg_wm_pip_v1::Event::Permission { permission } = event;
        tracing::debug!("picture-in-picture permission: {permission:?}");
    }
}

impl Dispatch<XdgPipV1, PipData, WinitState> for PipManager {
    fn event(
        state: &mut WinitState,
        _: &XdgPipV1,
        event: xdg_pip_v1::Event,
        data: &PipData,
        _: &Connection,
        _: &QueueHandle<WinitState>,
    ) {
        let mut pending = data.0.pending.lock().unwrap();
        match event {
            xdg_pip_v1::Event::ConfigureBounds { width, height } => {
                pending.bounds = Some((width, height))
            },
            xdg_pip_v1::Event::ConfigureSize { width, height } => {
                pending.size = Some((width, height))
            },
            xdg_pip_v1::Event::Closed => {
                drop(pending);
                state.pip_closed(&data.0.surface);
            },
        }
    }
}

impl Dispatch<XdgSurface, PipData, WinitState> for PipManager {
    fn event(
        state: &mut WinitState,
        xdg_surface: &XdgSurface,
        event: xdg_surface::Event,
        data: &PipData,
        _: &Connection,
        _: &QueueHandle<WinitState>,
    ) {
        let xdg_surface::Event::Configure { serial } = event else { return };
        xdg_surface.ack_configure(serial);
        let configure = {
            let pending = data.0.pending.lock().unwrap();
            window_configure(pending.size, pending.bounds)
        };
        state.pip_configure(&data.0.surface, configure);
    }
}

delegate_dispatch!(WinitState: [XdgWmPipV1: GlobalData] => PipManager);
delegate_dispatch!(WinitState: [XdgPipV1: PipData] => PipManager);
delegate_dispatch!(WinitState: [XdgSurface: PipData] => PipManager);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_zero_size_leaves_the_app_its_own_choice() {
        let configure = window_configure(Some((0, 0)), Some((640, 360)));
        assert_eq!(configure.new_size, (None, None));
        assert_eq!(configure.suggested_bounds, Some((640, 360)));
        assert_eq!(configure.decoration_mode, DecorationMode::Server, "no frame on a pip");
    }

    #[test]
    fn a_given_size_is_the_new_size() {
        let configure = window_configure(Some((480, 270)), None);
        assert_eq!(configure.new_size, (NonZeroU32::new(480), NonZeroU32::new(270)));
        assert_eq!(configure.suggested_bounds, None);
    }
}
