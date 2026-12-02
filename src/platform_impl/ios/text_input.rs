//! The `UITextInput` side of [`WinitView`](super::view::WinitView): the text
//! being composed by an input method (marked text), which UIKit addresses by
//! position. The application owns the rest of the text, so the document the
//! keyboard sees is only the marked text.
use objc2::rc::Retained;
use objc2::{declare_class, msg_send_id, mutability, ClassType, DeclaredClass};
use objc2_foundation::{MainThreadMarker, NSObject, NSObjectProtocol};
use objc2_ui_kit::{UITextPosition, UITextRange};

declare_class!(
    pub(crate) struct TextPosition;

    unsafe impl ClassType for TextPosition {
        #[inherits(NSObject)]
        type Super = UITextPosition;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "WinitTextPosition";
    }

    impl DeclaredClass for TextPosition {
        type Ivars = isize;
    }
);

impl TextPosition {
    pub(crate) fn new(mtm: MainThreadMarker, offset: isize) -> Retained<UITextPosition> {
        let this = mtm.alloc::<Self>().set_ivars(offset);
        let this: Retained<Self> = unsafe { msg_send_id![super(this), init] };
        Retained::into_super(this)
    }

    /// The offset of a position UIKit hands back; one of ours, or 0.
    pub(crate) fn offset(position: &UITextPosition) -> isize {
        if position.isKindOfClass(Self::class()) {
            let position: &Self = unsafe { &*(position as *const UITextPosition).cast() };
            *position.ivars()
        } else {
            0
        }
    }
}

declare_class!(
    pub(crate) struct TextRange;

    unsafe impl ClassType for TextRange {
        #[inherits(NSObject)]
        type Super = UITextRange;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "WinitTextRange";
    }

    impl DeclaredClass for TextRange {
        type Ivars = (isize, isize);
    }

    unsafe impl TextRange {
        #[method_id(start)]
        fn start(&self) -> Retained<UITextPosition> {
            TextPosition::new(MainThreadMarker::from(self), self.ivars().0)
        }

        #[method_id(end)]
        fn end(&self) -> Retained<UITextPosition> {
            TextPosition::new(MainThreadMarker::from(self), self.ivars().1)
        }

        #[method(isEmpty)]
        fn is_empty(&self) -> bool {
            self.ivars().0 == self.ivars().1
        }
    }
);

impl TextRange {
    pub(crate) fn new(mtm: MainThreadMarker, start: isize, end: isize) -> Retained<UITextRange> {
        let this = mtm.alloc::<Self>().set_ivars((start.min(end), start.max(end)));
        let this: Retained<Self> = unsafe { msg_send_id![super(this), init] };
        Retained::into_super(this)
    }

    /// The offsets of a range UIKit hands back; one of ours, or empty.
    pub(crate) fn offsets(range: &UITextRange) -> (isize, isize) {
        if range.isKindOfClass(Self::class()) {
            let range: &Self = unsafe { &*(range as *const UITextRange).cast() };
            *range.ivars()
        } else {
            (0, 0)
        }
    }
}

/// The text being composed, and the selection inside it, in UTF-16 units as
/// UIKit counts them.
#[derive(Debug, Default)]
pub(crate) struct MarkedText {
    pub text: String,
    pub selection: (isize, isize),
}

impl MarkedText {
    pub fn len(&self) -> isize {
        self.text.encode_utf16().count() as isize
    }

    /// The text between two UTF-16 offsets.
    pub fn slice(&self, start: isize, end: isize) -> String {
        let units: Vec<u16> = self.text.encode_utf16().collect();
        let end = end.clamp(0, units.len() as isize) as usize;
        let start = (start.max(0) as usize).min(end);
        String::from_utf16_lossy(&units[start..end])
    }

    /// The UTF-8 byte offset of a UTF-16 offset.
    pub fn byte_offset(&self, offset: isize) -> usize {
        let mut units = 0;
        for (byte, character) in self.text.char_indices() {
            if units >= offset.max(0) as usize {
                return byte;
            }
            units += character.len_utf16();
        }
        self.text.len()
    }
}

