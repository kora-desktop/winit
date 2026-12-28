The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/).

The sections should follow the order `Added`, `Changed`, `Deprecated`,
`Removed`, and `Fixed`.

Platform specific changed should be added to the end of the section and grouped
by platform name. Common API additions should have `, implemented` at the end
for platforms where the API was initially implemented. See the following example
on how to add them:

```md
### Added

- Add `Window::turbo()`, implemented on X11, Wayland, and Web.
- On X11, add `Window::some_rare_api`.
- On X11, add `Window::even_more_rare_api`.
- On Wayland, add `Window::common_api`.
- On Windows, add `Window::some_rare_api`.
```

When the change requires non-trivial amount of work for users to comply
with it, the migration guide should be added below the entry, like:

```md
- Deprecate `Window` creation outside of `EventLoop::run`

  This was done to simply migration in the future. Consider the
  following code:

  // Code snippet.

  To migrate it we should do X, Y, and then Z, for example:

  // Code snippet.

```

The migration guide could reference other migration examples in the current
changelog entry.

## Unreleased

### Added

- On Android 11 and later, the window asks for the display's fastest refresh rate while a finger
  is down and for five seconds after. Add `platform::android::set_fast_while_touched` to turn that
  off.
- On Android, add `WindowExtAndroid::frame_time()`, the vsync the current redraw follows, so what
  moves advances evenly although redraws begin up to a few milliseconds after their vsync.
- On Android, add `platform::android::set_touch_resampling`, which places a moving finger where it
  was 5 ms before each frame's vsync, so what follows it moves evenly. Off by default.
  `platform::android::touch_time()` tells the time each place stands for, to read speeds from.
- On Android, add `platform::android::leave_keyboard_hidden`, for a tap that was not for the field
  that keeps the focus: a soft keyboard the user had hidden no longer comes back with it.
- Add `Window::set_ime_takes_files`. On iOS the edit menu then offers Paste for pictures and files,
  which arrive as `WindowEvent::DroppedFile`.
- Add `Window::set_ime_history`, which tells whether the focused field can undo and redo. On iOS a
  shake, the three-finger gestures and Cmd+Z then arrive as `NamedKey::Undo` and `NamedKey::Redo`.
- On iOS and Android, `Window::theme()` and `ActiveEventLoop::system_theme()` tell the phone's light
  or dark mode, and `WindowEvent::ThemeChanged` each change of it. On iOS 16 and earlier a change
  is told when the app comes back to the front.
- Add `ImeTextLayout::tint`, the colour of the caret, the handles and the selection. UIKit draws all
  three on iOS while the field tells its layout, so the app must draw none of them.
- On iOS, add `WindowExtIOS::frame_time()`, when the frame of the current redraw reaches the screen.
- On Wayland, send `WindowEvent::Occluded` when the compositor suspends or resumes the window.
- On Wayland, add `WindowExtWayland::kora_identity()` and `WindowEvent::IdentityChanged`
  for compositor-authenticated Kora window identifiers and process workspaces.
- On Wayland, add `WindowExtWayland::set_app_commands()`, `request_app_palette()` and
  `WindowEvent::AppCommand`, so a window publishes its commands and recent items to
  Kora's Halo (`kora_app_commands_v1`) and runs the ones picked there.
- On Wayland, add `AppCommand::quick_setting`, which shows a stateful command as a
  toggle on the window's Halo (`kora_app_commands_v1` version 2).
- On Wayland, add `WindowEvent::PressedAway`, a press on the title bar, the desktop or another
  window, so that menus drawn inside the window close as popups do.
- On Wayland, add `WindowExtWayland::set_ime_surrounding_text()`, which tells input
  methods the text around the caret (`set_surrounding_text`), never for a password field.
- On Wayland, add `PopupSettings::blur_style`, which sets a popup blur's radius, saturation,
  frosted tint and border (`org_kde_kwin_blur` versions 2 and 3).
- On Wayland, add `ActiveEventLoopExtWayland::popup_frames` and `PopupEvent::Shown`, which say when
  the compositor showed a popup's last picture: presenting before that waits for it, for good when
  nothing shows the popup any more.
- On Wayland, tell of a finger that began a drag as cancelled: it never ended for the app, and went
  on moving for it.
- On Wayland, add `PopupFrames::present_failed`, for a picture announced and never presented.
- On Wayland, add `PopupEvent::PointerWheel`: a popup heard nothing of the mouse wheel before.
- On Wayland, add `PopupEvent::Touch`, a finger on a popup: only a mouse reached one before.
- On iOS, attach new windows to the connected scene, so an app that adopts the UIScene
  lifecycle (which iOS 27 requires) shows its window.

### Fixed

- On Android, a soft keyboard the user put away stays away when they leave the app and come back.
- On Android, a tap in a focused text field brings the soft keyboard back after Back, a gesture
  or another app hid it.
- On iOS, close the edit menu when the field's text moves or the user types, and open it when a
  hold ends at the caret and on a tap on the caret, as in UIKit's own fields.
- On iOS, a password field offers neither Copy nor Cut.
- On macOS, fix crash on macOS 26 by using objc2's `relax-sign-encoding` feature.
- On Wayland, keep one drag-and-drop data device and one text input per seat when a
  mouse or keyboard is unplugged and plugged back in, and cancel the touches still down
  when the touchscreen goes away.
- On Wayland, a drop always gives its own data: after a drag inside one of the app's windows, the
  next drop from another app gave the data of the first.
- On Wayland, dropped data is read without holding up the event loop, and given up when its source
  takes too long. Every request is answered with `DndWindowEvent::DataReceived`, empty when no data
  came, before another drag comes over the window.
- On Wayland, finishing a drop no longer finishes another drag that came over the window since, a
  late answer to a drag no longer changes the action of its drop, and each drag's offer is destroyed
  once it left or was finished.
- On Wayland, a drag started without an icon no longer shows a solid white square: it
  has no icon, as `wl_data_device.start_drag` allows.
- On Wayland, `WindowExtWayland::start_drag` works for a finger too, also without a mouse, and returns
  `false` when no button or finger is held on the window: a compositor refuses such a drag without a
  word, and the app waited for its end. A finger that opened a popup that grabs starts none either.
- On Wayland, a token of `WindowExtStartupNotify::request_activation_token` names the press it came
  from, so the compositor lets an app opened with it come to the front from another desktop.
- On Wayland, the app no longer stands still while a program that it drags to does not read what is
  dragged.
- On Wayland, a drop that the window refuses, or leaves as it is for ten seconds, is given back, so
  its source no longer waits for its end.
- On Wayland, a finger put down right after a drag was asked for is not cancelled with the drag's.
- On Wayland, what the Wayland library reports goes to the log. It was printed to stderr, and the app
  crashed where nobody reads that any more, as at the end of a session.
- On Wayland, a finger moves and resizes a window that a mouse was used on before, and opens its menu
  and a popup that grabs, also without a mouse. Each asks with the press that is held, and with the
  last one when none is.
- On iOS, update the safe area when the screen turns, in an app that adopts the UIScene lifecycle.
- On Wayland, a scroll of a pointing stick is `TouchPhase::Moved` throughout, as a wheel's is, and
  a touchpad's that follows a wheel's begins with `TouchPhase::Started`.
- On Wayland, a touchpad's scroll begins with `TouchPhase::Started` after the pointer left in the
  middle of one, whose end went to another surface.
