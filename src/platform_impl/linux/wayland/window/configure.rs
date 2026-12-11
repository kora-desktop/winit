//! A configure as the window state applies it. SCTK's `WindowConfigure` cannot be built outside
//! it, and a picture-in-picture surface's configure does not come through SCTK.

use std::num::NonZeroU32;

use sctk::reexports::csd_frame::{WindowManagerCapabilities, WindowState};
use sctk::shell::xdg::window::{DecorationMode, WindowConfigure};

#[derive(Debug, Clone)]
pub struct Configure {
    pub new_size: (Option<NonZeroU32>, Option<NonZeroU32>),
    pub suggested_bounds: Option<(u32, u32)>,
    pub decoration_mode: DecorationMode,
    pub state: WindowState,
    pub capabilities: WindowManagerCapabilities,
}

impl Configure {
    pub fn is_maximized(&self) -> bool {
        self.state.contains(WindowState::MAXIMIZED)
    }

    pub fn is_fullscreen(&self) -> bool {
        self.state.contains(WindowState::FULLSCREEN)
    }

    pub fn is_resizing(&self) -> bool {
        self.state.contains(WindowState::RESIZING)
    }

    pub fn is_tiled(&self) -> bool {
        self.state.contains(WindowState::TILED)
    }
}

impl From<WindowConfigure> for Configure {
    fn from(configure: WindowConfigure) -> Self {
        Self {
            new_size: configure.new_size,
            suggested_bounds: configure.suggested_bounds,
            decoration_mode: configure.decoration_mode,
            state: configure.state,
            capabilities: configure.capabilities,
        }
    }
}
