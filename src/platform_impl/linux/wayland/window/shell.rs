//! The role a window's surface has: an ordinary toplevel, or a picture-in-picture surface that
//! has no title, states or decorations.

use sctk::reexports::client::protocol::wl_output::WlOutput;
use sctk::reexports::client::protocol::wl_seat::WlSeat;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::protocols::xdg::shell::client::xdg_surface::XdgSurface;
use sctk::reexports::protocols::xdg::shell::client::xdg_toplevel::{ResizeEdge, XdgToplevel};
use sctk::shell::xdg::window::{DecorationMode, Window};
use sctk::shell::xdg::XdgSurface as _;
use sctk::shell::WaylandSurface;

use crate::platform_impl::wayland::types::xdg_pip::PipWindow;

#[derive(Debug, Clone)]
pub enum ShellWindow {
    Toplevel(Window),
    Pip(PipWindow),
}

impl ShellWindow {
    pub fn wl_surface(&self) -> &WlSurface {
        match self {
            Self::Toplevel(window) => window.wl_surface(),
            Self::Pip(pip) => pip.wl_surface(),
        }
    }

    pub fn xdg_surface(&self) -> &XdgSurface {
        match self {
            Self::Toplevel(window) => window.xdg_surface(),
            Self::Pip(pip) => pip.xdg_surface(),
        }
    }

    pub fn toplevel(&self) -> Option<&Window> {
        match self {
            Self::Toplevel(window) => Some(window),
            Self::Pip(_) => None,
        }
    }

    pub fn xdg_toplevel(&self) -> Option<&XdgToplevel> {
        self.toplevel().map(Window::xdg_toplevel)
    }

    pub fn commit(&self) {
        self.wl_surface().commit();
    }

    pub fn set_buffer_scale(&self, scale: u32) -> Result<(), ()> {
        match self {
            Self::Toplevel(window) => window.set_buffer_scale(scale).map_err(|_| ()),
            Self::Pip(pip) => {
                pip.wl_surface().set_buffer_scale(scale as i32);
                Ok(())
            },
        }
    }

    pub fn set_app_id(&self, app_id: impl Into<String>) {
        match self {
            Self::Toplevel(window) => window.set_app_id(app_id),
            Self::Pip(pip) => pip.set_app_id(app_id.into()),
        }
    }

    /// Starts a move answering the press or touch with `serial`.
    pub fn move_(&self, seat: &WlSeat, serial: u32) {
        match self {
            Self::Toplevel(window) => window.move_(seat, serial),
            Self::Pip(pip) => pip.move_(seat, serial),
        }
    }

    // A pip has none of what follows: the compositor sizes and places it.

    pub fn set_title(&self, title: impl Into<String>) {
        if let Some(window) = self.toplevel() {
            window.set_title(title);
        }
    }

    pub fn set_min_size(&self, size: Option<(u32, u32)>) {
        if let Some(window) = self.toplevel() {
            window.set_min_size(size);
        }
    }

    pub fn set_max_size(&self, size: Option<(u32, u32)>) {
        if let Some(window) = self.toplevel() {
            window.set_max_size(size);
        }
    }

    pub fn set_minimized(&self) {
        if let Some(window) = self.toplevel() {
            window.set_minimized();
        }
    }

    pub fn set_maximized(&self) {
        if let Some(window) = self.toplevel() {
            window.set_maximized();
        }
    }

    pub fn unset_maximized(&self) {
        if let Some(window) = self.toplevel() {
            window.unset_maximized();
        }
    }

    pub fn set_fullscreen(&self, output: Option<&WlOutput>) {
        if let Some(window) = self.toplevel() {
            window.set_fullscreen(output);
        }
    }

    pub fn unset_fullscreen(&self) {
        if let Some(window) = self.toplevel() {
            window.unset_fullscreen();
        }
    }

    pub fn request_decoration_mode(&self, mode: Option<DecorationMode>) {
        if let Some(window) = self.toplevel() {
            window.request_decoration_mode(mode);
        }
    }

    pub fn resize(&self, seat: &WlSeat, serial: u32, edges: ResizeEdge) {
        if let Some(window) = self.toplevel() {
            window.resize(seat, serial, edges);
        }
    }

    pub fn show_window_menu(&self, seat: &WlSeat, serial: u32, position: (i32, i32)) {
        if let Some(window) = self.toplevel() {
            window.show_window_menu(seat, serial, position);
        }
    }
}
