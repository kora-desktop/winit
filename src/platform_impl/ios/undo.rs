//! The undo manager of the view: it holds nothing itself and walks through the app's history.
use std::cell::Cell;

use objc2::rc::{Retained, Weak};
use objc2::{declare_class, msg_send_id, mutability, ClassType, DeclaredClass};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSBundle, NSNotificationCenter, NSObject, NSString, NSUndoManager,
    NSUndoManagerCheckpointNotification,
};
use objc2_ui_kit::UIView;

use super::view::WinitView;
use crate::keyboard::NamedKey;

pub(super) struct HistoryState {
    view: Weak<WinitView>,
    can_undo: Cell<bool>,
    can_redo: Cell<bool>,
}

declare_class!(
    /// What UIKit asks on a shake, a three-finger gesture and the keyboard's undo.
    pub(super) struct History;

    unsafe impl ClassType for History {
        #[inherits(NSObject)]
        type Super = NSUndoManager;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "WinitUndoManager";
    }

    impl DeclaredClass for History {
        type Ivars = HistoryState;
    }

    unsafe impl History {
        #[method(canUndo)]
        fn can_undo(&self) -> bool {
            self.ivars().can_undo.get()
        }

        #[method(canRedo)]
        fn can_redo(&self) -> bool {
            self.ivars().can_redo.get()
        }

        #[method(undo)]
        fn undo(&self) {
            self.step(NamedKey::Undo);
        }

        #[method(undoNestedGroup)]
        fn undo_nested_group(&self) {
            self.step(NamedKey::Undo);
        }

        #[method(redo)]
        fn redo(&self) {
            self.step(NamedKey::Redo);
        }

        #[method_id(undoActionName)]
        fn undo_action_name(&self) -> Retained<NSString> {
            typing()
        }

        #[method_id(redoActionName)]
        fn redo_action_name(&self) -> Retained<NSString> {
            typing()
        }
    }
);

impl History {
    pub(super) fn new(mtm: MainThreadMarker, view: &WinitView) -> Retained<Self> {
        let this = mtm.alloc().set_ivars(HistoryState {
            view: Weak::new(view),
            can_undo: Cell::new(false),
            can_redo: Cell::new(false),
        });
        unsafe { msg_send_id![super(this), init] }
    }

    /// Takes what the app's history can do, and tells what shows it.
    pub(super) fn set(&self, can_undo: bool, can_redo: bool) {
        let undo = self.ivars().can_undo.replace(can_undo);
        let redo = self.ivars().can_redo.replace(can_redo);
        if (undo, redo) != (can_undo, can_redo) {
            unsafe {
                NSNotificationCenter::defaultCenter()
                    .postNotificationName_object(NSUndoManagerCheckpointNotification, Some(self));
            }
        }
    }

    /// Asks the app even when it last told of no history: UIKit's "Undo Typing" alert takes the
    /// focus, and a field without it has none to tell.
    fn step(&self, key: NamedKey) {
        if let Some(view) = self.ivars().view.load() {
            view.step_history(key);
        }
    }
}

/// What UIKit calls an edit of its own fields, in the phone's language: "Undo Typing".
fn typing() -> Retained<NSString> {
    let name = ns_string!("Typing");
    unsafe {
        NSBundle::bundleForClass(UIView::class()).localizedStringForKey_value_table(
            name,
            Some(name),
            None,
        )
    }
}
