#![allow(clippy::unnecessary_cast)]
use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyClass, AnyObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{
    class, declare_class, msg_send, msg_send_id, mutability, sel, ClassType, DeclaredClass,
};
use objc2_foundation::{
    CGFloat, CGPoint, CGRect, CGSize, MainThreadMarker, NSArray, NSNotification,
    NSNotificationCenter, NSObject, NSRange, NSSet, NSString, NSUndoManager, NSValue,
};
use objc2_ui_kit::{
    NSValueUIGeometryExtensions, UIColor, UICoordinateSpace, UIEvent, UIForceTouchCapability,
    UIGestureRecognizer, UIGestureRecognizerDelegate, UIGestureRecognizerState, UIKeyInput,
    UIKeyboardFrameEndUserInfoKey, UIKeyboardType, UIKeyboardWillChangeFrameNotification,
    UIKeyboardWillHideNotification, UIKeyboardWillShowNotification, UIPanGestureRecognizer,
    UIPasteboard, UIPinchGestureRecognizer, UIResponder, UIRotationGestureRecognizer,
    UITapGestureRecognizer, UITextAutocapitalizationType, UITextAutocorrectionType, UITextInput,
    UITextInputTraits, UITextInteraction, UITextInteractionDelegate, UITextInteractionMode,
    UITextPosition, UITextRange, UITextSelectionRect, UITextSpellCheckingType, UITouch,
    UITouchPhase, UITouchType, UITraitEnvironment, UIView,
};

use super::app_state::{self, EventWrapper};
use super::notification_center::{create_observer, Observers};
use super::text_input::{MarkedText, TextPosition, TextRange, TextSelectionRect};
use super::text_layout::{self, TextLayout};
use super::undo::History;
use super::vsync_policy::phase_holds;
use super::window::WinitUIWindow;
use super::{paste, signpost};
use crate::dpi::PhysicalPosition;
use crate::event::{ElementState, Event, Force, Ime, KeyEvent, Touch, TouchPhase, WindowEvent};
use crate::keyboard::{Key, KeyCode, KeyLocation, NamedKey, NativeKeyCode, PhysicalKey};
use crate::platform_impl::ime_text::{Document, Field, ImeEdit, ImeText};
use crate::platform_impl::platform::DEVICE_ID;
use crate::platform_impl::KeyEventExtra;
use crate::window::{ImePurpose, WindowAttributes, WindowId as RootWindowId};

pub struct WinitViewState {
    pinch_gesture_recognizer: RefCell<Option<Retained<UIPinchGestureRecognizer>>>,
    doubletap_gesture_recognizer: RefCell<Option<Retained<UITapGestureRecognizer>>>,
    rotation_gesture_recognizer: RefCell<Option<Retained<UIRotationGestureRecognizer>>>,
    pan_gesture_recognizer: RefCell<Option<Retained<UIPanGestureRecognizer>>>,

    // for iOS delta references the start of the Gesture
    rotation_last_delta: Cell<CGFloat>,
    pinch_last_delta: Cell<CGFloat>,
    pan_last_delta: Cell<CGPoint>,

    marked_text: RefCell<MarkedText>,
    /// The app's text around the cursor, which the keyboard reads and edits.
    field: RefCell<ImeText>,
    ime_cursor_area: Cell<CGRect>,
    /// Set while the input delegate hears of a change the app made.
    announcing: Cell<bool>,
    input_delegate: RefCell<Option<Retained<AnyObject>>>,
    tokenizer: RefCell<Option<Retained<AnyObject>>>,
    /// The app's turn in which the keyboard last edited the text.
    edited: Cell<u64>,
    /// Where the app draws the field's text, while UIKit's selection works on it.
    text_layout: RefCell<Option<TextLayout>>,
    tint: Cell<Option<[f32; 4]>>,
    text_interaction: RefCell<Option<Retained<UITextInteraction>>>,
    /// When and where the only finger on the view came down, until it lifts.
    touched_at: Cell<Option<(Instant, CGPoint)>>,
    /// When the finger that is down focused the field by holding it.
    held_to_focus: Cell<Option<Instant>>,
    /// Whether the edit menu opens as soon as the field rests.
    menu_due: Cell<bool>,
    /// When the edit menu opened after a hold, until the next touch or letter.
    menu_opened: Cell<Option<Instant>>,
    /// The edit menu after a hold: UIKit's own shows none that it did not open itself.
    hold_menu: RefCell<Option<Retained<AnyObject>>>,
    hold_menu_up: Cell<bool>,
    /// Whether the last touch to come down closed `hold_menu`.
    closing_touch: Cell<bool>,

    history: RefCell<Option<Retained<History>>>,
    /// Whether the app's focused field takes pasted pictures and files.
    takes_files: Cell<bool>,

    // The soft keyboard's frame in screen space while it is shown.
    keyboard_frame: Cell<Option<CGRect>>,
    keyboard_observers: RefCell<Option<Observers>>,
    /// What the field takes, which picks the keyboard.
    ime_purpose: Cell<ImePurpose>,
}

/// Logs what the keyboard asks of the text input, to see how it edits the text.
macro_rules! trace_input {
    ($($arg:tt)*) => {
        tracing::debug!(target: "winit::ios::text_input", $($arg)*)
    };
}

declare_class!(
    pub(crate) struct WinitView;

    unsafe impl ClassType for WinitView {
        #[inherits(UIResponder, NSObject)]
        type Super = UIView;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "WinitUIView";
    }

    impl DeclaredClass for WinitView {
        type Ivars = WinitViewState;
    }

    unsafe impl WinitView {
        #[method(drawRect:)]
        fn draw_rect(&self, rect: CGRect) {
            let mtm = MainThreadMarker::new().unwrap();
            let window = self.window().unwrap();
            app_state::handle_nonuser_event(
                mtm,
                EventWrapper::StaticEvent(Event::WindowEvent {
                    window_id: RootWindowId(window.id()),
                    event: WindowEvent::RedrawRequested,
                }),
            );
            let _: () = unsafe { msg_send![super(self), drawRect: rect] };
        }

        #[method(layoutSubviews)]
        fn layout_subviews(&self) {
            let mtm = MainThreadMarker::new().unwrap();
            let _: () = unsafe { msg_send![super(self), layoutSubviews] };

            let window = self.window().unwrap();
            let window_bounds = window.bounds();
            let screen = window.screen();
            let screen_space = screen.coordinateSpace();
            let screen_frame = self.convertRect_toCoordinateSpace(window_bounds, &screen_space);
            let scale_factor = screen.scale();
            let size = crate::dpi::LogicalSize {
                width: screen_frame.size.width as f64,
                height: screen_frame.size.height as f64,
            }
            .to_physical(scale_factor as f64);

            // If the app is started in landscape, the view frame and window bounds can be mismatched.
            // The view frame will be in portrait and the window bounds in landscape. So apply the
            // window bounds to the view frame to make it consistent.
            let view_frame = self.frame();
            if view_frame != window_bounds {
                self.setFrame(window_bounds);
            }

            app_state::handle_nonuser_event(
                mtm,
                EventWrapper::StaticEvent(Event::WindowEvent {
                    window_id: RootWindowId(window.id()),
                    event: WindowEvent::Resized(size),
                }),
            );
        }

        #[method(safeAreaInsetsDidChange)]
        fn safe_area_insets_did_change(&self) {
            let _: () = unsafe { msg_send![super(self), safeAreaInsetsDidChange] };
            // `layoutSubviews` then reports `Resized`, after which `Window::safe_area` is current.
            // SAFETY: plain UIView call on the main thread, with no arguments.
            unsafe { self.setNeedsLayout() };
        }

        #[method(setContentScaleFactor:)]
        fn set_content_scale_factor(&self, untrusted_scale_factor: CGFloat) {
            let mtm = MainThreadMarker::new().unwrap();
            let _: () =
                unsafe { msg_send![super(self), setContentScaleFactor: untrusted_scale_factor] };

            // `window` is null when `setContentScaleFactor` is invoked prior to `[UIWindow
            // makeKeyAndVisible]` at window creation time (either manually or internally by
            // UIKit when the `UIView` is first created), in which case we send no events here
            let window = match self.window() {
                Some(window) => window,
                None => return,
            };
            // `setContentScaleFactor` may be called with a value of 0, which means "reset the
            // content scale factor to a device-specific default value", so we can't use the
            // parameter here. We can query the actual factor using the getter
            let scale_factor = self.contentScaleFactor();
            assert!(
                !scale_factor.is_nan()
                    && scale_factor.is_finite()
                    && scale_factor.is_sign_positive()
                    && scale_factor > 0.0,
                "invalid scale_factor set on UIView",
            );
            let scale_factor = scale_factor as f64;
            let bounds = self.bounds();
            let screen = window.screen();
            let screen_space = screen.coordinateSpace();
            let screen_frame = self.convertRect_toCoordinateSpace(bounds, &screen_space);
            let size = crate::dpi::LogicalSize {
                width: screen_frame.size.width as f64,
                height: screen_frame.size.height as f64,
            };
            let window_id = RootWindowId(window.id());
            app_state::handle_nonuser_events(
                mtm,
                std::iter::once(EventWrapper::ScaleFactorChanged(
                    app_state::ScaleFactorChanged {
                        window,
                        scale_factor,
                        suggested_size: size.to_physical(scale_factor),
                    },
                ))
                .chain(std::iter::once(EventWrapper::StaticEvent(
                    Event::WindowEvent {
                        window_id,
                        event: WindowEvent::Resized(size.to_physical(scale_factor)),
                    },
                ))),
            );
        }

        #[method(touchesBegan:withEvent:)]
        fn touches_began(&self, touches: &NSSet<UITouch>, _event: Option<&UIEvent>) {
            self.cancel_edit_menu();
            self.ivars().held_to_focus.set(None);
            self.ivars().closing_touch.set(self.ivars().hold_menu_up.take());
            let only = touches.iter().next().filter(|_| touches.count() == 1);
            self.ivars()
                .touched_at
                .set(only.map(|touch| (Instant::now(), touch.locationInView(Some(self)))));
            self.handle_touches(touches)
        }

        #[method(touchesMoved:withEvent:)]
        fn touches_moved(&self, touches: &NSSet<UITouch>, _event: Option<&UIEvent>) {
            self.handle_touches(touches)
        }

        #[method(touchesEnded:withEvent:)]
        fn touches_ended(&self, touches: &NSSet<UITouch>, _event: Option<&UIEvent>) {
            self.ivars().touched_at.set(None);
            if let Some(focused_at) = self.ivars().held_to_focus.take() {
                let wait = KEYBOARD_STARTS.saturating_sub(focused_at.elapsed()).as_secs_f64();
                self.open_edit_menu_after(wait.max(FIELD_RESTS));
            }
            self.handle_touches(touches)
        }

        #[method(touchesCancelled:withEvent:)]
        fn touches_cancelled(&self, touches: &NSSet<UITouch>, _event: Option<&UIEvent>) {
            self.ivars().held_to_focus.set(None);
            self.handle_touches(touches)
        }

        #[method(pinchGesture:)]
        fn pinch_gesture(&self, recognizer: &UIPinchGestureRecognizer) {
            let window = self.window().unwrap();

            let (phase, delta) = match recognizer.state() {
                UIGestureRecognizerState::Began => {
                    self.ivars().pinch_last_delta.set(recognizer.scale());
                    (TouchPhase::Started, 0.0)
                }
                UIGestureRecognizerState::Changed => {
                    let last_scale: f64 = self.ivars().pinch_last_delta.replace(recognizer.scale());
                    (TouchPhase::Moved, recognizer.scale() - last_scale)
                }
                UIGestureRecognizerState::Ended => {
                    let last_scale: f64 = self.ivars().pinch_last_delta.replace(0.0);
                    (TouchPhase::Moved, recognizer.scale() - last_scale)
                }
                UIGestureRecognizerState::Cancelled | UIGestureRecognizerState::Failed => {
                    self.ivars().rotation_last_delta.set(0.0);
                    // Pass -delta so that action is reversed
                    (TouchPhase::Cancelled, -recognizer.scale())
                }
                state => panic!("unexpected recognizer state: {state:?}"),
            };

            let gesture_event = EventWrapper::StaticEvent(Event::WindowEvent {
                window_id: RootWindowId(window.id()),
                event: WindowEvent::PinchGesture {
                    device_id: DEVICE_ID,
                    delta: delta as f64,
                    phase,
                },
            });

            let mtm = MainThreadMarker::new().unwrap();
            app_state::handle_nonuser_event(mtm, gesture_event);
        }

        #[method(doubleTapGesture:)]
        fn double_tap_gesture(&self, recognizer: &UITapGestureRecognizer) {
            let window = self.window().unwrap();

            if recognizer.state() == UIGestureRecognizerState::Ended {
                let gesture_event = EventWrapper::StaticEvent(Event::WindowEvent {
                    window_id: RootWindowId(window.id()),
                    event: WindowEvent::DoubleTapGesture {
                        device_id: DEVICE_ID,
                    },
                });

                let mtm = MainThreadMarker::new().unwrap();
                app_state::handle_nonuser_event(mtm, gesture_event);
            }
        }

        #[method(rotationGesture:)]
        fn rotation_gesture(&self, recognizer: &UIRotationGestureRecognizer) {
            let window = self.window().unwrap();

            let (phase, delta) = match recognizer.state() {
                UIGestureRecognizerState::Began => {
                    self.ivars().rotation_last_delta.set(0.0);

                    (TouchPhase::Started, 0.0)
                }
                UIGestureRecognizerState::Changed => {
                    let last_rotation = self.ivars().rotation_last_delta.replace(recognizer.rotation());

                    (TouchPhase::Moved, recognizer.rotation() - last_rotation)
                }
                UIGestureRecognizerState::Ended => {
                    let last_rotation = self.ivars().rotation_last_delta.replace(0.0);

                    (TouchPhase::Ended, recognizer.rotation() - last_rotation)
                }
                UIGestureRecognizerState::Cancelled | UIGestureRecognizerState::Failed => {
                    self.ivars().rotation_last_delta.set(0.0);

                    // Pass -delta so that action is reversed
                    (TouchPhase::Cancelled, -recognizer.rotation())
                }
                state => panic!("unexpected recognizer state: {state:?}"),
            };

            // Make delta negative to match macos, convert to degrees
            let gesture_event = EventWrapper::StaticEvent(Event::WindowEvent {
                window_id: RootWindowId(window.id()),
                event: WindowEvent::RotationGesture {
                    device_id: DEVICE_ID,
                    delta: -delta.to_degrees() as _,
                    phase,
                },
            });

            let mtm = MainThreadMarker::new().unwrap();
            app_state::handle_nonuser_event(mtm, gesture_event);
        }

        #[method(panGesture:)]
        fn pan_gesture(&self, recognizer: &UIPanGestureRecognizer) {
            let window = self.window().unwrap();

            let translation = recognizer.translationInView(Some(self));

            let (phase, dx, dy) = match recognizer.state() {
                UIGestureRecognizerState::Began => {
                    self.ivars().pan_last_delta.set(translation);

                    (TouchPhase::Started, 0.0, 0.0)
                }
                UIGestureRecognizerState::Changed => {
                    let last_pan: CGPoint = self.ivars().pan_last_delta.replace(translation);

                    let dx = translation.x - last_pan.x;
                    let dy = translation.y - last_pan.y;

                    (TouchPhase::Moved, dx, dy)
                }
                UIGestureRecognizerState::Ended => {
                    let last_pan: CGPoint = self.ivars().pan_last_delta.replace(CGPoint{x:0.0, y:0.0});

                    let dx = translation.x - last_pan.x;
                    let dy = translation.y - last_pan.y;

                    (TouchPhase::Ended, dx, dy)
                }
                UIGestureRecognizerState::Cancelled | UIGestureRecognizerState::Failed => {
                    let last_pan: CGPoint = self.ivars().pan_last_delta.replace(CGPoint{x:0.0, y:0.0});

                    // Pass -delta so that action is reversed
                    (TouchPhase::Cancelled, -last_pan.x, -last_pan.y)
                }
                state => panic!("unexpected recognizer state: {state:?}"),
            };


            let gesture_event = EventWrapper::StaticEvent(Event::WindowEvent {
                window_id: RootWindowId(window.id()),
                event: WindowEvent::PanGesture {
                    device_id: DEVICE_ID,
                    delta: PhysicalPosition::new(dx as _, dy as _),
                    phase,
                },
            });

            let mtm = MainThreadMarker::new().unwrap();
            app_state::handle_nonuser_event(mtm, gesture_event);
        }

        #[method(canBecomeFirstResponder)]
        fn can_become_first_responder(&self) -> bool {
            true
        }

        #[method_id(undoManager)]
        fn undo_manager(&self) -> Option<Retained<NSUndoManager>> {
            match &*self.ivars().history.borrow() {
                Some(history) => Some(Retained::into_super(history.clone())),
                None => unsafe { msg_send_id![super(self), undoManager] },
            }
        }

        // A hardware keyboard's Cmd+Z and Cmd+Shift+Z.
        #[method(undo:)]
        fn undo(&self, _sender: Option<&AnyObject>) {
            trace_input!("undo");
            if let Some(history) = self.history() {
                unsafe { history.undo() };
            }
        }

        #[method(redo:)]
        fn redo(&self, _sender: Option<&AnyObject>) {
            trace_input!("redo");
            if let Some(history) = self.history() {
                unsafe { history.redo() };
            }
        }

        // The edit menu's actions, which UIKit shows for the selection while its text
        // interaction is on.
        #[method(canPerformAction:withSender:)]
        fn can_perform_action(&self, action: Sel, sender: Option<&AnyObject>) -> bool {
            let editing = self.ivars().text_interaction.borrow().is_some();
            let field = self.ivars().field.borrow().field().clone();
            let selected = field.cursor != field.anchor;
            let all = field.cursor.min(field.anchor) == 0
                && field.cursor.max(field.anchor) == field.text.len();
            let secret = self.is_secret();
            if action == sel!(cut:) || action == sel!(copy:) {
                editing && selected && !secret
            } else if action == sel!(undo:) {
                self.history().is_some_and(|history| unsafe { history.canUndo() })
            } else if action == sel!(redo:) {
                self.history().is_some_and(|history| unsafe { history.canRedo() })
            } else if action == sel!(paste:) {
                let files = self.ivars().takes_files.get() && paste::has_files();
                editing && (files || unsafe { UIPasteboard::generalPasteboard().hasStrings() })
            } else if action == sel!(selectAll:) {
                editing && !field.text.is_empty() && !all
            } else if action == sel!(select:) {
                editing && !field.text.is_empty() && !selected
            } else {
                unsafe { msg_send![super(self), canPerformAction: action, withSender: sender] }
            }
        }

        #[method(copy:)]
        fn copy(&self, _sender: Option<&AnyObject>) {
            trace_input!("copy");
            self.copy_selection();
        }

        #[method(cut:)]
        fn cut(&self, _sender: Option<&AnyObject>) {
            trace_input!("cut");
            if self.copy_selection() {
                self.commit_announced(String::new());
            }
        }

        // Reading the pasteboard for the edit menu's Paste needs no permission from the user.
        #[method(paste:)]
        fn paste(&self, _sender: Option<&AnyObject>) {
            if self.ivars().takes_files.get() && paste::has_files() {
                trace_input!("paste files");
                return paste::drop_files(&self.retain());
            }
            let text = unsafe { UIPasteboard::generalPasteboard().string() };
            trace_input!("paste {:?}", text.as_ref().map(|text| text.len()));
            if let Some(text) = text {
                self.commit_announced(text.to_string());
            }
        }

        #[method(winitPasted:)]
        fn pasted(&self, path: &NSString) {
            let Some(window) = self.window() else { return };
            let event = EventWrapper::StaticEvent(Event::WindowEvent {
                window_id: RootWindowId(window.id()),
                event: WindowEvent::DroppedFile(path.to_string().into()),
            });
            app_state::handle_nonuser_event(MainThreadMarker::from(self), event);
        }

        #[method(selectAll:)]
        fn select_all(&self, _sender: Option<&AnyObject>) {
            trace_input!("selectAll");
            let len = self.ivars().field.borrow().field().text.len();
            self.select_announced(len, 0);
        }

        // `hold_menu` asks its delegate, this view.
        #[method(editMenuInteraction:willDismissMenuForConfiguration:animator:)]
        fn hold_menu_will_close(&self, _menu: &AnyObject, _configuration: &AnyObject, _animator: &AnyObject) {
            trace_input!("the edit menu closes");
            self.ivars().hold_menu_up.set(false);
        }

        #[method(winitOpenEditMenu)]
        fn open_due_edit_menu(&self) {
            if self.ivars().menu_due.take() {
                self.open_edit_menu();
            }
        }

        // Selects the word at the caret.
        #[method(select:)]
        fn select(&self, _sender: Option<&AnyObject>) {
            trace_input!("select");
            let Some(range) = self.word_at_caret() else { return };
            let document = self.document();
            let (start, end) = TextRange::offsets(&range);
            let (start, end) = (document.field_byte(start as usize), document.field_byte(end as usize));
            self.select_announced(end, start);
        }
    }

    unsafe impl NSObjectProtocol for WinitView {}

    unsafe impl UIGestureRecognizerDelegate for WinitView {
        #[method(gestureRecognizer:shouldRecognizeSimultaneouslyWithGestureRecognizer:)]
        fn should_recognize_simultaneously(&self, _gesture_recognizer: &UIGestureRecognizer, _other_gesture_recognizer: &UIGestureRecognizer) -> bool {
            true
        }
    }

    unsafe impl UITextInputTraits for WinitView {
        // Without these UIKit offers corrections in the bar but never applies one on space.
        #[method(autocorrectionType)]
        fn autocorrection_type(&self) -> UITextAutocorrectionType {
            if self.ivars().ime_purpose.get() == ImePurpose::Normal {
                UITextAutocorrectionType::Yes
            } else {
                UITextAutocorrectionType::No
            }
        }

        #[method(spellCheckingType)]
        fn spell_checking_type(&self) -> UITextSpellCheckingType {
            if self.ivars().ime_purpose.get() == ImePurpose::Normal {
                UITextSpellCheckingType::Yes
            } else {
                UITextSpellCheckingType::No
            }
        }

        #[method(autocapitalizationType)]
        fn autocapitalization_type(&self) -> UITextAutocapitalizationType {
            if self.ivars().ime_purpose.get() == ImePurpose::Normal {
                UITextAutocapitalizationType::Sentences
            } else {
                UITextAutocapitalizationType::None
            }
        }

        #[method(keyboardType)]
        fn keyboard_type(&self) -> UIKeyboardType {
            match self.ivars().ime_purpose.get() {
                ImePurpose::Email => UIKeyboardType::EmailAddress,
                ImePurpose::Url => UIKeyboardType::URL,
                // The decimal pad has no minus sign.
                ImePurpose::Number => UIKeyboardType::NumbersAndPunctuation,
                ImePurpose::Digits => UIKeyboardType::NumberPad,
                ImePurpose::Phone => UIKeyboardType::PhonePad,
                ImePurpose::Terminal => UIKeyboardType::ASCIICapable,
                _ => UIKeyboardType::Default,
            }
        }

        #[method(isSecureTextEntry)]
        fn is_secure_text_entry(&self) -> bool {
            self.is_secret()
        }
    }

    unsafe impl UIKeyInput for WinitView {
        #[method(hasText)]
        fn has_text(&self) -> bool {
            true
        }

        #[method(insertText:)]
        fn insert_text(&self, text: &NSString) {
            trace_input!("insertText {:?}", text.to_string());
            if self.ivars().marked_text.borrow().text.is_empty() {
                let field = self.ivars().field.borrow().field().clone();
                let (low, high) = (field.cursor.min(field.anchor), field.cursor.max(field.anchor));
                // The app applies the keys to its field; the edits only keep ours in step.
                drop(self.ivars().field.borrow_mut().replace(low, high, &text.to_string()));
                self.handle_insert_text(text)
            } else {
                self.commit(text.to_string())
            }
        }

        #[method(deleteBackward)]
        fn delete_backward(&self) {
            trace_input!("deleteBackward");
            {
                let mut ime = self.ivars().field.borrow_mut();
                let field = ime.field().clone();
                let (low, high) = (field.cursor.min(field.anchor), field.cursor.max(field.anchor));
                let start = match low == high {
                    true => field.text[..low].char_indices().next_back().map_or(0, |(i, _)| i),
                    false => low,
                };
                drop(ime.replace(start, high, ""));
            }
            self.handle_delete_backward()
        }
    }

    // Positions count UTF-16 units into the document: the app's text around the cursor, with
    // the marked text in place of its selection.
    unsafe impl UITextInput for WinitView {
        #[method_id(textInRange:)]
        fn text_in_range(&self, range: &UITextRange) -> Option<Retained<NSString>> {
            trace_input!("textInRange {:?}", TextRange::offsets(range));
            let (start, end) = TextRange::offsets(range);
            Some(NSString::from_str(&self.document().slice16(start as usize, end as usize)))
        }

        #[method(replaceRange:withText:)]
        fn replace_range(&self, range: &UITextRange, text: &NSString) {
            trace_input!("replaceRange {:?} withText {:?}", TextRange::offsets(range), text.to_string());
            if !self.ivars().marked_text.borrow().text.is_empty() {
                return self.commit(text.to_string());
            }
            // An autocorrection or a suggestion replacing a word of the app's text.
            let document = self.document();
            let (start, end) = TextRange::offsets(range);
            let (start, end) =
                (document.field_byte(start as usize), document.field_byte(end as usize));
            let edits = self.ivars().field.borrow_mut().replace(start, end, &text.to_string());
            self.send_edits(edits);
        }

        #[method_id(selectedTextRange)]
        fn selected_text_range(&self) -> Option<Retained<UITextRange>> {
            let document = self.document();
            let marked = self.ivars().marked_text.borrow();
            let (start, end) = match marked.text.is_empty() {
                true => document.selection16(),
                false => {
                    let start = document.marked16().0;
                    (start + marked.selection.0 as usize, start + marked.selection.1 as usize)
                },
            };
            Some(TextRange::new(MainThreadMarker::from(self), start as isize, end as isize))
        }

        #[method(setSelectedTextRange:)]
        fn set_selected_text_range(&self, range: Option<&UITextRange>) {
            trace_input!("setSelectedTextRange {:?}", range.map(TextRange::offsets));
            let document = self.document();
            let mut marked = self.ivars().marked_text.borrow_mut();
            if !marked.text.is_empty() {
                let len = marked.len();
                let at = document.marked16().0 as isize;
                let (start, end) = range.map(TextRange::offsets).unwrap_or((at + len, at + len));
                marked.selection = ((start - at).clamp(0, len), (end - at).clamp(0, len));
                return;
            }
            drop(marked);
            // Told of a selection the app made, the keyboard first accepts its pending correction
            // and collapses the selection; the app's selection stands.
            if self.ivars().announcing.get() {
                trace_input!("kept the app's selection");
                return;
            }
            // The keyboard's cursor control, or the selection handles.
            let Some((anchor, cursor)) = range.map(TextRange::offsets) else { return };
            let (anchor, cursor) = (
                document.field_byte(anchor.max(0) as usize),
                document.field_byte(cursor.max(0) as usize),
            );
            let edits = self.ivars().field.borrow_mut().select(cursor, anchor);
            self.send_edits(edits);
        }

        #[method_id(markedTextRange)]
        fn marked_text_range(&self) -> Option<Retained<UITextRange>> {
            let (start, end) = self.document().marked16();
            (end > start).then(|| TextRange::new(MainThreadMarker::from(self), start as isize, end as isize))
        }

        #[method_id(markedTextStyle)]
        fn marked_text_style(&self) -> Option<Retained<AnyObject>> {
            None
        }

        #[method(setMarkedTextStyle:)]
        fn set_marked_text_style(&self, _style: Option<&AnyObject>) {}

        #[method(setMarkedText:selectedRange:)]
        fn set_marked_text(&self, text: Option<&NSString>, selected: NSRange) {
            trace_input!("setMarkedText {:?} {:?}", text.map(|text| text.to_string()), (selected.location, selected.length));
            let (preedit, cursor) = {
                let mut marked = self.ivars().marked_text.borrow_mut();
                marked.text = text.map(|text| text.to_string()).unwrap_or_default();
                let len = marked.len();
                let start = (selected.location as isize).clamp(0, len);
                let end = (start + selected.length as isize).clamp(0, len);
                marked.selection = (start, end);
                let cursor = (!marked.text.is_empty())
                    .then(|| (marked.byte_offset(start), marked.byte_offset(end)));
                (marked.text.clone(), cursor)
            };
            self.send_ime([Ime::Preedit(preedit, cursor)]);
        }

        #[method(unmarkText)]
        fn unmark_text(&self) {
            trace_input!("unmarkText");
            // `commit` clears the marked text itself, and only then tells the app to drop its preedit.
            let text = self.ivars().marked_text.borrow().text.clone();
            if !text.is_empty() {
                self.commit(text);
            }
        }

        #[method_id(beginningOfDocument)]
        fn beginning_of_document(&self) -> Retained<UITextPosition> {
            TextPosition::new(MainThreadMarker::from(self), 0)
        }

        #[method_id(endOfDocument)]
        fn end_of_document(&self) -> Retained<UITextPosition> {
            let len = self.document().len16() as isize;
            TextPosition::new(MainThreadMarker::from(self), len)
        }

        #[method_id(textRangeFromPosition:toPosition:)]
        fn text_range_from_position(
            &self,
            from: &UITextPosition,
            to: &UITextPosition,
        ) -> Option<Retained<UITextRange>> {
            Some(TextRange::new(
                MainThreadMarker::from(self),
                TextPosition::offset(from),
                TextPosition::offset(to),
            ))
        }

        #[method_id(positionFromPosition:offset:)]
        fn position_from_position(
            &self,
            position: &UITextPosition,
            offset: isize,
        ) -> Option<Retained<UITextPosition>> {
            self.position_at(TextPosition::offset(position) + offset)
        }

        #[method_id(positionFromPosition:inDirection:offset:)]
        fn position_in_direction(
            &self,
            position: &UITextPosition,
            direction: isize,
            offset: isize,
        ) -> Option<Retained<UITextPosition>> {
            // Up and down keep the column when the app gave its layout.
            let vertical = (direction == UP || direction == DOWN).then(|| {
                let lines = if direction == UP { -offset } else { offset };
                self.with_layout(|layout, text| {
                    let index = text_layout::char_index(text, TextPosition::offset(position) as usize);
                    text_layout::offset16(text, layout.vertical(index, lines)) as isize
                })
            });
            let offset = if is_backward(direction) { -offset } else { offset };
            let at = vertical.flatten().unwrap_or(TextPosition::offset(position) + offset);
            self.position_at(at)
        }

        #[method(comparePosition:toPosition:)]
        fn compare_position(&self, position: &UITextPosition, other: &UITextPosition) -> isize {
            TextPosition::offset(position).cmp(&TextPosition::offset(other)) as isize
        }

        #[method(offsetFromPosition:toPosition:)]
        fn offset_from_position(&self, from: &UITextPosition, to: &UITextPosition) -> isize {
            TextPosition::offset(to) - TextPosition::offset(from)
        }

        #[method_id(inputDelegate)]
        fn input_delegate(&self) -> Option<Retained<AnyObject>> {
            self.ivars().input_delegate.borrow().clone()
        }

        #[method(setInputDelegate:)]
        fn set_input_delegate(&self, delegate: Option<&AnyObject>) {
            *self.ivars().input_delegate.borrow_mut() = delegate.and_then(|delegate| unsafe {
                Retained::retain(delegate as *const AnyObject as *mut AnyObject)
            });
        }

        #[method_id(tokenizer)]
        fn tokenizer(&self) -> Retained<AnyObject> {
            self.ivars()
                .tokenizer
                .borrow_mut()
                .get_or_insert_with(|| unsafe {
                    let class = objc2::class!(UITextInputStringTokenizer);
                    let tokenizer: objc2::rc::Allocated<AnyObject> = msg_send_id![class, alloc];
                    msg_send_id![tokenizer, initWithTextInput: self]
                })
                .clone()
        }

        #[method_id(positionWithinRange:farthestInDirection:)]
        fn position_within_range(
            &self,
            range: &UITextRange,
            direction: isize,
        ) -> Option<Retained<UITextPosition>> {
            let (start, end) = TextRange::offsets(range);
            self.position_at(if is_backward(direction) { start } else { end })
        }

        #[method_id(characterRangeByExtendingPosition:inDirection:)]
        fn character_range_by_extending(
            &self,
            position: &UITextPosition,
            direction: isize,
        ) -> Option<Retained<UITextRange>> {
            let offset = TextPosition::offset(position);
            let len = self.document().len16() as isize;
            let other = if is_backward(direction) { offset - 1 } else { offset + 1 };
            Some(TextRange::new(MainThreadMarker::from(self), offset, other.clamp(0, len)))
        }

        #[method(baseWritingDirectionForPosition:inDirection:)]
        fn base_writing_direction(&self, _position: &UITextPosition, _direction: isize) -> isize {
            // NSWritingDirectionNatural
            -1
        }

        #[method(setBaseWritingDirection:forRange:)]
        fn set_base_writing_direction(&self, _direction: isize, _range: &UITextRange) {}

        // Without the app's layout, every position sits at the cursor area it gave.
        #[method(firstRectForRange:)]
        fn first_rect_for_range(&self, range: &UITextRange) -> CGRect {
            let (start, end) = TextRange::offsets(range);
            let first = self.with_layout(|layout, text| {
                let (start, end) = (
                    text_layout::char_index(text, start as usize),
                    text_layout::char_index(text, end as usize),
                );
                match layout.selection_rects(start, end).first() {
                    Some(line) => Some(line.rect),
                    None => layout.caret(start),
                }
            });
            match first.flatten() {
                Some(rect) => cg_rect(rect),
                None => self.ivars().ime_cursor_area.get(),
            }
        }

        #[method(caretRectForPosition:)]
        fn caret_rect_for_position(&self, position: &UITextPosition) -> CGRect {
            let offset = TextPosition::offset(position) as usize;
            let caret = self.with_layout(|layout, text| {
                layout.caret(text_layout::char_index(text, offset))
            });
            if let Some(Some(caret)) = caret {
                return cg_rect(caret);
            }
            let area = self.ivars().ime_cursor_area.get();
            CGRect {
                origin: CGPoint { x: area.origin.x + area.size.width, y: area.origin.y },
                size: CGSize { width: text_layout::CARET_WIDTH as _, height: area.size.height },
            }
        }

        #[method_id(selectionRectsForRange:)]
        fn selection_rects_for_range(&self, range: &UITextRange) -> Retained<NSArray<UITextSelectionRect>> {
            let (start, end) = TextRange::offsets(range);
            let lines = self.with_layout(|layout, text| {
                layout.selection_rects(
                    text_layout::char_index(text, start as usize),
                    text_layout::char_index(text, end as usize),
                )
            });
            let mtm = MainThreadMarker::from(self);
            NSArray::from_vec(
                lines
                    .unwrap_or_default()
                    .into_iter()
                    .map(|line| TextSelectionRect::new(mtm, line))
                    .collect(),
            )
        }

        #[method_id(closestPositionToPoint:)]
        fn closest_position_to_point(&self, point: CGPoint) -> Option<Retained<UITextPosition>> {
            let closest = self.with_layout(|layout, text| {
                text_layout::offset16(text, layout.closest(point.x as _, point.y as _))
            });
            let at = closest.unwrap_or_else(|| self.document().selection16().1);
            self.position_at(at as isize)
        }

        #[method_id(closestPositionToPoint:withinRange:)]
        fn closest_position_within_range(
            &self,
            point: CGPoint,
            range: &UITextRange,
        ) -> Option<Retained<UITextPosition>> {
            let (start, end) = TextRange::offsets(range);
            let closest = self.with_layout(|layout, text| {
                text_layout::offset16(text, layout.closest(point.x as _, point.y as _)) as isize
            });
            self.position_at(closest.map_or(end, |at| at.clamp(start, end)))
        }

        #[method_id(characterRangeAtPoint:)]
        fn character_range_at_point(&self, point: CGPoint) -> Option<Retained<UITextRange>> {
            let range = self.with_layout(|layout, text| {
                let index = layout.char_at(point.x as _, point.y as _)?;
                Some((text_layout::offset16(text, index), text_layout::offset16(text, index + 1)))
            });
            let len = self.document().selection16().1;
            range.unwrap_or(Some((len, len))).map(|(start, end)| {
                TextRange::new(MainThreadMarker::from(self), start as isize, end as isize)
            })
        }
    }

    // After NSObjectProtocol, which it inherits: adding a protocol the class already
    // conforms to fails.
    unsafe impl UITextInteractionDelegate for WinitView {
        // Asked for each touch, so what opens over the field has its own touches at once.
        #[method(interactionShouldBegin:atPoint:)]
        fn interaction_should_begin(&self, _interaction: &UITextInteraction, point: CGPoint) -> bool {
            let (start, end) = self.document().selection16();
            // UIKit opens a menu for a tap that leaves the caret where it was, unless the tap
            // closed one, and it does not know of `hold_menu`. Such a tap has no more to do.
            let tap = self.ivars().touched_at.get().is_some_and(|(at, _)| at.elapsed() < HOLD);
            let closes_only = tap && self.ivars().closing_touch.get() && self.tap_keeps_caret(point);
            let reach = if start == end { None } else { Some(HANDLE_REACH) };
            let layout = self.ivars().text_layout.borrow();
            let begin = !closes_only && layout
                .as_ref()
                .is_some_and(|layout| layout.takes_touch(point.x as _, point.y as _, reach));
            trace_input!("interactionShouldBegin at {:?}: {begin}", (point.x, point.y));
            begin
        }

        // UIKit's own fields open the edit menu when a hold ends at the caret. For another text
        // input UIKit moves the caret and leaves it there, so the view opens the menu.
        #[method(interactionDidEnd:)]
        fn interaction_did_end(&self, _interaction: &UITextInteraction) {
            let held = self.ivars().touched_at.get().is_some_and(|(at, _)| at.elapsed() >= HOLD);
            trace_input!("interactionDidEnd, held: {held}");
            if held {
                self.ivars().touched_at.set(None);
                self.open_edit_menu_after(0.0);
            }
        }
    }
);

impl WinitView {
    pub(crate) fn new(
        mtm: MainThreadMarker,
        window_attributes: &WindowAttributes,
        frame: CGRect,
    ) -> Retained<Self> {
        let this = mtm.alloc().set_ivars(WinitViewState {
            pinch_gesture_recognizer: RefCell::new(None),
            doubletap_gesture_recognizer: RefCell::new(None),
            rotation_gesture_recognizer: RefCell::new(None),
            pan_gesture_recognizer: RefCell::new(None),

            rotation_last_delta: Cell::new(0.0),
            pinch_last_delta: Cell::new(0.0),
            pan_last_delta: Cell::new(CGPoint { x: 0.0, y: 0.0 }),

            marked_text: RefCell::new(MarkedText::default()),
            field: RefCell::new(ImeText::new()),
            ime_cursor_area: Cell::new(CGRect::ZERO),
            announcing: Cell::new(false),
            input_delegate: RefCell::new(None),
            tokenizer: RefCell::new(None),
            text_layout: RefCell::new(None),
            tint: Cell::new(None),
            text_interaction: RefCell::new(None),
            touched_at: Cell::new(None),
            held_to_focus: Cell::new(None),
            menu_due: Cell::new(false),
            menu_opened: Cell::new(None),
            hold_menu: RefCell::new(None),
            hold_menu_up: Cell::new(false),
            closing_touch: Cell::new(false),
            history: RefCell::new(None),
            takes_files: Cell::new(false),

            keyboard_frame: Cell::new(None),
            ime_purpose: Cell::new(ImePurpose::Normal),
            edited: Cell::new(0),
            keyboard_observers: RefCell::new(None),
        });
        let this: Retained<Self> = unsafe { msg_send_id![super(this), initWithFrame: frame] };

        this.setMultipleTouchEnabled(true);
        this.observe_keyboard();

        if let Some(scale_factor) = window_attributes.platform_specific.scale_factor {
            this.setContentScaleFactor(scale_factor as _);
        }

        this
    }

    /// The soft keyboard's frame in screen space, while it is shown.
    pub(crate) fn keyboard_frame(&self) -> Option<CGRect> {
        self.ivars().keyboard_frame.get()
    }

    fn observe_keyboard(&self) {
        let center = unsafe { NSNotificationCenter::defaultCenter() };
        let names = unsafe {
            [
                (UIKeyboardWillShowNotification, false),
                (UIKeyboardWillChangeFrameNotification, false),
                (UIKeyboardWillHideNotification, true),
            ]
        };
        let observers = names
            .into_iter()
            .map(|(name, hides)| {
                let view = Weak::new(self);
                create_observer(&center, name, move |notification| {
                    let Some(view) = view.load() else { return };
                    let frame = if hides { None } else { keyboard_end_frame(notification) };
                    view.ivars().keyboard_frame.set(frame);
                    // `layoutSubviews` then reports `Resized`, after which `Window::safe_area`
                    // counts the keyboard.
                    // SAFETY: plain UIView call on the main thread, with no arguments.
                    unsafe { view.setNeedsLayout() };
                })
            })
            .collect();
        *self.ivars().keyboard_observers.borrow_mut() = Some(Observers(observers));
    }

    fn window(&self) -> Option<Retained<WinitUIWindow>> {
        // SAFETY: `WinitView`s are always installed in a `WinitUIWindow`
        (**self).window().map(|window| unsafe { Retained::cast(window) })
    }

    pub(crate) fn recognize_pinch_gesture(&self, should_recognize: bool) {
        let mtm = MainThreadMarker::from(self);
        if should_recognize {
            if self.ivars().pinch_gesture_recognizer.borrow().is_none() {
                let pinch = unsafe {
                    UIPinchGestureRecognizer::initWithTarget_action(
                        mtm.alloc(),
                        Some(self),
                        Some(sel!(pinchGesture:)),
                    )
                };
                pinch.setDelegate(Some(ProtocolObject::from_ref(self)));
                self.addGestureRecognizer(&pinch);
                self.ivars().pinch_gesture_recognizer.replace(Some(pinch));
            }
        } else if let Some(recognizer) = self.ivars().pinch_gesture_recognizer.take() {
            self.removeGestureRecognizer(&recognizer);
        }
    }

    pub(crate) fn recognize_pan_gesture(
        &self,
        should_recognize: bool,
        minimum_number_of_touches: u8,
        maximum_number_of_touches: u8,
    ) {
        let mtm = MainThreadMarker::from(self);
        if should_recognize {
            if self.ivars().pan_gesture_recognizer.borrow().is_none() {
                let pan = unsafe {
                    UIPanGestureRecognizer::initWithTarget_action(
                        mtm.alloc(),
                        Some(self),
                        Some(sel!(panGesture:)),
                    )
                };
                pan.setDelegate(Some(ProtocolObject::from_ref(self)));
                pan.setMinimumNumberOfTouches(minimum_number_of_touches as _);
                pan.setMaximumNumberOfTouches(maximum_number_of_touches as _);
                self.addGestureRecognizer(&pan);
                self.ivars().pan_gesture_recognizer.replace(Some(pan));
            }
        } else if let Some(recognizer) = self.ivars().pan_gesture_recognizer.take() {
            self.removeGestureRecognizer(&recognizer);
        }
    }

    pub(crate) fn recognize_doubletap_gesture(&self, should_recognize: bool) {
        let mtm = MainThreadMarker::from(self);
        if should_recognize {
            if self.ivars().doubletap_gesture_recognizer.borrow().is_none() {
                let tap = unsafe {
                    UITapGestureRecognizer::initWithTarget_action(
                        mtm.alloc(),
                        Some(self),
                        Some(sel!(doubleTapGesture:)),
                    )
                };
                tap.setDelegate(Some(ProtocolObject::from_ref(self)));
                tap.setNumberOfTapsRequired(2);
                tap.setNumberOfTouchesRequired(1);
                self.addGestureRecognizer(&tap);
                self.ivars().doubletap_gesture_recognizer.replace(Some(tap));
            }
        } else if let Some(recognizer) = self.ivars().doubletap_gesture_recognizer.take() {
            self.removeGestureRecognizer(&recognizer);
        }
    }

    pub(crate) fn recognize_rotation_gesture(&self, should_recognize: bool) {
        let mtm = MainThreadMarker::from(self);
        if should_recognize {
            if self.ivars().rotation_gesture_recognizer.borrow().is_none() {
                let rotation = unsafe {
                    UIRotationGestureRecognizer::initWithTarget_action(
                        mtm.alloc(),
                        Some(self),
                        Some(sel!(rotationGesture:)),
                    )
                };
                rotation.setDelegate(Some(ProtocolObject::from_ref(self)));
                self.addGestureRecognizer(&rotation);
                self.ivars().rotation_gesture_recognizer.replace(Some(rotation));
            }
        } else if let Some(recognizer) = self.ivars().rotation_gesture_recognizer.take() {
            self.removeGestureRecognizer(&recognizer);
        }
    }

    fn handle_touches(&self, touches: &NSSet<UITouch>) {
        let window = self.window().unwrap();
        let mut touch_events = Vec::new();
        let mut held = false;
        let os_supports_force = app_state::os_capabilities().force_touch;
        for touch in touches {
            let logical_location = touch.locationInView(None);
            let touch_type = touch.r#type();
            let force = if os_supports_force {
                let trait_collection = self.traitCollection();
                let touch_capability = trait_collection.forceTouchCapability();
                // Both the OS _and_ the device need to be checked for force touch support.
                if touch_capability == UIForceTouchCapability::Available
                    || touch_type == UITouchType::Pencil
                {
                    let force = touch.force();
                    let max_possible_force = touch.maximumPossibleForce();
                    let altitude_angle: Option<f64> = if touch_type == UITouchType::Pencil {
                        let angle = touch.altitudeAngle();
                        Some(angle as _)
                    } else {
                        None
                    };
                    Some(Force::Calibrated {
                        force: force as _,
                        max_possible_force: max_possible_force as _,
                        altitude_angle,
                    })
                } else {
                    None
                }
            } else {
                None
            };
            let touch_id = touch as *const UITouch as u64;
            let phase = touch.phase();
            held |= phase_holds(phase == UITouchPhase::Began, phase == UITouchPhase::Moved);
            let phase = match phase {
                UITouchPhase::Began => TouchPhase::Started,
                UITouchPhase::Moved => TouchPhase::Moved,
                // 2 is UITouchPhase::Stationary and is not expected here
                UITouchPhase::Ended => TouchPhase::Ended,
                UITouchPhase::Cancelled => TouchPhase::Cancelled,
                _ => panic!("unexpected touch phase: {phase:?}"),
            };

            let physical_location = {
                let scale_factor = self.contentScaleFactor();
                PhysicalPosition::from_logical::<(f64, f64), f64>(
                    (logical_location.x as _, logical_location.y as _),
                    scale_factor as f64,
                )
            };
            signpost::mark_with(|| {
                // How long ago UIKit sampled the touch.
                let age = super::display_link::media_time() - touch.timestamp();
                format!(
                    "touch {phase:?} {touch_id} y={:.2} age={:.0}",
                    logical_location.y,
                    age * 1e6
                )
            });
            touch_events.push(EventWrapper::StaticEvent(Event::WindowEvent {
                window_id: RootWindowId(window.id()),
                event: WindowEvent::Touch(Touch {
                    device_id: DEVICE_ID,
                    id: touch_id,
                    location: physical_location,
                    force,
                    phase,
                }),
            }));
        }
        let mtm = MainThreadMarker::new().unwrap();
        app_state::set_touch_held(mtm, held);
        app_state::handle_nonuser_events(mtm, touch_events);
    }

    pub(crate) fn set_ime_cursor_area(&self, area: CGRect) {
        self.ivars().ime_cursor_area.set(area);
    }

    /// The document the keyboard addresses.
    fn document(&self) -> Document {
        Document::new(self.ivars().field.borrow().field(), &self.ivars().marked_text.borrow().text)
    }

    /// Takes the app's text around the cursor. Text the app changed itself, such as a sent
    /// message it cleared, is announced to the keyboard so it reads the context again.
    pub(crate) fn set_surrounding_text(&self, field: Field) {
        let text_before = self.ivars().field.borrow().field().text.clone();
        if app_state::had_turn_since(self.ivars().edited.get()) {
            self.ivars().field.borrow_mut().heard();
        }
        let changed = self.ivars().field.borrow_mut().surrounding(field).is_some();
        // A selection the app made (a long press, a handle) is announced as a selection only.
        let text_changed = changed && self.ivars().field.borrow().field().text != text_before;
        let delegate = self.ivars().input_delegate.borrow().clone();
        trace_input!("surrounding text changed by the app: {changed}, text: {text_changed}");
        if let (true, Some(delegate)) = (changed, delegate) {
            unsafe {
                self.ivars().announcing.set(true);
                let _: () = msg_send![&delegate, selectionWillChange: self];
                if text_changed {
                    let _: () = msg_send![&delegate, textWillChange: self];
                    let _: () = msg_send![&delegate, textDidChange: self];
                }
                let _: () = msg_send![&delegate, selectionDidChange: self];
                self.ivars().announcing.set(false);
            }
        }
    }

    /// Picks the keyboard for what the field takes. UIKit reads the traits when the view
    /// becomes first responder, so a shown keyboard is reloaded.
    pub(crate) fn set_ime_purpose(&self, purpose: ImePurpose) {
        if self.ivars().ime_purpose.replace(purpose) != purpose
            && unsafe { self.isFirstResponder() }
        {
            unsafe { self.reloadInputViews() };
        }
    }

    /// Takes whether the app's focused field can undo and redo.
    pub(crate) fn set_ime_history(&self, can_undo: bool, can_redo: bool) {
        self.ivars()
            .history
            .borrow_mut()
            .get_or_insert_with(|| History::new(MainThreadMarker::from(self), self))
            .set(can_undo, can_redo);
    }

    pub(crate) fn set_ime_takes_files(&self, takes_files: bool) {
        self.ivars().takes_files.set(takes_files);
    }

    fn history(&self) -> Option<Retained<History>> {
        self.ivars().history.borrow().clone()
    }

    /// Asks the app for a step in its history. The app then announces its text as changed.
    pub(super) fn step_history(&self, key: NamedKey) {
        trace_input!("history {key:?}");
        let marked = self.ivars().marked_text.borrow().text.clone();
        if !marked.is_empty() {
            self.commit(marked);
        }
        self.press_key(key, PhysicalKey::Unidentified(NativeKeyCode::Unidentified));
    }

    /// Turns UIKit's own selection on for the field drawn at `layout`, or off. The layout
    /// must have a box for each char of the field's text and one for the end.
    pub(crate) fn set_text_layout(&self, layout: Option<TextLayout>) {
        let (moved, field_moved) = {
            let mut current = self.ivars().text_layout.borrow_mut();
            let moved = current.is_some() && *current != layout;
            let field_moved = match (&*current, &layout) {
                (Some(before), Some(now)) => now.moved_from(before),
                _ => false,
            };
            // The text interaction leaves the hold that focuses a field to the app.
            let held = self.ivars().touched_at.get().filter(|(at, _)| at.elapsed() >= HOLD);
            if let (Some((_, at)), Some(now)) = (held, &layout) {
                if now.came_under(current.as_ref(), at.x as _, at.y as _) {
                    self.ivars().held_to_focus.set(Some(Instant::now()));
                }
            }
            *current = layout;
            (moved, field_moved)
        };
        let on = self.ivars().text_layout.borrow().is_some();
        if on {
            self.take_tint();
        } else {
            self.cancel_edit_menu();
        }
        let interaction = self.ivars().text_interaction.borrow().clone();
        match (on, interaction) {
            (true, None) => {
                trace_input!("text interaction on");
                let mtm = MainThreadMarker::from(self);
                let interaction = unsafe {
                    UITextInteraction::textInteractionForMode(UITextInteractionMode::Editable, mtm)
                };
                // Nil while the view has none.
                let before: Option<Retained<NSArray<UIGestureRecognizer>>> =
                    unsafe { msg_send_id![self, gestureRecognizers] };
                unsafe {
                    let delegate: &ProtocolObject<dyn UITextInteractionDelegate> =
                        ProtocolObject::from_ref(self);
                    interaction.setDelegate(Some(delegate));
                    let _: () = msg_send![&interaction, setTextInput: self];
                    let _: () = msg_send![self, addInteraction: &*interaction];
                }
                // A tap the interaction is still deciding on reaches the app at once, so
                // the app's own taps, such as on a send button, are not held back.
                let after: Option<Retained<NSArray<UIGestureRecognizer>>> =
                    unsafe { msg_send_id![self, gestureRecognizers] };
                let before: Vec<_> = before.iter().flat_map(|all| all.iter()).collect();
                for recognizer in after.iter().flat_map(|all| all.iter()) {
                    if !before.iter().any(|old| std::ptr::eq(*old, recognizer)) {
                        unsafe { recognizer.setDelaysTouchesEnded(false) };
                    }
                }
                *self.ivars().text_interaction.borrow_mut() = Some(interaction);
                self.show_caret();
            },
            (false, Some(interaction)) => {
                trace_input!("text interaction off");
                unsafe {
                    let _: () = msg_send![self, removeInteraction: &*interaction];
                    let none: Option<&AnyObject> = None;
                    let _: () = msg_send![&interaction, setTextInput: none];
                }
                *self.ivars().text_interaction.borrow_mut() = None;
            },
            (true, Some(_)) if moved => {
                // The text moved under the selection, as in a scroll: redraw it there.
                self.tell_interactions(sel!(setNeedsSelectionUpdate));
                // The edit menu stays where it opened, over what is there now.
                if field_moved {
                    self.tell_interactions(sel!(dismissMenu));
                    let opened = self.ivars().menu_opened.get();
                    if self.ivars().menu_due.get() || opened.is_some_and(|at| at.elapsed() < RISE) {
                        self.open_edit_menu_after(FIELD_RESTS);
                    }
                }
            },
            _ => {},
        }
    }

    /// Sends `message`, which takes nothing, to the view's interactions that know it: UIKit's
    /// selection and edit menu are interactions of their own beside the `UITextInteraction`.
    fn tell_interactions(&self, message: Sel) {
        let interactions: Option<Retained<NSArray<AnyObject>>> =
            unsafe { msg_send_id![self, interactions] };
        for interaction in interactions.iter().flat_map(|all| all.iter()) {
            if unsafe { msg_send![interaction, respondsToSelector: message] } {
                let _: *mut AnyObject = unsafe { msg_send![interaction, performSelector: message] };
            }
        }
    }

    /// Shows UIKit's caret at once. For a view that already has the keyboard when it gets its text
    /// interaction, UIKit waits for the first touch or letter.
    fn show_caret(&self) {
        // Since iOS 17.
        let Some(display) = AnyClass::get("UITextSelectionDisplayInteraction") else { return };
        let interactions: Option<Retained<NSArray<AnyObject>>> =
            unsafe { msg_send_id![self, interactions] };
        for interaction in interactions.iter().flat_map(|all| all.iter()) {
            if unsafe { msg_send![interaction, isKindOfClass: display] } {
                trace_input!("show the caret");
                let _: () = unsafe { msg_send![interaction, setActivated: true] };
                let _: () = unsafe { msg_send![interaction, setNeedsSelectionUpdate] };
            }
        }
    }

    /// Draws the caret, the handles and the selection in the colour the field asks for.
    fn take_tint(&self) {
        let tint = self.ivars().text_layout.borrow().as_ref().and_then(|layout| layout.tint);
        if self.ivars().tint.replace(tint) == tint {
            return;
        }
        let color = tint.map(|[red, green, blue, alpha]| unsafe {
            UIColor::colorWithRed_green_blue_alpha(red as _, green as _, blue as _, alpha as _)
        });
        unsafe { self.setTintColor(color.as_deref()) };
    }

    fn is_secret(&self) -> bool {
        self.ivars().ime_purpose.get() == ImePurpose::Password
    }

    /// Opens the edit menu in `seconds`, or later if the field moves until then: UIKit has set
    /// the caret by then, and a field that rises with the keyboard has arrived.
    fn open_edit_menu_after(&self, seconds: f64) {
        self.cancel_edit_menu();
        self.ivars().menu_due.set(true);
        let none: Option<&AnyObject> = None;
        unsafe {
            let _: () = msg_send![
                self,
                performSelector: sel!(winitOpenEditMenu),
                withObject: none,
                afterDelay: seconds
            ];
        }
    }

    fn cancel_edit_menu(&self) {
        self.ivars().menu_opened.set(None);
        if self.ivars().menu_due.take() {
            let none: Option<&AnyObject> = None;
            unsafe {
                let _: () = msg_send![
                    class!(NSObject),
                    cancelPreviousPerformRequestsWithTarget: self,
                    selector: sel!(winitOpenEditMenu),
                    object: none
                ];
            }
        }
    }

    fn close_edit_menu(&self) {
        self.cancel_edit_menu();
        self.tell_interactions(sel!(dismissMenu));
    }

    /// Opens the edit menu at the caret, with what `canPerformAction` allows.
    fn open_edit_menu(&self) {
        let (start, end) = self.document().selection16();
        let caret = self.with_layout(|layout, text| {
            layout.caret(text_layout::char_index(text, start)).filter(|_| start == end)
        });
        // With a selection UIKit opens it.
        let Some(Some(caret)) = caret else { return };
        // Since iOS 16.
        let (Some(menu), Some(configuration)) =
            (AnyClass::get("UIEditMenuInteraction"), AnyClass::get("UIEditMenuConfiguration"))
        else {
            return;
        };
        trace_input!("open the edit menu");
        self.ivars().hold_menu_up.set(true);
        self.ivars().menu_opened.set(Some(Instant::now()));
        let at = CGPoint { x: (caret.x + caret.width / 2.0) as _, y: caret.y as _ };
        let none: Option<&AnyObject> = None;
        let mut hold_menu = self.ivars().hold_menu.borrow_mut();
        let interaction = hold_menu.get_or_insert_with(|| unsafe {
            let interaction: Retained<AnyObject> =
                msg_send_id![msg_send_id![menu, alloc], initWithDelegate: self];
            let _: () = msg_send![self, addInteraction: &*interaction];
            interaction
        });
        unsafe {
            let configuration: Retained<AnyObject> =
                msg_send_id![configuration, configurationWithIdentifier: none, sourcePoint: at];
            let _: () =
                msg_send![&**interaction, presentEditMenuWithConfiguration: &*configuration];
        }
    }

    /// Runs `f` on the app's layout and the field's text, if the layout fits the text and
    /// nothing is being composed.
    fn with_layout<T>(&self, f: impl FnOnce(&TextLayout, &str) -> T) -> Option<T> {
        let layout = self.ivars().text_layout.borrow();
        let layout = layout.as_ref()?;
        if !self.ivars().marked_text.borrow().text.is_empty() {
            return None;
        }
        let field = self.ivars().field.borrow();
        let text = &field.field().text;
        (text.chars().count() == layout.chars()).then(|| f(layout, text))
    }

    /// Puts the selected text on the pasteboard; false with nothing selected.
    fn copy_selection(&self) -> bool {
        let field = self.ivars().field.borrow().field().clone();
        let (low, high) = (field.cursor.min(field.anchor), field.cursor.max(field.anchor));
        let Some(selected) = field.text.get(low..high).filter(|text| !text.is_empty()) else {
            return false;
        };
        unsafe { UIPasteboard::generalPasteboard().setString(Some(&NSString::from_str(selected))) };
        true
    }

    /// The word around the caret, as the keyboard's tokenizer finds it.
    fn word_at_caret(&self) -> Option<Retained<UITextRange>> {
        let caret = self.position_at(self.document().selection16().0 as isize)?;
        let tokenizer: Retained<AnyObject> = unsafe { msg_send_id![self, tokenizer] };
        // UITextGranularityWord, then UITextStorageDirectionBackward and Forward.
        [1isize, 0].into_iter().find_map(|direction| unsafe {
            msg_send_id![&tokenizer, rangeEnclosingPosition: &*caret, withGranularity: 1isize, inDirection: direction]
        })
    }

    /// Whether a tap at `point` leaves the caret where it is: UIKit puts it at the end of the
    /// tapped word, or at the start for a tap on the first letter.
    fn tap_keeps_caret(&self, point: CGPoint) -> bool {
        let caret = self.document().selection16().0;
        let tapped = self.with_layout(|layout, text| {
            text_layout::offset16(text, layout.closest(point.x as _, point.y as _))
        });
        let word = self.word_at_caret().map(|word| TextRange::offsets(&word));
        match (tapped, word) {
            (Some(tapped), _) if tapped == caret => true,
            (Some(tapped), Some((start, end))) => {
                let (start, end) = (start as usize, end as usize);
                caret == end && (start + 1..end).contains(&tapped)
                    || caret == start && tapped == start + 1
            },
            _ => false,
        }
    }

    /// Moves the selection for a menu action (Select All, Select) and tells UIKit's input
    /// delegate. UIKit keeps drawing its highlight and handles on the old range otherwise: the
    /// app echoes the change back as the field already held, so nothing else announces it.
    fn select_announced(&self, cursor: usize, anchor: usize) {
        let delegate = self.ivars().input_delegate.borrow().clone();
        let Some(delegate) = delegate else {
            let edits = self.ivars().field.borrow_mut().select(cursor, anchor);
            self.send_edits(edits);
            return;
        };
        unsafe {
            self.ivars().announcing.set(true);
            let _: () = msg_send![&delegate, selectionWillChange: self];
        }
        let edits = self.ivars().field.borrow_mut().select(cursor, anchor);
        unsafe {
            let _: () = msg_send![&delegate, selectionDidChange: self];
            self.ivars().announcing.set(false);
        }
        trace_input!("announced the menu's selection: {}", !edits.is_empty());
        self.send_edits(edits);
    }

    fn send_edits(&self, edits: Vec<ImeEdit>) {
        self.send_ime(edits.into_iter().map(|edit| match edit {
            ImeEdit::Delete { before, after } => {
                Ime::DeleteSurrounding { before_bytes: before, after_bytes: after }
            },
            ImeEdit::Commit(text) => Ime::Commit(text),
            ImeEdit::Preedit(text, cursor) => Ime::Preedit(text, cursor),
            ImeEdit::Select { cursor, anchor } => Ime::Select { cursor, anchor },
        }));
    }

    /// Drops any marked text when the keyboard goes away.
    pub(crate) fn clear_marked_text(&self) {
        drop(self.ivars().field.borrow_mut().reset());
        let text = std::mem::take(&mut self.ivars().marked_text.borrow_mut().text);
        if !text.is_empty() {
            self.send_ime([Ime::Preedit(String::new(), None)]);
        }
    }

    fn position_at(&self, offset: isize) -> Option<Retained<UITextPosition>> {
        let len = self.document().len16() as isize;
        (0..=len).contains(&offset).then(|| TextPosition::new(MainThreadMarker::from(self), offset))
    }

    /// Ends composition with `text` as typed.
    fn commit(&self, text: String) {
        let had_marked = {
            let mut marked = self.ivars().marked_text.borrow_mut();
            let had = !marked.text.is_empty();
            *marked = MarkedText::default();
            had
        };

        let field = self.ivars().field.borrow().field().clone();
        let (low, high) = (field.cursor.min(field.anchor), field.cursor.max(field.anchor));
        drop(self.ivars().field.borrow_mut().replace(low, high, &text));

        let clear = had_marked.then_some(Ime::Preedit(String::new(), None));
        self.send_ime(clear.into_iter().chain([Ime::Commit(text)]));
    }

    /// Commits text the keyboard did not type. Told nothing, UIKit keeps its caret and its
    /// keyboard on the text from before.
    fn commit_announced(&self, text: String) {
        let delegate = self.ivars().input_delegate.borrow().clone();
        let Some(delegate) = delegate else { return self.commit(text) };
        unsafe {
            self.ivars().announcing.set(true);
            let _: () = msg_send![&delegate, selectionWillChange: self];
            let _: () = msg_send![&delegate, textWillChange: self];
        }
        self.commit(text);
        unsafe {
            let _: () = msg_send![&delegate, textDidChange: self];
            let _: () = msg_send![&delegate, selectionDidChange: self];
            self.ivars().announcing.set(false);
        }
    }

    fn send_ime(&self, events: impl IntoIterator<Item = Ime>) {
        self.ivars().edited.set(app_state::turn());
        let Some(window) = self.window() else { return };
        let window_id = RootWindowId(window.id());
        let mtm = MainThreadMarker::from(self);
        let events: Vec<_> = events
            .into_iter()
            .map(|ime| {
                EventWrapper::StaticEvent(Event::WindowEvent {
                    window_id,
                    event: WindowEvent::Ime(ime),
                })
            })
            .collect();
        app_state::handle_nonuser_events(mtm, events);
    }

    fn handle_insert_text(&self, text: &NSString) {
        self.close_edit_menu();
        self.ivars().edited.set(app_state::turn());
        let window = self.window().unwrap();
        let window_id = RootWindowId(window.id());
        let mtm = MainThreadMarker::new().unwrap();
        // send individual events for each character
        app_state::handle_nonuser_events(
            mtm,
            text.to_string().chars().flat_map(|c| {
                // The keyboard's return key inserts a line feed; apps expect an Enter key.
                let (text, logical_key, physical_key) = if c == '\n' || c == '\r' {
                    (
                        smol_str::SmolStr::new_inline("\r"),
                        Key::Named(NamedKey::Enter),
                        PhysicalKey::Code(KeyCode::Enter),
                    )
                } else {
                    let text = smol_str::SmolStr::from_iter([c]);
                    (
                        text.clone(),
                        Key::Character(text),
                        PhysicalKey::Unidentified(NativeKeyCode::Unidentified),
                    )
                };
                // Emit both press and release events
                [ElementState::Pressed, ElementState::Released].map(|state| {
                    EventWrapper::StaticEvent(Event::WindowEvent {
                        window_id,
                        event: WindowEvent::KeyboardInput {
                            event: KeyEvent {
                                text: if state == ElementState::Pressed {
                                    Some(text.clone())
                                } else {
                                    None
                                },
                                state,
                                location: KeyLocation::Standard,
                                repeat: false,
                                logical_key: logical_key.clone(),
                                physical_key,
                                platform_specific: KeyEventExtra {},
                            },
                            is_synthetic: false,
                            device_id: DEVICE_ID,
                        },
                    })
                })
            }),
        );
    }

    fn handle_delete_backward(&self) {
        self.ivars().edited.set(app_state::turn());
        self.press_key(NamedKey::Backspace, PhysicalKey::Code(KeyCode::Backspace));
    }

    /// Presses and releases a key that types nothing.
    fn press_key(&self, key: NamedKey, physical_key: PhysicalKey) {
        self.close_edit_menu();
        let window = self.window().unwrap();
        let window_id = RootWindowId(window.id());
        let mtm = MainThreadMarker::new().unwrap();
        app_state::handle_nonuser_events(
            mtm,
            [ElementState::Pressed, ElementState::Released].map(|state| {
                EventWrapper::StaticEvent(Event::WindowEvent {
                    window_id,
                    event: WindowEvent::KeyboardInput {
                        device_id: DEVICE_ID,
                        event: KeyEvent {
                            state,
                            logical_key: Key::Named(key),
                            physical_key,
                            platform_specific: KeyEventExtra {},
                            repeat: false,
                            location: KeyLocation::Standard,
                            text: None,
                        },
                        is_synthetic: false,
                    },
                })
            }),
        );
    }
}

/// Whether a `UITextLayoutDirection` points back in the text (left or up).
fn is_backward(direction: isize) -> bool {
    direction == 3 || direction == UP
}

/// `UITextLayoutDirection` up and down.
const UP: isize = 4;
const DOWN: isize = 5;

/// How far outside the field's text a touch still selects, for the handles that stick out.
const HANDLE_REACH: f64 = 24.0;

/// How long a finger stays down before it holds the text instead of tapping it, a little less
/// than UIKit's half second, which the app's own long press uses too.
const HOLD: Duration = Duration::from_millis(450);

/// How long, in seconds, a moving field has to stay in place before the edit menu opens.
const FIELD_RESTS: f64 = 0.15;

/// How long after a field gets the focus the keyboard has begun to move it.
const KEYBOARD_STARTS: Duration = Duration::from_millis(450);

/// How long after it opened the edit menu comes back when the field moves: the keyboard is still
/// rising. Later it is a scroll, which closes the menu.
const RISE: Duration = Duration::from_millis(600);

fn cg_rect(rect: text_layout::Rect) -> CGRect {
    CGRect {
        origin: CGPoint { x: rect.x as _, y: rect.y as _ },
        size: CGSize { width: rect.width as _, height: rect.height as _ },
    }
}

/// The frame a keyboard notification says the keyboard ends at, in screen space.
fn keyboard_end_frame(notification: &NSNotification) -> Option<CGRect> {
    let info = unsafe { notification.userInfo() }?;
    let key: &AnyObject = unsafe { UIKeyboardFrameEndUserInfoKey };
    let value = unsafe { info.objectForKey(key) }?;
    let is_value: bool = unsafe { msg_send![&*value, isKindOfClass: NSValue::class()] };
    if !is_value {
        return None;
    }
    // SAFETY: checked to be an `NSValue` just above.
    let value: Retained<NSValue> = unsafe { Retained::cast(value) };
    Some(unsafe { value.CGRectValue() })
}
