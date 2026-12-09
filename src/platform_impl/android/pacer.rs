//! Decides, at each display vsync, whether a redraw waits for it and whether vsync callbacks
//! still need to run. Redraws are asked for on any thread; vsyncs arrive on their own thread.
#![cfg_attr(not(android_platform), allow(dead_code))]
use std::sync::atomic::{AtomicBool, Ordering};

/// Sequentially consistent throughout: a request writes `requested` and then reads `running`, the
/// vsync writes `running` and then reads `requested`, and with weaker orderings both can read the
/// old value, which leaves a request that no vsync serves.
#[derive(Debug, Default)]
pub(crate) struct Pacer {
    /// A redraw waits for the next vsync.
    requested: AtomicBool,
    /// Vsync callbacks run, or the vsync thread was woken to start them.
    running: AtomicBool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Vsync {
    /// Redraw now, and keep receiving vsyncs.
    Draw,
    /// Nothing to draw: stop receiving vsyncs until the next request.
    Rest,
}

impl Pacer {
    pub(crate) const fn new() -> Self {
        Self { requested: AtomicBool::new(false), running: AtomicBool::new(false) }
    }

    /// Asks for a redraw on the next vsync. Returns `true` when vsync callbacks rest and the
    /// caller must wake the vsync thread to start them.
    pub(crate) fn request(&self) -> bool {
        self.requested.store(true, Ordering::SeqCst);
        !self.running.swap(true, Ordering::SeqCst)
    }

    /// Asks for a redraw that may run now: returns `true` when vsync callbacks rested, so nothing
    /// is being drawn and the caller draws at once (and wakes the vsync thread to start the
    /// callbacks for the frames after it); otherwise the redraw waits for the next vsync.
    pub(crate) fn request_now(&self) -> bool {
        // Marked before `running` is read, as in `request`, so a vsync that rests meanwhile sees it.
        self.requested.store(true, Ordering::SeqCst);
        if self.running.swap(true, Ordering::SeqCst) {
            return false;
        }
        // The frame drawn now serves the request: the vsync after it has nothing to draw.
        self.requested.store(false, Ordering::SeqCst);
        true
    }

    pub(crate) fn running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Called at each vsync, on the vsync thread only.
    pub(crate) fn on_vsync(&self) -> Vsync {
        if self.requested.swap(false, Ordering::SeqCst) {
            return Vsync::Draw;
        }
        self.running.store(false, Ordering::SeqCst);
        // A request between the swap and the store found `running` still set and woke nobody:
        // take the callbacks back and draw it on this vsync.
        if self.requested.load(Ordering::SeqCst) && !self.running.swap(true, Ordering::SeqCst) {
            self.requested.store(false, Ordering::SeqCst);
            return Vsync::Draw;
        }
        Vsync::Rest
    }

    /// A request nobody will serve: it waits, but no vsync callback will come for it.
    #[cfg(test)]
    fn stranded(&self) -> bool {
        self.requested.load(Ordering::SeqCst) && !self.running.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn first_request_starts_vsyncs_and_later_ones_do_not() {
        let pacer = Pacer::new();
        assert!(!pacer.running());
        assert!(pacer.request());
        assert!(!pacer.request());
        assert!(pacer.running());
    }

    #[test]
    fn draws_once_per_vsync_then_rests() {
        let pacer = Pacer::new();
        pacer.request();
        pacer.request();
        assert_eq!(pacer.on_vsync(), Vsync::Draw);
        assert!(pacer.running());
        assert_eq!(pacer.on_vsync(), Vsync::Rest);
        assert!(!pacer.running());
        assert!(pacer.request(), "a request after resting starts vsyncs again");
        assert_eq!(pacer.on_vsync(), Vsync::Draw);
    }

    #[test]
    fn continuous_requests_draw_every_vsync_without_waking() {
        let pacer = Pacer::new();
        assert!(pacer.request());
        for _ in 0..100 {
            assert_eq!(pacer.on_vsync(), Vsync::Draw);
            assert!(!pacer.request(), "running vsyncs need no wake-up");
        }
    }

    #[test]
    fn a_request_after_a_rest_draws_now_and_the_next_waits_for_a_vsync() {
        let pacer = Pacer::new();
        assert!(pacer.request_now(), "nothing runs: draw at once");
        assert!(pacer.running(), "the callbacks start for the frames after it");
        assert!(!pacer.request_now(), "a second request waits for the vsync");
        assert_eq!(pacer.on_vsync(), Vsync::Draw);
        assert_eq!(pacer.on_vsync(), Vsync::Rest);
    }

    #[test]
    fn a_frame_drawn_now_is_not_drawn_again_on_the_vsync() {
        let pacer = Pacer::new();
        assert!(pacer.request_now());
        assert_eq!(pacer.on_vsync(), Vsync::Rest);
        assert!(!pacer.running());
    }

    #[test]
    fn a_request_now_racing_the_rest_is_never_stranded() {
        for _ in 0..20_000 {
            let pacer = Arc::new(Pacer::new());
            pacer.request();
            assert_eq!(pacer.on_vsync(), Vsync::Draw);

            let requester = {
                let pacer = pacer.clone();
                std::thread::spawn(move || pacer.request_now())
            };
            let vsync = pacer.on_vsync();
            let drew_now = requester.join().unwrap();

            assert!(!pacer.stranded(), "request lost: vsync {vsync:?}, drew now {drew_now}");
            if drew_now {
                assert!(pacer.running(), "a frame drawn now starts the callbacks after it");
            }
        }
    }

    #[test]
    fn a_request_racing_the_rest_is_never_stranded() {
        for _ in 0..20_000 {
            let pacer = Arc::new(Pacer::new());
            pacer.request();
            assert_eq!(pacer.on_vsync(), Vsync::Draw);

            let requester = {
                let pacer = pacer.clone();
                std::thread::spawn(move || pacer.request())
            };
            let vsync = pacer.on_vsync();
            let woke = requester.join().unwrap();

            assert!(!pacer.stranded(), "request lost: vsync {vsync:?}, woke {woke}");
            if vsync == Vsync::Rest && pacer.requested.load(Ordering::Acquire) {
                // The request came after the rest, so it restarts the callbacks itself.
                assert!(woke, "a request after the rest must wake the vsync thread");
            }
        }
    }
}
