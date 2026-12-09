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
    /// The next vsync's frame was drawn ahead of it.
    ahead: AtomicBool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Vsync {
    /// Redraw now, and keep receiving vsyncs.
    Draw,
    /// This vsync's frame was drawn ahead of it: draw nothing, and keep receiving vsyncs.
    Wait,
    /// Nothing to draw: stop receiving vsyncs until the next request.
    Rest,
}

impl Pacer {
    pub(crate) const fn new() -> Self {
        Self {
            requested: AtomicBool::new(false),
            running: AtomicBool::new(false),
            ahead: AtomicBool::new(false),
        }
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
    ///
    /// With `ahead`, the frame drawn now is the next vsync's frame, drawn early: that vsync draws
    /// nothing, so the app never hands the display more frames than it has vsyncs. Without it the
    /// next vsync may draw again, a second frame in one refresh, which waits in the buffer queue.
    pub(crate) fn request_now(&self, ahead: bool) -> bool {
        // Marked before `running` is read, as in `request`, so a vsync resting meanwhile sees it.
        self.requested.store(true, Ordering::SeqCst);
        if self.running.swap(true, Ordering::SeqCst) {
            return false;
        }
        // The frame drawn now serves the request.
        self.requested.store(false, Ordering::SeqCst);
        if ahead {
            self.ahead.store(true, Ordering::SeqCst);
        }
        true
    }

    pub(crate) fn running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Called at each vsync, on the vsync thread only.
    pub(crate) fn on_vsync(&self) -> Vsync {
        if self.ahead.swap(false, Ordering::SeqCst) {
            // A request made since the frame drawn ahead stays marked for the next vsync.
            return Vsync::Wait;
        }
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
    fn a_request_after_a_rest_draws_now_in_place_of_the_next_vsync() {
        let pacer = Pacer::new();
        assert!(pacer.request_now(true), "nothing runs: draw at once");
        assert!(pacer.running(), "the callbacks start for the frames after it");
        assert_eq!(pacer.on_vsync(), Vsync::Wait, "its frame was drawn ahead of it");
        assert!(pacer.running());
        assert_eq!(pacer.on_vsync(), Vsync::Rest);
        assert!(!pacer.running());
    }

    #[test]
    fn a_request_during_the_frame_drawn_now_draws_one_vsync_later() {
        let pacer = Pacer::new();
        assert!(pacer.request_now(true));
        assert!(!pacer.request_now(true), "a second request waits for a vsync");
        assert_eq!(pacer.on_vsync(), Vsync::Wait);
        assert!(!pacer.request_now(true), "and wakes nobody: the callbacks run");
        assert_eq!(pacer.on_vsync(), Vsync::Draw);
        assert_eq!(pacer.on_vsync(), Vsync::Rest);
    }

    /// A drag asks for a redraw in every frame. Each frame drawn now must stand for a vsync, or
    /// the display gets two frames in one refresh and the later ones wait for a buffer.
    #[test]
    fn drawing_now_never_makes_more_frames_than_vsyncs() {
        let pacer = Pacer::new();
        let (mut frames, mut vsyncs) = (0, 0);
        for drag in 0..50 {
            frames += u32::from(pacer.request_now(true));
            for _ in 0..drag % 7 + 1 {
                // The frame being drawn asks for the next one.
                frames += u32::from(pacer.request_now(true));
                vsyncs += 1;
                frames += u32::from(pacer.on_vsync() == Vsync::Draw);
                assert!(frames <= vsyncs + 1, "{frames} frames for {vsyncs} vsyncs");
            }
            // The finger lifts: the pending frame is drawn, then the callbacks rest.
            while pacer.running() {
                vsyncs += 1;
                frames += u32::from(pacer.on_vsync() == Vsync::Draw);
            }
            assert!(frames <= vsyncs, "{frames} frames for {vsyncs} vsyncs");
        }
    }

    #[test]
    fn a_frame_drawn_now_as_an_extra_draws_again_on_the_next_vsync() {
        let pacer = Pacer::new();
        assert!(pacer.request_now(false));
        assert!(!pacer.request_now(false));
        assert_eq!(pacer.on_vsync(), Vsync::Draw);
        assert_eq!(pacer.on_vsync(), Vsync::Rest);

        assert!(pacer.request_now(false));
        assert_eq!(pacer.on_vsync(), Vsync::Rest, "nothing asked after the frame drawn now");
        assert!(!pacer.running());
    }

    #[test]
    fn a_request_now_racing_the_rest_is_never_stranded() {
        for round in 0..20_000 {
            let ahead = round % 2 == 0;
            let pacer = Arc::new(Pacer::new());
            pacer.request();
            assert_eq!(pacer.on_vsync(), Vsync::Draw);

            let requester = {
                let pacer = pacer.clone();
                std::thread::spawn(move || pacer.request_now(ahead))
            };
            let vsync = pacer.on_vsync();
            let drew_now = requester.join().unwrap();

            assert!(!pacer.stranded(), "request lost: vsync {vsync:?}, drew now {drew_now}");
            if drew_now {
                assert_eq!(vsync, Vsync::Rest, "a frame is drawn now only once the vsyncs rest");
                assert!(pacer.running(), "a frame drawn now starts the callbacks after it");
                let next = if ahead { Vsync::Wait } else { Vsync::Rest };
                assert_eq!(pacer.on_vsync(), next);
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
