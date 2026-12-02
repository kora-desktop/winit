//! The `UITextInput` side of [`WinitView`](super::view::WinitView): the text
//! being composed by an input method (marked text), which UIKit addresses by
//! position. The application owns the rest of the text, so the document the
//! keyboard sees is only the marked text.
use objc2::rc::Retained;
use objc2::{declare_class, msg_send_id, mutability, ClassType, DeclaredClass};
use objc2_foundation::{CGPoint, CGRect, CGSize, MainThreadMarker, NSObject, NSObjectProtocol};
use objc2_ui_kit::{UITextPosition, UITextRange, UITextSelectionRect};

use super::text_layout::SelectionRect;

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

declare_class!(
    /// A line of a selection, as UIKit draws it.
    pub(crate) struct TextSelectionRect;

    unsafe impl ClassType for TextSelectionRect {
        #[inherits(NSObject)]
        type Super = UITextSelectionRect;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "WinitTextSelectionRect";
    }

    impl DeclaredClass for TextSelectionRect {
        type Ivars = SelectionRect;
    }

    unsafe impl TextSelectionRect {
        #[method(rect)]
        fn rect(&self) -> CGRect {
            let rect = self.ivars().rect;
            CGRect {
                origin: CGPoint { x: rect.x as _, y: rect.y as _ },
                size: CGSize { width: rect.width as _, height: rect.height as _ },
            }
        }

        // NSWritingDirectionLeftToRight
        #[method(writingDirection)]
        fn writing_direction(&self) -> isize {
            0
        }

        #[method(containsStart)]
        fn contains_start(&self) -> bool {
            self.ivars().contains_start
        }

        #[method(containsEnd)]
        fn contains_end(&self) -> bool {
            self.ivars().contains_end
        }

        #[method(isVertical)]
        fn is_vertical(&self) -> bool {
            false
        }
    }
);

impl TextSelectionRect {
    pub(crate) fn new(mtm: MainThreadMarker, rect: SelectionRect) -> Retained<UITextSelectionRect> {
        let this = mtm.alloc::<Self>().set_ivars(rect);
        let this: Retained<Self> = unsafe { msg_send_id![super(this), init] };
        Retained::into_super(this)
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
