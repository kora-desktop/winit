//! Presses and answers as a compositor sends them, and the requests it gets for them.

use std::cell::{Cell, RefCell};
use std::fs::File;
use std::io::{ErrorKind, IoSlice, Read, Write};
use std::os::unix::io::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use rustix::net::{sendmsg, SendAncillaryBuffer, SendAncillaryMessage, SendFlags};

use sctk::reexports::calloop_wayland_source::WaylandSource;
use sctk::reexports::client::globals::registry_queue_init;
use sctk::reexports::client::{ConnectError, Connection, Proxy};
use sctk::shell::xdg::window::WindowDecorations;

use crate::dpi::{LogicalPosition, LogicalSize};
use crate::event::{Event, MouseScrollDelta, TouchPhase, WindowEvent};
use crate::event_loop::{AsyncRequestSerial, ControlFlow};
use crate::platform_impl::wayland::event_loop::ActiveEventLoop;
use crate::platform_impl::wayland::make_wid;
use crate::platform_impl::wayland::state::WinitState;
use crate::platform_impl::wayland::types::xdg_activation::{ask_for_token, XdgActivationTokenData};
use crate::platform_impl::wayland::types::xdg_popup::{PopupEvent, PopupId, PopupSettings};
use crate::platform_impl::wayland::window::{ShellWindow, WindowState};
use crate::window::{ResizeDirection, WindowId};

const GLOBALS: [(&str, u32); 8] = [
    ("wl_compositor", 4),
    ("wl_shm", 1),
    ("wl_seat", 5),
    ("wl_data_device_manager", 3),
    ("xdg_wm_base", 3),
    ("xdg_activation_v1", 1),
    // Without it the cursor's pictures are read from the disk.
    ("wp_cursor_shape_manager_v1", 1),
    ("zcosmic_layer_surface_dismiss_manager_v1", 2),
];
// The first objects of a client that asks for the globals.
const REGISTRY: u32 = 2;
const SYNC: u32 = 3;

const POINTER: u32 = 1;
const KEYBOARD: u32 = 2;
const TOUCH: u32 = 4;

// The opcodes of the requests for a press elsewhere.
const ARM: u32 = 1;
const ADD_TO_GROUP: u32 = 3;
const REMOVE_FROM_GROUP: u32 = 4;
const IGNORE_LAYER_CLICKS: u32 = 5;

const LEFT: u32 = 0x110;
const RIGHT: u32 = 0x111;

/// What a press can lead to that the compositor wants its serial for.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Way {
    Move,
    Resize,
    Menu,
    Popup,
    Drag,
}

const WAYS: [Way; 5] = [Way::Move, Way::Resize, Way::Menu, Way::Popup, Way::Drag];

/// A window and the compositor's end of its connection.
struct Desk {
    target: ActiveEventLoop,
    window: Arc<Mutex<WindowState>>,
    surface: u32,
    toplevel: u32,
    pointer: Option<u32>,
    keyboard: Option<u32>,
    touch: Option<u32>,
    device: u32,
    server: UnixStream,
}

fn send(server: &mut UnixStream, object: u32, opcode: u32, arguments: &[u32]) {
    let size = 8 + 4 * arguments.len() as u32;
    let words = [object, (size << 16) | opcode];
    let bytes = words.iter().chain(arguments).flat_map(|word| word.to_ne_bytes());
    server.write_all(&bytes.collect::<Vec<_>>()).unwrap();
}

fn string(text: &str) -> Vec<u32> {
    let mut bytes = [text.as_bytes(), &[0]].concat();
    let length = bytes.len() as u32;
    bytes.resize((bytes.len() + 3) & !3, 0);
    let words = bytes.chunks(4).map(|word| u32::from_ne_bytes(word.try_into().unwrap()));
    [length].into_iter().chain(words).collect()
}

impl Desk {
    /// None without a libwayland-client to load, as on CI's 32-bit Linux runners, or without a
    /// libxkbcommon where there is a keyboard.
    fn new(capabilities: u32) -> Option<Self> {
        if capabilities & KEYBOARD != 0 && xkbcommon_dl::xkbcommon_option().is_none() {
            eprintln!("SKIPPED: there is no libxkbcommon to load");
            return None;
        }
        let (client, mut server) = UnixStream::pair().unwrap();
        for (name, (interface, version)) in GLOBALS.into_iter().enumerate() {
            let global = [vec![name as u32 + 1], string(interface), vec![version]].concat();
            send(&mut server, REGISTRY, 0, &global);
        }
        send(&mut server, SYNC, 0, &[0]);

        let connection = match Connection::from_socket(client) {
            Ok(connection) => connection,
            Err(ConnectError::NoWaylandLib) => {
                eprintln!("SKIPPED: there is no libwayland-client to load");
                return None;
            },
            Err(err) => panic!("{err}"),
        };
        let (globals, mut queue) = registry_queue_init::<WinitState>(&connection).unwrap();
        let queue_handle = queue.handle();
        let event_loop = calloop::EventLoop::try_new().unwrap();
        let mut state = WinitState::new(&globals, &queue_handle, event_loop.handle()).unwrap();

        let seat = state.seat_state.seats().next().unwrap();
        send(&mut server, seat.id().protocol_id(), 0, &[capabilities]);
        queue.blocking_dispatch(&mut state).unwrap();
        let of_seat = &state.seats[&seat.id()];
        let pointer = of_seat.pointer.as_ref().map(|it| it.pointer().id().protocol_id());
        let keyboard = of_seat.keyboard_state.as_ref().map(|it| it.keyboard.id().protocol_id());
        let touch = of_seat.touch.as_ref().map(|it| it.id().protocol_id());
        let device = of_seat.data_device.as_ref().unwrap().id().protocol_id();

        let surface = state.compositor_state.create_surface(&queue_handle);
        let toplevel = state.xdg_shell.create_window(
            surface.clone(),
            WindowDecorations::RequestServer,
            &queue_handle,
        );
        let window = ShellWindow::Toplevel(toplevel);
        let toplevel = window.xdg_toplevel().unwrap().id().protocol_id();
        let size = LogicalSize::new(800., 600.).into();
        let window =
            WindowState::new(connection.clone(), &queue_handle, &state, size, window, None);
        let window = Arc::new(Mutex::new(window));
        state.windows.get_mut().insert(make_wid(&surface), window.clone());

        let source = WaylandSource::new(connection.clone(), queue);
        let target = ActiveEventLoop {
            event_loop_awakener: calloop::ping::make_ping().unwrap().0,
            queue_handle,
            control_flow: Cell::new(ControlFlow::default()),
            exit: Cell::new(None),
            state: RefCell::new(state),
            wayland_dispatcher: calloop::Dispatcher::new(
                source,
                |_, queue, state: &mut WinitState| queue.dispatch_pending(state),
            ),
            connection,
        };
        server.set_nonblocking(true).unwrap();
        let surface = surface.id().protocol_id();
        Some(Self { target, window, surface, toplevel, pointer, keyboard, touch, device, server })
    }

    fn hears(&mut self, object: u32, opcode: u32, arguments: &[u32]) {
        send(&mut self.server, object, opcode, arguments);
        self.dispatches();
    }

    fn dispatches(&mut self) {
        let mut source = self.target.wayland_dispatcher.as_source_mut();
        source.queue().blocking_dispatch(&mut self.target.state.borrow_mut()).unwrap();
    }

    /// One event of the mouse.
    fn mouse(&mut self, opcode: u32, arguments: &[u32]) {
        let pointer = self.pointer.unwrap();
        self.hears(pointer, opcode, arguments);
        self.hears(pointer, 5, &[]);
    }

    fn mouse_enters(&mut self, serial: u32) {
        self.mouse(0, &[serial, self.surface, 5 << 8, 5 << 8]);
    }

    fn mouse_leaves(&mut self, serial: u32) {
        self.mouse(1, &[serial, self.surface]);
    }

    fn button(&mut self, button: u32, pressed: bool, serial: u32) {
        self.mouse(3, &[serial, 0, button, pressed.into()]);
    }

    /// The keyboard comes to `surface`, its keys without a repeat.
    fn keys_go_to(&mut self, surface: u32, serial: u32) {
        let keyboard = self.keyboard.unwrap();
        self.hears(keyboard, 5, &[0, 0]);
        self.hears(keyboard, 1, &[serial, surface, 0]);
    }

    fn key(&mut self, serial: u32) {
        let keyboard = self.keyboard.unwrap();
        for (pressed, serial) in [(1, serial), (0, serial + 1)] {
            self.hears(keyboard, 3, &[serial, 0, 57, pressed]);
        }
    }

    /// One event of a finger.
    fn finger(&mut self, opcode: u32, arguments: &[u32]) {
        let touch = self.touch.unwrap();
        self.hears(touch, opcode, arguments);
        self.hears(touch, 3, &[]);
    }

    fn finger_down_on(&mut self, surface: u32, finger: u32, serial: u32) {
        self.finger(0, &[serial, 0, surface, finger, 5 << 8, 5 << 8]);
    }

    fn finger_down(&mut self, finger: u32, serial: u32) {
        self.finger_down_on(self.surface, finger, serial);
    }

    fn finger_moves(&mut self, finger: u32, x: u32, y: u32) {
        self.finger(2, &[0, finger, x << 8, y << 8]);
    }

    fn finger_up(&mut self, finger: u32, serial: u32) {
        self.finger(1, &[serial, 0, finger]);
    }

    fn fingers_cancelled(&mut self) {
        self.hears(self.touch.unwrap(), 4, &[]);
    }

    /// The object that tells the window of a press elsewhere.
    fn away(&self) -> u32 {
        self.window().press_away_id().unwrap()
    }

    fn window(&self) -> MutexGuard<'_, WindowState> {
        self.window.lock().unwrap()
    }

    fn id(&self) -> crate::platform_impl::wayland::WindowId {
        make_wid(self.window().window.wl_surface())
    }

    fn opens_popup(&self) -> PopupId {
        let parent_id = WindowId::from(u64::from(self.id()));
        let settings = PopupSettings { parent_id, grab: true, ..Default::default() };
        self.target.create_popup(settings).unwrap()
    }

    /// Presents to `popup`: what the compositor answers with once it shows that.
    fn presents(&mut self, popup: PopupId) -> u32 {
        self.requests();
        self.target.popup_frames(popup).unwrap().pre_present_notify();
        let surface = self.popup_surface(popup);
        let frame = |asked: &(u32, u32, Vec<u32>)| (asked.0, asked.1) == (surface, 3);
        self.requests().into_iter().find(frame).unwrap().2[0]
    }

    /// Shows what `answer` was asked for: the popups that hear of it.
    fn shows(&mut self, answer: u32) -> Vec<PopupId> {
        self.hears(answer, 0, &[0]);
        let shown = |event| match event {
            PopupEvent::Shown { id } => id,
            event => panic!("{event:?}"),
        };
        self.target.take_popup_events().into_iter().map(shown).collect()
    }

    fn popup_surface(&self, popup: PopupId) -> u32 {
        self.target.state.borrow().popups[&popup].popup.wl_surface().id().protocol_id()
    }

    /// The requests since the last time: the object, the opcode and the arguments of each.
    fn requests(&mut self) -> Vec<(u32, u32, Vec<u32>)> {
        self.target.connection.flush().unwrap();
        let mut bytes = Vec::new();
        let end = self.server.read_to_end(&mut bytes).unwrap_err();
        assert_eq!(end.kind(), ErrorKind::WouldBlock);
        let word = |bytes: &[u8]| u32::from_ne_bytes(bytes.try_into().unwrap());
        let words: Vec<_> = bytes.chunks_exact(4).map(word).collect();
        let (mut at, mut requests) = (0, Vec::new());
        while at < words.len() {
            let next = at + (words[at + 1] >> 18) as usize;
            requests.push((words[at], words[at + 1] & 0xffff, words[at + 2..next].to_vec()));
            at = next;
        }
        requests
    }

    /// The serial a token for another app is asked with.
    fn asks_for_token(&mut self) -> Option<u32> {
        self.requests();
        {
            let state = self.target.state.borrow();
            let activation = state.xdg_activation.as_ref().unwrap().global();
            let id = self.id();
            let window = self.window();
            let data = XdgActivationTokenData::Obtain((id, AsyncRequestSerial::get()));
            let surface = window.window.wl_surface();
            ask_for_token(
                activation,
                &self.target.queue_handle,
                surface,
                window.last_press(),
                data,
            );
        }
        // The request for the token names the object the others are of.
        let requests = self.requests();
        let of_token = |opcode| {
            let mut asked = requests.iter().filter(|asked| asked.0 == requests[0].2[0]);
            asked.find(|asked| asked.1 == opcode)
        };
        assert_eq!(of_token(2).unwrap().2, [self.surface]);
        assert!(of_token(3).is_some(), "it is committed");
        of_token(0).map(|asked| asked.2[0])
    }

    /// The serial the compositor is asked with, or none where it is not asked.
    fn asks(&mut self, way: Way) -> Option<u32> {
        self.requests();
        let mut started = None;
        let (object, opcode, serial) = match way {
            Way::Menu => {
                self.window().show_window_menu(LogicalPosition::new(1, 1));
                (self.toplevel, 4, 1)
            },
            Way::Move => {
                self.window().drag_window().unwrap();
                (self.toplevel, 5, 1)
            },
            Way::Resize => {
                self.window().drag_resize_window(ResizeDirection::South).unwrap();
                (self.toplevel, 6, 1)
            },
            Way::Popup => {
                let popup = self.opens_popup();
                let state = self.target.state.borrow();
                (state.popups[&popup].popup.xdg_popup().id().protocol_id(), 1, 1)
            },
            Way::Drag => {
                let words = (vec!["text/plain".to_owned()], vec![b"words".to_vec()]);
                started = Some(self.window().start_drag(words.0, 1, words.1, None).0);
                (self.device, 0, 3)
            },
        };
        let request = |asked: &(u32, u32, Vec<u32>)| (asked.0, asked.1) == (object, opcode);
        let asked = self.requests().into_iter().find(request).map(|asked| asked.2[serial]);
        assert_eq!(started.unwrap_or(asked.is_some()), asked.is_some(), "what the caller hears");
        asked
    }
}

/// What each way asks with after `presses`, and what a drag does.
fn assert_asked(capabilities: u32, presses: fn(&mut Desk), asked: Option<u32>, drag: Option<u32>) {
    for way in WAYS {
        let Some(mut desk) = Desk::new(capabilities) else { return };
        presses(&mut desk);
        let expected = if way == Way::Drag { drag } else { asked };
        assert_eq!(desk.asks(way), expected, "{way:?}");
    }
}

#[test]
fn a_finger_asks_with_its_press_after_a_click() {
    let presses = |desk: &mut Desk| {
        desk.mouse_enters(5);
        desk.button(LEFT, true, 7);
        desk.button(LEFT, false, 8);
        desk.finger_down(0, 9);
        desk.finger_moves(0, 40, 5);
    };
    assert_asked(POINTER | TOUCH, presses, Some(9), Some(9));
}

#[test]
fn a_finger_asks_with_its_press_where_there_is_no_mouse() {
    assert_asked(TOUCH, |desk| desk.finger_down(0, 9), Some(9), Some(9));
}

#[test]
fn a_button_asks_with_its_press() {
    let presses = |desk: &mut Desk| {
        desk.finger_down(0, 3);
        desk.finger_up(0, 4);
        desk.mouse_enters(5);
        desk.button(LEFT, true, 7);
    };
    assert_asked(POINTER | TOUCH, presses, Some(7), Some(7));
}

#[test]
fn the_first_of_what_is_held_asks() {
    let buttons = |desk: &mut Desk| {
        desk.mouse_enters(5);
        desk.button(LEFT, true, 7);
        desk.button(RIGHT, true, 8);
    };
    assert_asked(POINTER, buttons, Some(7), Some(7));
    let fingers = |desk: &mut Desk| {
        desk.finger_down(0, 9);
        desk.finger_down(1, 10);
    };
    assert_asked(TOUCH, fingers, Some(9), Some(9));
}

#[test]
fn a_press_that_is_over_starts_no_drag() {
    let click = |desk: &mut Desk| {
        desk.mouse_enters(5);
        desk.button(LEFT, true, 7);
        desk.button(LEFT, false, 8);
    };
    assert_asked(POINTER, click, Some(8), None);
    let tap = |desk: &mut Desk| {
        desk.finger_down(0, 9);
        desk.finger_up(0, 10);
    };
    assert_asked(TOUCH, tap, Some(9), None);
    let taken = |desk: &mut Desk| {
        desk.finger_down(0, 9);
        desk.fingers_cancelled();
    };
    assert_asked(TOUCH, taken, Some(9), None);
    assert_asked(POINTER | TOUCH, |_| {}, None, None);
}

#[test]
fn one_press_starts_one_drag() {
    let Some(mut desk) = Desk::new(POINTER | TOUCH) else { return };
    desk.finger_down(0, 9);
    assert_eq!(desk.asks(Way::Drag), Some(9));
    assert_eq!(desk.asks(Way::Drag), None, "the compositor has the finger");
    desk.mouse_enters(10);
    desk.button(LEFT, true, 11);
    assert_eq!(desk.asks(Way::Drag), Some(11));
    assert_eq!(desk.asks(Way::Drag), None, "and the button");
    // It says nothing more of either but that the mouse is gone.
    desk.mouse_leaves(12);
    desk.finger_down(1, 13);
    assert_eq!(desk.asks(Way::Drag), Some(13));
}

#[test]
fn a_finger_that_opened_a_popup_starts_no_drag() {
    let Some(mut desk) = Desk::new(POINTER | TOUCH) else { return };
    desk.mouse_enters(5);
    desk.button(LEFT, true, 7);
    desk.button(LEFT, false, 8);
    desk.finger_down(0, 9);
    assert_eq!(desk.asks(Way::Popup), Some(9), "a long press");
    desk.finger_moves(0, 40, 5);
    assert_eq!(desk.asks(Way::Drag), None, "the pointer would have it, which no lift ends");
    desk.finger_down(1, 10);
    assert_eq!(desk.asks(Way::Drag), None, "the compositor still goes by the first finger");
    desk.finger_up(0, 11);
    desk.finger_up(1, 12);
    desk.finger_down(0, 13);
    assert_eq!(desk.asks(Way::Drag), Some(13));
}

#[test]
fn a_popup_asks_with_the_held_button_before_a_finger() {
    let presses = |desk: &mut Desk| {
        desk.mouse_enters(5);
        desk.button(LEFT, true, 7);
        desk.finger_down(0, 9);
    };
    for (way, asked) in [(Way::Popup, 7), (Way::Move, 9), (Way::Drag, 9)] {
        let Some(mut desk) = Desk::new(POINTER | TOUCH) else { return };
        presses(&mut desk);
        assert_eq!(desk.asks(way), Some(asked), "{way:?}");
    }
}

#[test]
fn a_popup_that_a_key_opens_asks_with_the_key() {
    let Some(mut desk) = Desk::new(POINTER | KEYBOARD | TOUCH) else { return };
    desk.keys_go_to(desk.surface, 3);
    desk.key(5);
    assert_eq!(desk.asks(Way::Move), None, "a key moves no window");
    assert_eq!(desk.asks(Way::Popup), Some(5), "nothing else was ever pressed");

    desk.finger_down(0, 7);
    assert_eq!(desk.asks(Way::Popup), Some(7));
    desk.finger_up(0, 8);
    desk.key(9);
    assert_eq!(desk.asks(Way::Move), Some(7));
    assert_eq!(desk.asks(Way::Popup), Some(9), "newer than the tap");

    let popup = desk.opens_popup();
    desk.keys_go_to(desk.popup_surface(popup), 11);
    desk.key(12);
    assert_eq!(desk.asks(Way::Popup), Some(12), "the menu a row of it opens");
}

#[test]
fn the_windows_menu_may_keep_the_release() {
    for way in WAYS {
        let Some(mut desk) = Desk::new(POINTER) else { return };
        desk.mouse_enters(5);
        desk.button(RIGHT, true, 7);
        assert_eq!(desk.asks(Way::Menu), Some(7));
        desk.button(LEFT, true, 10);
        assert_eq!(desk.asks(way), Some(10), "{way:?}");
    }
}

#[test]
fn a_popups_next_picture_waits_until_the_last_was_shown() {
    let Some(mut desk) = Desk::new(TOUCH) else { return };
    let popup = desk.opens_popup();
    let frames = desk.target.popup_frames(popup).unwrap();
    assert!(!frames.must_wait(), "the first waits for nothing");

    let answer = desk.presents(popup);
    assert_eq!(desk.shows(answer), [], "nobody waited");
    assert!(!frames.must_wait());

    let answer = desk.presents(popup);
    assert!(frames.must_wait());
    let of_new_size = desk.presents(popup);
    assert_eq!(desk.shows(answer), []);
    assert!(frames.must_wait(), "for the one of the new size");
    assert_eq!(desk.shows(of_new_size), [popup]);
    assert!(!frames.must_wait());
}

#[test]
fn a_popup_waits_for_its_own_pictures_only() {
    let Some(mut desk) = Desk::new(TOUCH) else { return };
    let (menu, submenu) = (desk.opens_popup(), desk.opens_popup());
    let (answer, of_submenu) = (desk.presents(menu), desk.presents(submenu));
    let waits = |desk: &Desk, popup| desk.target.popup_frames(popup).unwrap().must_wait();
    assert!(waits(&desk, menu) && waits(&desk, submenu));
    assert_eq!(desk.shows(of_submenu), [submenu]);
    assert!(waits(&desk, menu) && !waits(&desk, submenu));

    assert!(desk.target.destroy_popup(menu));
    assert_eq!(desk.shows(answer), [], "it is gone");
}

#[test]
fn a_popup_hears_the_wheel() {
    let Some(mut desk) = Desk::new(POINTER) else { return };
    let popup = desk.opens_popup();
    let (surface, pointer) = (desk.popup_surface(popup), desk.pointer.unwrap());
    desk.mouse(0, &[5, surface, 5 << 8, 5 << 8]);
    desk.target.take_popup_events();

    // One notch down, then two fingers on a touchpad.
    for (source, down) in [(0, 15), (1, 4)] {
        desk.hears(pointer, 6, &[source]);
        desk.mouse(4, &[0, 0, down << 8]);
    }
    let wheel = |event| match event {
        PopupEvent::PointerWheel { id, delta, phase } => (id, delta, phase),
        event => panic!("{event:?}"),
    };
    let heard: Vec<_> = desk.target.take_popup_events().into_iter().map(wheel).collect();
    let by_pixels = MouseScrollDelta::PixelDelta((0., -4.).into());
    assert_eq!(heard, [
        (popup, MouseScrollDelta::LineDelta(0., -1.), TouchPhase::Moved),
        (popup, by_pixels, TouchPhase::Started),
    ]);
    assert!(window_told(&desk).is_empty());
}

/// What the popups are told of fingers: the popup, the finger, its phase and where it is.
fn told(desk: &Desk) -> Vec<(PopupId, u64, TouchPhase, (f64, f64))> {
    let touch = |event| match event {
        PopupEvent::Touch { id, finger, phase, x, y } => (id, finger, phase, (x, y)),
        event => panic!("{event:?}"),
    };
    desk.target.take_popup_events().into_iter().map(touch).collect()
}

/// The same for the window.
fn window_told(desk: &Desk) -> Vec<(u64, TouchPhase, (f64, f64))> {
    let touch = |event| match event {
        Event::WindowEvent { event: WindowEvent::Touch(touch), .. } => {
            (touch.id, touch.phase, touch.location.into())
        },
        event => panic!("{event:?}"),
    };
    desk.target.state.borrow_mut().events_sink.drain().map(touch).collect()
}

#[test]
fn a_finger_on_a_popup_is_the_popups() {
    use TouchPhase::{Ended, Moved, Started};
    let Some(mut desk) = Desk::new(TOUCH) else { return };
    let popup = desk.opens_popup();
    let surface = desk.popup_surface(popup);

    desk.finger_down_on(surface, 2, 9);
    desk.finger_moves(2, 40, 300);
    let at = (40., 300.);
    assert_eq!(told(&desk), [(popup, 2, Started, (5., 5.)), (popup, 2, Moved, at)]);
    assert_eq!(desk.asks(Way::Popup), Some(9), "the menu a row of it opens");
    desk.finger_up(2, 10);
    assert_eq!(told(&desk), [(popup, 2, Ended, at)], "though it left the popup");
    assert!(window_told(&desk).is_empty());
}

#[test]
fn fingers_on_the_window_and_on_a_popup_end_together() {
    use TouchPhase::{Cancelled, Started};
    let Some(mut desk) = Desk::new(TOUCH) else { return };
    let (popup, at) = (desk.opens_popup(), (5., 5.));
    let surface = desk.popup_surface(popup);
    desk.finger_down(0, 7);
    desk.finger_down_on(surface, 1, 8);
    desk.fingers_cancelled();
    assert_eq!(window_told(&desk), [(0, Started, at), (0, Cancelled, at)]);
    assert_eq!(told(&desk), [(popup, 1, Started, at), (popup, 1, Cancelled, at)]);
}

#[test]
fn a_drag_takes_its_finger_from_the_app() {
    use TouchPhase::{Cancelled, Moved, Started};
    let Some(mut desk) = Desk::new(TOUCH) else { return };
    let popup = desk.opens_popup();
    let surface = desk.popup_surface(popup);
    let after_a_drag = |desk: &mut Desk| {
        assert!(desk.asks(Way::Drag).is_some());
        desk.finger_moves(0, 40, 300);
        desk.target.state.borrow_mut().let_go_of_taken_fingers();
        desk.finger_moves(0, 50, 300);
        desk.finger_up(0, 20);
    };
    let (at, moved) = ((5., 5.), (40., 300.));

    desk.finger_down(0, 7);
    after_a_drag(&mut desk);
    assert_eq!(window_told(&desk), [(0, Started, at), (0, Moved, moved), (0, Cancelled, moved)]);
    desk.finger_down_on(surface, 0, 9);
    after_a_drag(&mut desk);
    let on_popup = [(Started, at), (Moved, moved), (Cancelled, moved)];
    assert_eq!(told(&desk), on_popup.map(|(phase, at)| (popup, 0, phase, at)));

    desk.finger_down(0, 21);
    desk.target.state.borrow_mut().let_go_of_taken_fingers();
    desk.finger_up(0, 22);
    assert_eq!(window_told(&desk), [(0, Started, at), (0, TouchPhase::Ended, at)]);
}

#[test]
fn a_drag_takes_no_finger_that_came_after_it() {
    use TouchPhase::{Ended, Started};
    let Some(mut desk) = Desk::new(TOUCH) else { return };
    desk.finger_down(0, 7);
    assert!(desk.asks(Way::Drag).is_some());
    // The app drew meanwhile, and the finger that asked is gone, with a new one in its place.
    desk.finger_up(0, 8);
    desk.finger_down(0, 9);
    desk.target.state.borrow_mut().let_go_of_taken_fingers();
    desk.finger_up(0, 10);
    let at = (5., 5.);
    assert_eq!(window_told(&desk), [
        (0, Started, at),
        (0, Ended, at),
        (0, Started, at),
        (0, Ended, at)
    ]);
}

#[test]
fn a_drag_waits_for_nobody_who_does_not_read_it() {
    let Some(mut desk) = Desk::new(POINTER) else { return };
    desk.mouse_enters(5);
    desk.button(LEFT, true, 7);
    desk.requests();
    let picture = vec![7; 1 << 20];
    let mime_type = "image/png";
    let started = desk.window().start_drag(vec![mime_type.into()], 1, vec![picture.clone()], None);
    assert!(started.0);
    let device = desk.device;
    let mut requests = desk.requests().into_iter();
    let source = requests.find(|asked| (asked.0, asked.1) == (device, 0)).unwrap().2[0];

    let (read, write) = rustix::pipe::pipe().unwrap();
    let arguments = string(mime_type);
    let size = 8 + 4 * arguments.len() as u32;
    let words = [source, (size << 16) | 1].into_iter().chain(arguments);
    let bytes: Vec<_> = words.flat_map(|word| word.to_ne_bytes()).collect();
    let (fds, mut space) = ([write.as_fd()], [0; rustix::cmsg_space!(ScmRights(1))]);
    let mut control = SendAncillaryBuffer::new(&mut space);
    assert!(control.push(SendAncillaryMessage::ScmRights(&fds)));
    let bytes = [IoSlice::new(&bytes)];
    sendmsg(&desk.server, &bytes, &mut control, SendFlags::empty()).unwrap();
    drop(write);

    let (goes_on, went_on) = channel();
    let reader = std::thread::spawn(move || {
        let went_on = went_on.recv_timeout(Duration::from_secs(20)).is_ok();
        let mut data = Vec::new();
        File::from(read).read_to_end(&mut data).unwrap();
        (went_on, data)
    });
    desk.dispatches();
    goes_on.send(()).unwrap();
    let (went_on, data) = reader.join().unwrap();
    assert!(went_on, "the app stood still until it was read");
    assert!(data == picture, "{} bytes came", data.len());
}

#[test]
fn a_token_is_asked_for_with_the_last_press() {
    let Some(mut desk) = Desk::new(POINTER | KEYBOARD | TOUCH) else { return };
    assert_eq!(desk.asks_for_token(), None, "nobody pressed anything");
    desk.finger_down(0, 3);
    assert_eq!(desk.asks_for_token(), Some(3));
    desk.mouse_enters(5);
    desk.button(LEFT, true, 7);
    desk.button(LEFT, false, 8);
    assert_eq!(desk.asks_for_token(), Some(8), "though the finger is still down");
    desk.mouse_leaves(9);
    assert_eq!(desk.asks_for_token(), Some(8), "the answer took a while");
    desk.keys_go_to(desk.surface, 10);
    desk.key(11);
    assert_eq!(desk.asks_for_token(), Some(11));
    // A click on a row of a menu.
    let popup = desk.opens_popup();
    let row = desk.popup_surface(popup);
    desk.mouse(0, &[13, row, 5 << 8, 5 << 8]);
    desk.button(LEFT, true, 14);
    desk.button(LEFT, false, 15);
    desk.mouse(1, &[16, row]);
    assert_eq!(desk.asks_for_token(), Some(15));
}

#[test]
fn a_drag_of_the_mouse_leaves_a_finger_alone() {
    let Some(mut desk) = Desk::new(POINTER | TOUCH) else { return };
    desk.finger_down(0, 3);
    desk.mouse_enters(5);
    desk.button(LEFT, true, 7);
    assert_eq!(desk.asks(Way::Drag), Some(7));
    desk.target.state.borrow_mut().let_go_of_taken_fingers();
    let is_cancelled = |event| {
        matches!(event, Event::WindowEvent { event: WindowEvent::Touch(touch), .. }
            if touch.phase == TouchPhase::Cancelled)
    };
    assert!(!desk.target.state.borrow_mut().events_sink.drain().any(is_cancelled));
}

#[test]
fn a_popup_waits_for_no_picture_that_failed() {
    let Some(mut desk) = Desk::new(TOUCH) else { return };
    let popup = desk.opens_popup();
    let frames = desk.target.popup_frames(popup).unwrap();
    let first = desk.presents(popup);
    let second = desk.presents(popup);
    frames.present_failed();
    assert!(frames.must_wait(), "the first is still to be shown");
    assert_eq!(desk.shows(first), [popup]);
    assert!(!frames.must_wait());

    // The callback of the one that failed comes with the next that is presented.
    let third = desk.presents(popup);
    assert!(frames.must_wait());
    assert_eq!(desk.shows(second), [popup]);
    assert_eq!(desk.shows(third), []);
    assert!(!frames.must_wait());
}

#[test]
fn a_finger_that_outlives_its_popup_is_let_go_of() {
    let Some(mut desk) = Desk::new(TOUCH) else { return };
    let popup = desk.opens_popup();
    let surface = desk.popup_surface(popup);
    desk.finger_down_on(surface, 0, 7);
    assert!(desk.target.destroy_popup(popup));
    desk.finger_up(0, 8);
    assert_eq!(desk.asks(Way::Drag), None);
}

/// What was asked of the object that tells of presses elsewhere.
fn asked_away(desk: &mut Desk, away: u32) -> Vec<(u32, Vec<u32>)> {
    let requests = desk.requests().into_iter();
    requests.filter(|asked| asked.0 == away).map(|asked| (asked.1, asked.2)).collect()
}

/// How often the window heard of a press elsewhere, and whether it lost the keyboard.
fn heard_away(desk: &Desk) -> (usize, bool) {
    let (mut presses, mut left) = (0, false);
    for event in desk.target.state.borrow_mut().events_sink.drain() {
        match event {
            Event::WindowEvent { event: WindowEvent::PressedAway, .. } => presses += 1,
            Event::WindowEvent { event: WindowEvent::Focused(false), .. } => left = true,
            _ => {},
        }
    }
    (presses, left)
}

/// A menu inside a window stayed open for a press on its title bar or on the desktop: the app
/// heard nothing of either.
#[test]
fn a_window_with_the_keyboard_hears_of_each_press_elsewhere() {
    let Some(mut desk) = Desk::new(POINTER | KEYBOARD) else { return };
    let away = desk.away();
    assert_eq!(asked_away(&mut desk, away), [(IGNORE_LAYER_CLICKS, vec![])]);

    desk.keys_go_to(desk.surface, 1);
    assert_eq!(asked_away(&mut desk, away), [(ARM, vec![])]);
    assert_eq!(heard_away(&desk), (0, false));
    for _ in 0..2 {
        desk.hears(away, 0, &[]);
        assert_eq!(heard_away(&desk), (1, false), "it keeps the keyboard");
        assert_eq!(asked_away(&mut desk, away), [(ARM, vec![])], "and hears of the next");
    }

    // The press was on another window, which has the keyboard now.
    let keyboard = desk.keyboard.unwrap();
    desk.hears(away, 0, &[]);
    desk.hears(keyboard, 2, &[2, desk.surface]);
    assert_eq!(heard_away(&desk), (1, true));
    assert_eq!(asked_away(&mut desk, away), [(ARM, vec![])]);
}

#[test]
fn a_press_on_a_popup_is_one_in_its_window() {
    let Some(mut desk) = Desk::new(POINTER) else { return };
    let away = desk.away();
    desk.requests();
    let popup = desk.opens_popup();
    let surface = desk.popup_surface(popup);
    assert_eq!(asked_away(&mut desk, away), [(ADD_TO_GROUP, vec![surface])]);
    assert!(desk.target.destroy_popup(popup));
    let requests = desk.requests();
    let at = |what| requests.iter().position(|asked| (asked.0, asked.1) == what);
    let (left, gone) = (at((away, REMOVE_FROM_GROUP)), at((surface, 0)));
    assert!(left.is_some() && left < gone, "{requests:?}");
}

/// The keyboard went to a window that opened by itself, or by a key: no press closed the menu, and
/// the next one, on this window's own title bar, comes before the keyboard is back.
#[test]
fn a_window_the_keyboard_left_without_a_press_hears_of_the_next_one() {
    let Some(mut desk) = Desk::new(POINTER | KEYBOARD) else { return };
    let away = desk.away();
    let keyboard = desk.keyboard.unwrap();
    desk.keys_go_to(desk.surface, 1);
    desk.hears(keyboard, 2, &[2, desk.surface]);
    let asked = asked_away(&mut desk, away);
    assert_eq!(asked.last(), Some(&(ARM, vec![])), "it still listens: {asked:?}");
    assert_eq!(heard_away(&desk), (0, true));
    desk.hears(away, 0, &[]);
    assert_eq!(heard_away(&desk).0, 1);
    assert_eq!(asked_away(&mut desk, away), [], "one press, not each one");
}
