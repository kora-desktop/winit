//! Decides, at each display vsync, whether a redraw waits for it and whether vsync callbacks
//! still need to run. Redraws are asked for on any thread; vsyncs arrive on their own thread.
#![cfg_attr(not(android_platform), allow(dead_code))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// When the first redraw after a rest runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DrawNow {
    /// At the next vsync.
    Off,
    /// At once, in place of the next vsync's frame.
    Ahead,
    /// At once, and the next vsync may draw again.
    Extra,
    /// At once, unless its frame could reach the display with the frame before it; and no frame
    /// starts before the display took the frame drawn now (see [`Pacer::on_vsync`]).
    Latch,
}

/// What the caller does about a redraw it asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Asked {
    /// Draws at once, and wakes the vsync thread to start the callbacks for the frames after it.
    DrawNow,
    /// Wakes the vsync thread to start the callbacks: the redraw waits for the next vsync.
    Wake,
    /// Nothing: the callbacks run, and the redraw waits for the next vsync or the latch.
    Wait,
}

/// When the display takes frames, as a vsync callback tells it. The display shows one queued
/// frame per refresh, the oldest first, and takes it from the queue at a latch, one per period.
/// Nanoseconds, on the clock of the redraw times.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Slots {
    /// A latch: the deadline by which a frame drawn at this vsync must be queued.
    pub(crate) deadline: i64,
    /// The time from one latch to the next.
    pub(crate) period: i64,
}

impl Slots {
    /// Counts the latches from `deadline` to the first at or after `time`.
    fn index(&self, time: i64) -> i64 {
        -(self.deadline - time).div_euclid(self.period)
    }
}

/// How long before a latch a frame must be queued to count as taken by it: the GPU still works
/// on the frame after the redraw ends.
pub(crate) const MARGIN: i64 = 2_000_000;
/// How many vsyncs wait for a frame drawn now that is still being drawn.
const LONGEST_WAIT: u8 = 6;

/// Sequentially consistent throughout: a request writes `requested` and then reads `running`, the
/// vsync writes `running` and then reads `requested`, and with weaker orderings both can read the
/// old value, which leaves a request that no vsync serves.
#[derive(Debug)]
pub(crate) struct Pacer {
    /// A redraw waits for the next vsync.
    requested: AtomicBool,
    /// Vsync callbacks run, or the vsync thread was woken to start them.
    running: AtomicBool,
    /// The next vsync's frame was drawn ahead of it.
    ahead: AtomicBool,
    /// Locked by every vsync and latch, and by every request under [`DrawNow::Latch`], so they
    /// never interleave.
    frames: Mutex<Frames>,
}

/// What [`DrawNow::Latch`] knows of the latches and the frames for them.
#[derive(Debug)]
struct Frames {
    margin: i64,
    /// The slots of the last vsync, `None` where the system does not tell them.
    slots: Option<Slots>,
    /// The longer period of the last two vsyncs: before the last vsync, across a rate switch,
    /// latches are taken to be this far apart.
    longest: i64,
    /// The last two vsyncs had the same period.
    steady: bool,
    /// A redraw runs.
    drawing: bool,
    /// When the last redraw ended. The app presents in the redraw, so its frame is queued.
    ended: Option<i64>,
    /// The last frame drawn off a vsync: no frame starts before the display takes it, or the two
    /// would reach the display in one refresh.
    barrier: Barrier,
    /// The last vsync drew nothing for the barrier: its frame is drawn once the barrier passes.
    owed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Barrier {
    None,
    /// The frame is being drawn while this many vsyncs came.
    Drawing(u8),
    /// The frame was queued by this time, margin included. The display takes it at the latch
    /// after, found from the latest slots, as the rate may have changed since.
    Until(i64),
}

impl Frames {
    /// The first latch at or after `time`, or a later one.
    fn latch_after(&self, time: i64) -> i64 {
        let Some(slots) = self.slots else { return time + self.longest };
        if time > slots.deadline || self.steady {
            slots.deadline + slots.index(time) * slots.period
        } else {
            // The latches before this vsync's ran at another rate.
            slots.deadline.min(time + self.longest)
        }
    }

    /// Whether the barrier lets a frame start at `time`.
    fn passed(&self, time: i64) -> bool {
        match self.barrier {
            Barrier::None => true,
            Barrier::Drawing(_) => false,
            Barrier::Until(queued) => time >= self.latch_after(queued),
        }
    }

    /// Whether a frame drawn at `time`, while nothing is drawn, comes after the display took the
    /// last frame.
    fn may_draw_now(&self, time: i64) -> bool {
        self.slots.is_some()
            && !self.drawing
            && self.passed(time)
            && self.ended.map_or(true, |ended| time >= self.latch_after(ended + self.margin))
    }

    fn vsync(&mut self, slots: Option<Slots>) {
        let slots = slots.filter(|slots| slots.period > 0);
        if let Some(slots) = slots {
            let before = self.slots.map_or(slots.period, |before| before.period);
            self.steady = before.abs_diff(slots.period) <= slots.period as u64 / 8;
            self.longest = before.max(slots.period);
        }
        self.slots = slots;
    }

    /// Whether the vsync at `time` draws nothing for the barrier.
    fn holds(&mut self, time: i64) -> bool {
        let holds = match self.barrier {
            Barrier::None => false,
            // The count keeps a redraw that never runs, as with no surface, from holding the
            // vsyncs for ever.
            Barrier::Drawing(vsyncs) if vsyncs >= LONGEST_WAIT => false,
            Barrier::Drawing(vsyncs) => {
                self.barrier = Barrier::Drawing(vsyncs + 1);
                true
            },
            Barrier::Until(queued) => time < self.latch_after(queued),
        };
        if !holds {
            self.barrier = Barrier::None;
        }
        self.owed = holds;
        holds
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Vsync {
    /// Redraw now, and keep receiving vsyncs.
    Draw,
    /// This vsync's frame was drawn ahead of it, or waits for a latch: draw nothing now, and keep
    /// receiving vsyncs.
    Wait,
    /// Nothing to draw: stop receiving vsyncs until the next request.
    Rest,
}

impl Default for Pacer {
    fn default() -> Self {
        Self::new()
    }
}

impl Pacer {
    pub(crate) const fn new() -> Self {
        Self {
            requested: AtomicBool::new(false),
            running: AtomicBool::new(false),
            ahead: AtomicBool::new(false),
            frames: Mutex::new(Frames {
                margin: MARGIN,
                slots: None,
                longest: 0,
                steady: false,
                drawing: false,
                ended: None,
                barrier: Barrier::None,
                owed: false,
            }),
        }
    }

    /// Replaces [`MARGIN`], for comparing.
    pub(crate) fn set_margin(&self, margin: i64) {
        self.frames.lock().unwrap().margin = margin;
    }

    /// Asks for a redraw at `time`.
    pub(crate) fn ask(&self, rule: DrawNow, time: i64) -> Asked {
        match rule {
            DrawNow::Off if self.request() => Asked::Wake,
            DrawNow::Off => Asked::Wait,
            DrawNow::Ahead | DrawNow::Extra if self.request_now(rule == DrawNow::Ahead) => {
                Asked::DrawNow
            },
            DrawNow::Ahead | DrawNow::Extra => Asked::Wait,
            DrawNow::Latch => self.ask_after_the_latch(time),
        }
    }

    fn ask_after_the_latch(&self, time: i64) -> Asked {
        let mut frames = self.frames.lock().unwrap();
        if frames.slots.is_none() {
            // Not knowing the latches, take the frame drawn at once for the next vsync's: a hold
            // at worst, which is better than waiting for the vsync.
            drop(frames);
            return if self.request_now(true) { Asked::DrawNow } else { Asked::Wait };
        }
        self.requested.store(true, Ordering::SeqCst);
        let rested = !self.running.swap(true, Ordering::SeqCst);
        // While the callbacks run, a frame is drawn at once only for a vsync that owes one.
        let now = if rested {
            frames.may_draw_now(time)
        } else {
            frames.owed && !frames.drawing && frames.passed(time)
        };
        if now {
            self.requested.store(false, Ordering::SeqCst);
            frames.barrier = Barrier::Drawing(0);
            frames.owed = false;
            Asked::DrawNow
        } else if rested {
            Asked::Wake
        } else {
            Asked::Wait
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

    /// A redraw begins.
    pub(crate) fn redraw_began(&self) {
        self.frames.lock().unwrap().drawing = true;
    }

    /// The redraw ended at `time`, its frame queued. Returns `true` when a vsync owes a frame
    /// that now waits for a latch: the caller wakes the vsync thread to wait for it.
    pub(crate) fn redraw_ended(&self, time: i64) -> bool {
        let mut frames = self.frames.lock().unwrap();
        frames.drawing = false;
        frames.ended = Some(time);
        if !matches!(frames.barrier, Barrier::Drawing(_)) {
            return false;
        }
        frames.barrier = Barrier::Until(time + frames.margin);
        frames.owed
    }

    /// When the vsync thread calls [`Pacer::on_latch`]: the latch a vsync's frame waits for.
    pub(crate) fn owed_at(&self) -> Option<i64> {
        let frames = self.frames.lock().unwrap();
        match frames.barrier {
            Barrier::Until(queued) if frames.owed => Some(frames.latch_after(queued)),
            _ => None,
        }
    }

    /// Called on the vsync thread at the time [`Pacer::owed_at`] told, or later. Returns `true`
    /// when the caller draws the frame owed now: a frame drawn now, as it is off a vsync.
    pub(crate) fn on_latch(&self, time: i64) -> bool {
        let mut frames = self.frames.lock().unwrap();
        if !frames.owed || !matches!(frames.barrier, Barrier::Until(_)) || !frames.passed(time) {
            return false;
        }
        frames.barrier = Barrier::None;
        // Without a request yet, one made before the next vsync draws at once.
        if frames.drawing || !self.requested.swap(false, Ordering::SeqCst) {
            return false;
        }
        frames.barrier = Barrier::Drawing(0);
        frames.owed = false;
        true
    }

    /// Called at the vsync at `time`, on the vsync thread only. `slots` is `None` where the
    /// system does not tell them; [`DrawNow::Latch`] then draws nothing at once.
    ///
    /// Under that rule a vsync draws only once the display took the last frame drawn now: a frame
    /// drawn sooner may reach the display in the same refresh, after which every frame waits a
    /// refresh in the queue. A vsync that comes before the display took it owes a frame, drawn
    /// at that latch instead of at the next vsync, which may be too late for the next latch.
    pub(crate) fn on_vsync(&self, slots: Option<Slots>, time: i64) -> Vsync {
        let mut frames = self.frames.lock().unwrap();
        frames.vsync(slots);
        if self.ahead.swap(false, Ordering::SeqCst) || frames.holds(time) {
            // A request made since the frame drawn now stays marked.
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
        assert_eq!(pacer.on_vsync(None, 0), Vsync::Draw);
        assert!(pacer.running());
        assert_eq!(pacer.on_vsync(None, 0), Vsync::Rest);
        assert!(!pacer.running());
        assert!(pacer.request(), "a request after resting starts vsyncs again");
        assert_eq!(pacer.on_vsync(None, 0), Vsync::Draw);
    }

    #[test]
    fn continuous_requests_draw_every_vsync_without_waking() {
        let pacer = Pacer::new();
        assert!(pacer.request());
        for _ in 0..100 {
            assert_eq!(pacer.on_vsync(None, 0), Vsync::Draw);
            assert!(!pacer.request(), "running vsyncs need no wake-up");
        }
    }

    #[test]
    fn a_request_after_a_rest_draws_now_in_place_of_the_next_vsync() {
        let pacer = Pacer::new();
        assert!(pacer.request_now(true), "nothing runs: draw at once");
        assert!(pacer.running(), "the callbacks start for the frames after it");
        assert_eq!(pacer.on_vsync(None, 0), Vsync::Wait, "its frame was drawn ahead of it");
        assert!(pacer.running());
        assert_eq!(pacer.on_vsync(None, 0), Vsync::Rest);
        assert!(!pacer.running());
    }

    #[test]
    fn a_request_during_the_frame_drawn_now_draws_one_vsync_later() {
        let pacer = Pacer::new();
        assert!(pacer.request_now(true));
        assert!(!pacer.request_now(true), "a second request waits for a vsync");
        assert_eq!(pacer.on_vsync(None, 0), Vsync::Wait);
        assert!(!pacer.request_now(true), "and wakes nobody: the callbacks run");
        assert_eq!(pacer.on_vsync(None, 0), Vsync::Draw);
        assert_eq!(pacer.on_vsync(None, 0), Vsync::Rest);
    }

    /// A drag asks for a redraw in every frame. Each frame drawn now must stand for a vsync, or
    /// the display gets two frames in one refresh and the later ones wait for a buffer.
    #[test]
    fn drawing_now_ahead_never_makes_more_frames_than_vsyncs() {
        let pacer = Pacer::new();
        let (mut frames, mut vsyncs) = (0, 0);
        for drag in 0..50 {
            frames += u32::from(pacer.request_now(true));
            for _ in 0..drag % 7 + 1 {
                // The frame being drawn asks for the next one.
                frames += u32::from(pacer.request_now(true));
                vsyncs += 1;
                frames += u32::from(pacer.on_vsync(None, 0) == Vsync::Draw);
                assert!(frames <= vsyncs, "{frames} frames for {vsyncs} vsyncs");
            }
            // The finger lifts: the pending frame is drawn, then the callbacks rest.
            while pacer.running() {
                vsyncs += 1;
                frames += u32::from(pacer.on_vsync(None, 0) == Vsync::Draw);
            }
            assert!(frames <= vsyncs, "{frames} frames for {vsyncs} vsyncs");
        }
    }

    #[test]
    fn a_frame_drawn_now_as_an_extra_draws_again_on_the_next_vsync() {
        let pacer = Pacer::new();
        assert!(pacer.request_now(false));
        assert!(!pacer.request_now(false));
        assert_eq!(pacer.on_vsync(None, 0), Vsync::Draw);
        assert_eq!(pacer.on_vsync(None, 0), Vsync::Rest);

        assert!(pacer.request_now(false));
        assert_eq!(pacer.on_vsync(None, 0), Vsync::Rest, "nothing asked after the frame drawn now");
        assert!(!pacer.running());
    }

    #[test]
    fn a_request_now_racing_the_rest_is_never_stranded() {
        for round in 0..20_000 {
            let ahead = round % 2 == 0;
            let pacer = Arc::new(Pacer::new());
            pacer.request();
            assert_eq!(pacer.on_vsync(None, 0), Vsync::Draw);

            let requester = {
                let pacer = pacer.clone();
                std::thread::spawn(move || pacer.request_now(ahead))
            };
            let vsync = pacer.on_vsync(None, 0);
            let drew_now = requester.join().unwrap();

            assert!(!pacer.stranded(), "request lost: vsync {vsync:?}, drew now {drew_now}");
            if drew_now {
                assert_eq!(vsync, Vsync::Rest, "a frame is drawn now only once the vsyncs rest");
                assert!(pacer.running(), "a frame drawn now starts the callbacks after it");
                let next = if ahead { Vsync::Wait } else { Vsync::Rest };
                assert_eq!(pacer.on_vsync(None, 0), next);
            }
        }
    }

    #[test]
    fn a_request_racing_the_rest_is_never_stranded() {
        for _ in 0..20_000 {
            let pacer = Arc::new(Pacer::new());
            pacer.request();
            assert_eq!(pacer.on_vsync(None, 0), Vsync::Draw);

            let requester = {
                let pacer = pacer.clone();
                std::thread::spawn(move || pacer.request())
            };
            let vsync = pacer.on_vsync(None, 0);
            let woke = requester.join().unwrap();

            assert!(!pacer.stranded(), "request lost: vsync {vsync:?}, woke {woke}");
            if vsync == Vsync::Rest && pacer.requested.load(Ordering::Acquire) {
                // The request came after the rest, so it restarts the callbacks itself.
                assert!(woke, "a request after the rest must wake the vsync thread");
            }
        }
    }

    #[test]
    fn a_request_after_the_latch_racing_the_rest_is_never_stranded() {
        let slots = Some(Slots { deadline: 20 * MS, period: HZ_90 });
        for _ in 0..20_000 {
            let pacer = Arc::new(Pacer::new());
            pacer.request();
            assert_eq!(pacer.on_vsync(slots, 0), Vsync::Draw);

            let requester = {
                let pacer = pacer.clone();
                std::thread::spawn(move || pacer.ask(DrawNow::Latch, 0))
            };
            let vsync = pacer.on_vsync(slots, 0);
            let asked = requester.join().unwrap();

            assert!(!pacer.stranded(), "request lost: vsync {vsync:?}, asked {asked:?}");
            assert!(pacer.running(), "every request runs the callbacks");
            match asked {
                Asked::DrawNow | Asked::Wake => assert_eq!(vsync, Vsync::Rest),
                Asked::Wait => assert_eq!(vsync, Vsync::Draw, "the vsync draws it"),
            }
        }
    }

    const MS: i64 = 1_000_000;
    const HZ_60: i64 = 16_666_667;
    const HZ_90: i64 = 11_111_111;
    const HZ_120: i64 = 8_333_333;
    /// How late the vsync thread wakes for a latch.
    const TIMER: i64 = MS;

    /// A refresh period, and how long after its vsync a frame drawn at it is due.
    #[derive(Debug, Clone, Copy)]
    struct Rate {
        period: i64,
        due: i64,
    }

    /// A display's vsyncs: at `before` up to vsync `switch`, at `after` from the next one, which
    /// still comes a period of `before` after it. It shows one queued frame per refresh, the
    /// oldest first, taken at each vsync's deadline.
    #[derive(Debug, Clone, Copy)]
    struct Display {
        before: Rate,
        after: Rate,
        switch: i64,
    }

    impl Display {
        const fn steady(period: i64, due: i64) -> Self {
            let rate = Rate { period, due };
            Self { before: rate, after: rate, switch: 0 }
        }

        fn rate(&self, vsync: i64) -> Rate {
            if vsync <= self.switch {
                self.before
            } else {
                self.after
            }
        }

        fn time(&self, vsync: i64) -> i64 {
            if vsync <= self.switch {
                vsync * self.before.period
            } else {
                let first = (self.switch + 1) * self.before.period;
                first + (vsync - self.switch - 1) * self.after.period
            }
        }

        fn deadline(&self, vsync: i64) -> i64 {
            self.time(vsync) + self.rate(vsync).due
        }

        fn slots(&self, vsync: i64) -> Slots {
            self.slots_off(vsync, 0)
        }

        /// The slots, with latches `off` later than the display's.
        fn slots_off(&self, vsync: i64, off: i64) -> Slots {
            Slots { deadline: self.deadline(vsync) + off, period: self.rate(vsync).period }
        }

        /// The latch a frame queued at `time` is in time for, by the vsync it is due for.
        fn slot(&self, time: i64) -> i64 {
            (-300..).find(|&vsync| self.deadline(vsync) >= time).unwrap()
        }

        /// The latch that takes each frame: its own, or the one after the frame before it,
        /// which it waits for in the queue.
        fn shown(&self, queued: &[i64]) -> Vec<i64> {
            let mut last = i64::MIN;
            let mut shown = |time| {
                last = self.slot(time).max(last.saturating_add(1));
                last
            };
            queued.iter().map(|&time| shown(time)).collect()
        }

        /// Whether a frame waits in the queue for a latch after its own: it and every frame
        /// after it are shown a refresh late.
        fn queues_deeper(&self, queued: &[i64]) -> bool {
            self.waiting(queued) > 0
        }

        /// How many frames wait in the queue for a later latch than their own.
        fn waiting(&self, queued: &[i64]) -> usize {
            let shown = self.shown(queued);
            queued.iter().zip(shown).filter(|&(&time, shown)| shown > self.slot(time)).count()
        }
    }

    fn a_frame_in_every_refresh(shown: &[i64]) -> bool {
        shown.windows(2).all(|pair| pair[1] == pair[0] + 1)
    }

    /// What asks for the redraws of a touch.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Source {
        /// Every frame asks for the next as it begins, as an animation does.
        Frames,
        /// The finger's moves, this far apart; a move during a frame is seen at its end.
        Moves(i64),
    }

    /// The thread that draws, one frame at a time, each taking `cost`, and the vsync thread,
    /// which sets its redraw flag.
    struct Main<'a> {
        pacer: &'a Pacer,
        rule: DrawNow,
        display: Display,
        /// How much later than the display's the latches the vsyncs tell are, or `None` when
        /// they tell none.
        known: Option<i64>,
        cost: i64,
        animates: bool,
        flag: bool,
        moved: bool,
        /// When the frame being drawn ends.
        ends: Option<i64>,
        /// When each frame was queued.
        queued: Vec<i64>,
    }

    impl Main<'_> {
        fn ask(&mut self, time: i64) {
            if self.pacer.ask(self.rule, time) == Asked::DrawNow {
                self.flag = true;
            }
        }

        fn start(&mut self, time: i64) {
            if self.ends.is_none() && std::mem::take(&mut self.flag) {
                self.pacer.redraw_began();
                self.ends = Some(time + self.cost);
                if self.animates {
                    self.ask(time);
                }
            }
        }

        /// Ends the frames and passes the latches due by `time`.
        fn run_to(&mut self, time: i64) {
            loop {
                let end = self.ends.filter(|&end| end <= time);
                let latch = self.pacer.owed_at().map(|at| at + TIMER).filter(|&at| at <= time);
                match (end, latch) {
                    (Some(end), Some(latch)) if latch < end => self.latch(latch),
                    (Some(end), _) => self.end(end),
                    (None, Some(latch)) => self.latch(latch),
                    (None, None) => break,
                }
            }
        }

        fn end(&mut self, time: i64) {
            self.ends = None;
            self.queued.push(time);
            self.pacer.redraw_ended(time);
            if std::mem::take(&mut self.moved) {
                self.ask(time);
            }
            self.start(time);
        }

        fn latch(&mut self, time: i64) {
            self.flag |= self.pacer.on_latch(time);
            self.start(time);
        }

        fn moved(&mut self, time: i64) {
            self.run_to(time);
            if self.ends.is_some() {
                self.moved = true;
            } else {
                self.ask(time);
                self.start(time);
            }
        }

        fn vsync(&mut self, vsync: i64) {
            let time = self.display.time(vsync);
            self.run_to(time);
            // The callbacks come only while they run.
            if self.pacer.running() {
                let slots = self.known.map(|off| self.display.slots_off(vsync, off));
                if self.pacer.on_vsync(slots, time) == Vsync::Draw {
                    self.flag = true;
                }
            }
            self.start(time);
        }
    }

    /// A touch after a rest: the first redraw is asked for `at` after vsync 0, and `source` asks
    /// for more until vsync 12. Returns when each frame was queued.
    fn touch(rule: DrawNow, display: Display, at: i64, cost: i64, source: Source) -> Vec<i64> {
        touch_with(rule, display, at, cost, source, Some(0))
    }

    fn touch_with(
        rule: DrawNow,
        display: Display,
        at: i64,
        cost: i64,
        source: Source,
        known: Option<i64>,
    ) -> Vec<i64> {
        let pacer = Pacer::new();
        let mut main = Main {
            pacer: &pacer,
            rule,
            display,
            known,
            cost,
            animates: false,
            flag: false,
            moved: false,
            ends: None,
            queued: Vec::new(),
        };
        // A frame long before told the pacer the slots, and the callbacks rested.
        assert!(pacer.request());
        (-200..-190).for_each(|vsync| main.vsync(vsync));
        assert!(!pacer.running());
        main.queued.clear();

        main.animates = source == Source::Frames;
        let lift = display.time(12);
        let (mut next_move, mut vsync) = (display.time(0) + at, 1);
        while next_move < lift || vsync <= 12 {
            if next_move < lift && next_move < display.time(vsync) {
                main.moved(next_move);
                next_move = match source {
                    Source::Frames => lift,
                    Source::Moves(gap) => next_move + gap,
                };
            } else {
                main.vsync(vsync);
                vsync += 1;
            }
        }
        main.animates = false;
        (vsync..vsync + 20).for_each(|vsync| main.vsync(vsync));
        assert!(!pacer.running(), "the callbacks rest once nothing asks");
        main.queued
    }

    /// Phones, with the deadline of a vsync's frame a refresh or more after it, or less.
    const DISPLAYS: [Display; 8] = [
        Display::steady(HZ_60, HZ_60),
        Display::steady(HZ_60, HZ_60 * 6 / 10),
        Display::steady(HZ_90, HZ_90),
        Display::steady(HZ_90, HZ_90 * 16 / 10),
        Display::steady(HZ_90, HZ_90 * 6 / 10),
        Display::steady(HZ_120, 2 * HZ_120),
        Display::steady(HZ_120, HZ_120 + 6 * MS),
        Display::steady(HZ_120, HZ_120 * 6 / 10),
    ];

    /// Moments `steps` apart across the refresh after vsync 0.
    fn across_a_refresh(display: Display, steps: i64) -> impl Iterator<Item = i64> {
        let period = display.rate(1).period;
        (1..steps).map(move |step| step * period / steps)
    }

    /// Whether the frame queued at `time` is so close to a latch that it may miss it.
    fn too_close_to_call(display: Display, time: i64) -> bool {
        display.slot(time) != display.slot(time + MARGIN)
    }

    #[test]
    fn a_touch_shows_a_frame_in_every_refresh_from_its_first() {
        let (mut touches, mut sooner) = (0, 0);
        for display in DISPLAYS {
            for at in across_a_refresh(display, 40) {
                for cost in [2 * MS, 5 * MS] {
                    for source in [Source::Frames, Source::Moves(4 * MS)] {
                        let queued = touch(DrawNow::Latch, display, at, cost, source);
                        let shown = display.shown(&queued);
                        let case =
                            format!("{display:?} {source:?}, cost {cost}, at {at}: {shown:?}");
                        assert!(!display.queues_deeper(&queued), "a frame waits: {case}");
                        // So close to a latch, the first frame is taken to miss it.
                        if !too_close_to_call(display, queued[0]) {
                            assert!(a_frame_in_every_refresh(&shown), "a hold: {case}");
                        }

                        let extra = touch(DrawNow::Extra, display, at, cost, source);
                        assert_eq!(shown[0], display.shown(&extra)[0], "drawn at once: {case}");
                        let off = touch(DrawNow::Off, display, at, cost, source);
                        let off = display.shown(&off)[0];
                        assert!(shown[0] <= off, "later than at its vsync: {case}");
                        touches += 1;
                        sooner += i32::from(shown[0] < off);
                    }
                }
            }
        }
        assert!(sooner * 2 > touches, "the first frame came sooner in {sooner} of {touches}");
    }

    /// Mode 1's hold and mode 2's deeper queue, so the tests here are known to see them.
    #[test]
    fn the_older_rules_leave_a_hold_or_queue_deeper() {
        let display = Display::steady(HZ_90, HZ_90);
        let early = |rule| display.shown(&touch(rule, display, MS, 2 * MS, Source::Frames));
        assert_eq!(early(DrawNow::Ahead)[..3], [0, 2, 3], "the vsync it stands for shows nothing");
        assert_eq!(early(DrawNow::Latch)[..3], [0, 1, 2]);

        let late = |rule| touch(rule, display, HZ_90 - MS, 2 * MS, Source::Frames);
        assert!(display.queues_deeper(&late(DrawNow::Extra)));
        assert!(!display.queues_deeper(&late(DrawNow::Latch)));
        assert_eq!(display.shown(&late(DrawNow::Latch))[..3], [1, 2, 3]);
    }

    #[test]
    fn a_frame_drawn_now_too_late_for_its_latch_stands_for_the_next_vsync() {
        // The deadline of vsync 0's frame comes before vsync 1, and the frame drawn now misses it.
        let display = Display::steady(HZ_90, HZ_90 * 6 / 10);
        let queued = touch(DrawNow::Latch, display, HZ_90 / 2, 2 * MS, Source::Frames);
        assert_eq!(display.slot(queued[0]), 1);
        assert!(!display.queues_deeper(&queued));
        assert_eq!(display.shown(&queued)[..4], [1, 2, 3, 4]);

        let off = touch(DrawNow::Off, display, HZ_90 / 2, 2 * MS, Source::Frames);
        assert_eq!(display.shown(&off)[0], 1, "no sooner than waiting, and no later");
        let extra = touch(DrawNow::Extra, display, HZ_90 / 2, 2 * MS, Source::Frames);
        assert!(display.queues_deeper(&extra));
    }

    /// Vsync 1 comes before the display takes the frame drawn now. A frame drawn at it could
    /// reach the same latch, and one drawn at vsync 2 is too slow for the next: it is drawn at
    /// the latch.
    #[test]
    fn a_vsync_before_the_latch_of_a_frame_drawn_now_draws_at_that_latch() {
        let display = Display::steady(HZ_90, HZ_90 * 16 / 10);
        for source in [Source::Frames, Source::Moves(3 * MS)] {
            let queued = touch(DrawNow::Latch, display, MS, 8 * MS, source);
            assert!(display.deadline(0) > display.time(1));
            assert_eq!(display.slot(queued[0]), 0);
            assert_eq!(display.shown(&queued)[..3], [0, 1, 2], "{source:?}");
            assert!(queued[1] - display.deadline(0) <= 8 * MS + TIMER, "{source:?}");

            let ahead = touch(DrawNow::Ahead, display, MS, 8 * MS, source);
            assert_eq!(display.shown(&ahead)[..2], [0, 2], "{source:?}");
        }
    }

    #[test]
    fn no_gesture_queues_two_frames_for_one_refresh() {
        let sources = [3, 8, 12, 20].map(|gap| Source::Moves(gap * MS));
        for display in DISPLAYS {
            for at in across_a_refresh(display, 10) {
                for cost in [MS, 4 * MS, 9 * MS, 13 * MS] {
                    for source in sources.iter().copied().chain([Source::Frames]) {
                        let queued = touch(DrawNow::Latch, display, at, cost, source);
                        assert!(
                            !display.queues_deeper(&queued),
                            "{display:?} {source:?}, cost {cost}, at {at}: {:?}",
                            display.shown(&queued)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_rate_switch_queues_no_deeper_than_waiting_for_the_vsync() {
        let rates = [HZ_60, HZ_90, HZ_120];
        for before in rates {
            for after in rates.into_iter().filter(|&after| after != before) {
                // A deadline a fixed time after its vsync keeps the latches in order.
                let before = Rate { period: before, due: 12 * MS };
                let after = Rate { period: after, due: 12 * MS };
                for switch in [-1, 0, 1, 2, 5] {
                    let display = Display { before, after, switch };
                    for at in across_a_refresh(display, 20) {
                        let queued = touch(DrawNow::Latch, display, at, 2 * MS, Source::Frames);
                        let shown = display.shown(&queued);
                        let case = format!("{display:?}, at {at}: {shown:?}");
                        // Across a switch a vsync's frame may reach the latch of the frame drawn
                        // at the vsync before, whatever the first frame did.
                        let off = touch(DrawNow::Off, display, at, 2 * MS, Source::Frames);
                        let waits = display.waiting(&queued);
                        assert!(waits <= display.waiting(&off), "{waits} frames wait: {case}");
                        assert!(shown[0] <= display.shown(&off)[0], "later: {case}");
                    }
                }
            }
        }
    }

    #[test]
    fn without_slots_the_frame_drawn_now_stands_for_the_next_vsync() {
        for display in DISPLAYS {
            for at in across_a_refresh(display, 10) {
                for source in [Source::Frames, Source::Moves(4 * MS)] {
                    let latch = touch_with(DrawNow::Latch, display, at, 2 * MS, source, None);
                    let ahead = touch_with(DrawNow::Ahead, display, at, 2 * MS, source, None);
                    assert_eq!(latch, ahead);
                    let off = touch_with(DrawNow::Off, display, at, 2 * MS, source, None);
                    assert!(display.shown(&latch)[0] <= display.shown(&off)[0]);
                }
            }
        }
    }

    /// Latches estimated from the display's vsync offsets, before the frame timeline: off by
    /// less than a frame takes to draw, no frame waits a refresh in the queue, and a refresh goes
    /// without one only when the first frame is about that close to a latch.
    #[test]
    fn latches_estimated_a_little_off_queue_no_deeper() {
        for display in DISPLAYS {
            for off in [-MS, MS, 3 * MS / 2] {
                for at in across_a_refresh(display, 20) {
                    for cost in [2 * MS, 5 * MS] {
                        for source in [Source::Frames, Source::Moves(4 * MS)] {
                            let known = Some(off);
                            let queued =
                                touch_with(DrawNow::Latch, display, at, cost, source, known);
                            let shown = display.shown(&queued);
                            let case =
                                format!("{display:?} off {off}, cost {cost}, at {at}: {shown:?}");
                            assert!(!display.queues_deeper(&queued), "a frame waits: {case}");
                            let near = display.slot(queued[0] - off.abs());
                            if near == display.slot(queued[0] + MARGIN + off.abs()) {
                                assert!(a_frame_in_every_refresh(&shown), "a hold: {case}");
                            }
                            let extra =
                                touch_with(DrawNow::Extra, display, at, cost, source, known);
                            assert_eq!(shown[0], display.shown(&extra)[0], "drawn at once: {case}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_redraw_asked_for_before_the_last_frame_is_taken_waits_for_its_vsync() {
        let display = Display::steady(HZ_90, HZ_90);
        let pacer = Pacer::new();
        pacer.request();
        assert_eq!(pacer.on_vsync(Some(display.slots(0)), 0), Vsync::Draw);
        pacer.redraw_began();
        // Queued too close to vsync 0's deadline to be sure it made it.
        assert!(!pacer.redraw_ended(10 * MS));
        assert_eq!(pacer.on_vsync(Some(display.slots(1)), display.time(1)), Vsync::Rest);
        assert_eq!(pacer.ask(DrawNow::Latch, 12 * MS), Asked::Wake, "it may share vsync 1's latch");
        assert_eq!(pacer.on_vsync(Some(display.slots(2)), display.time(2)), Vsync::Draw);
        pacer.redraw_began();
        assert!(!pacer.redraw_ended(display.time(2) + MS));
        assert_eq!(pacer.on_vsync(Some(display.slots(3)), display.time(3)), Vsync::Rest);
        assert_eq!(pacer.ask(DrawNow::Latch, display.time(3) + MS), Asked::DrawNow);
    }

    #[test]
    fn a_frame_drawn_now_that_never_ends_does_not_hold_the_vsyncs_for_ever() {
        let display = Display::steady(HZ_90, HZ_90);
        let pacer = Pacer::new();
        let on_vsync = |vsync: i64| pacer.on_vsync(Some(display.slots(vsync)), display.time(vsync));
        pacer.request();
        assert_eq!(on_vsync(0), Vsync::Draw);
        assert_eq!(on_vsync(1), Vsync::Rest);
        assert_eq!(pacer.ask(DrawNow::Latch, display.time(1) + MS), Asked::DrawNow);
        assert_eq!(pacer.ask(DrawNow::Latch, display.time(1) + MS), Asked::Wait);
        for vsync in 2..2 + i64::from(LONGEST_WAIT) {
            assert_eq!(on_vsync(vsync), Vsync::Wait);
            assert_eq!(pacer.owed_at(), None, "its latch is not known");
        }
        assert_eq!(on_vsync(8), Vsync::Draw);
        assert_eq!(on_vsync(9), Vsync::Rest);
    }
}
