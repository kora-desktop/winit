//! Decides, at each display vsync, whether a redraw waits for it and whether vsync callbacks
//! still need to run. Redraws are asked for on any thread; vsyncs arrive on their own thread.
#![cfg_attr(not(android_platform), allow(dead_code))]
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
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
    /// At once, once the display took the frame before it; the next vsync draws nothing only
    /// when its frame would reach the display with the frame drawn now (see
    /// [`Pacer::on_vsync`]). With latches estimated, that takes the renderer telling when it
    /// queues its frames ([`Pacer::presented`]); without that, the next vsync draws nothing only
    /// while the frame drawn now is still drawn. The vsyncs after it draw as under
    /// [`DrawNow::Off`].
    Latch,
}

/// What the caller does about a redraw it asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Asked {
    /// Draws at once, and wakes the vsync thread to start the callbacks for the frames after it.
    DrawNow,
    /// Wakes the vsync thread to start the callbacks: the redraw waits for the next vsync.
    Wake,
    /// Nothing: the callbacks run, and the redraw waits for the next vsync.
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
    /// How far the display's latches may be from these, either way: 0 when the system tells
    /// them, [`ESTIMATED`] when they are estimated.
    pub(crate) spread: i64,
}

impl Slots {
    /// Counts the latches from `deadline` to the first at or after `time`.
    fn index(&self, time: i64) -> i64 {
        -(self.deadline - time).div_euclid(self.period)
    }

    /// The latches without the frame timeline (before API 33), from what `Display` tells: its
    /// refresh rate, `getAppVsyncOffsetNanos` and `getPresentationDeadlineNanos`. Android's frame
    /// pacing library reads them so: the compositor wakes `period - (deadline - 1 ms)` after the
    /// display's vsync, and apps `app offset` after it. Returns the time from a frame time to the
    /// next latch, and the period; `None` when the values cannot be right.
    pub(crate) fn from_display(
        rate: f32,
        app_offset: i64,
        presentation_deadline: i64,
    ) -> Option<Self> {
        if !(1.0..=1000.0).contains(&rate) {
            return None;
        }
        let period = (1e9 / rate as f64) as i64;
        if presentation_deadline <= 0
            || presentation_deadline > 2 * period
            || app_offset.abs() >= period
        {
            return None;
        }
        let compositor = period - (presentation_deadline - 1_000_000);
        let after = (compositor - app_offset).rem_euclid(period);
        Some(Self { deadline: if after == 0 { period } else { after }, period, spread: ESTIMATED })
    }
}

/// Whether `gap` is `period`, give or take an eighth: a refresh rate switch changes it by more.
pub(crate) fn near_period(period: i64, gap: i64) -> bool {
    period.abs_diff(gap) <= period as u64 / 8
}

/// The vsync a frame drawn at once at `now` stands for where the latches are not known (see
/// [`Pacer::reached_vsync`]), from the vsync `seen` last and the `period` after it; `None` when
/// either is not known. Drawn `ahead`, in place of the next vsync's frame, it is that vsync.
/// Otherwise it is the vsync just past.
pub(crate) fn drawn_vsync(seen: i64, period: i64, now: i64, ahead: bool) -> Option<i64> {
    (seen > 0 && period > 0)
        .then(|| seen + ((now - seen).max(0) / period + i64::from(ahead)) * period)
}

/// The gaps between vsync callbacks, against the period of a latch estimate.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Gaps {
    /// The last gap was off the period.
    off: bool,
}

impl Gaps {
    /// Whether the estimate no longer fits the vsyncs: two gaps in a row off its period. One
    /// late callback makes a single gap of whole periods; a refresh rate switch makes them all.
    pub(crate) fn switched(&mut self, period: i64, gap: i64) -> bool {
        let off = !near_period(period, gap);
        let switched = off && self.off;
        self.off = off && !switched;
        switched
    }
}

/// How long before a latch a frame must be queued to count as taken by it: the GPU still works
/// on the frame after the redraw ends.
pub(crate) const MARGIN: i64 = 2_000_000;
/// [`MARGIN`] for estimated latches and frames the renderer tells it queued. On a 90 Hz Android
/// 12 phone the compositor took all but 4 of 3,428 frames queued 1 ms or more before it woke, and
/// missed 4 of the 11 queued later; it woke within 0.15 ms of the estimate, which this covers.
pub(crate) const QUEUED_MARGIN: i64 = 1_000_000;
/// How far estimated latches may be from the display's.
pub(crate) const ESTIMATED: i64 = 1_500_000;
/// How many vsyncs wait for a frame drawn now that is still being drawn.
const LONGEST_WAIT: u8 = 6;
/// How many of the last frames' queue times estimate a frame drawn at once.
const COSTS: usize = 8;
/// How many frames drawn after a rest must have shown their queue times before they count.
const FIRSTS: usize = 3;
/// How many frames a run of drawing after a rest lasts before its first frame counts among
/// those drawn after a rest: a lone redraw, as for a tap, starts no scroll.
const RUN: u8 = 8;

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
    /// When the app asked that the next vsync draw nothing, 0 when it did not.
    skip: AtomicI64,
    /// When the renderer last queued a frame, [`NEVER`] before it first tells. Written on the
    /// renderer's thread without a lock, and read under `frames`.
    presented: AtomicI64,
    /// Locked by every vsync and redraw, and by every request under [`DrawNow::Latch`], so they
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
    /// When the redraw being drawn began.
    began: Option<i64>,
    /// When the last redraw ended. The app presents in the redraw, so its frame is queued.
    ended: Option<i64>,
    /// How long the last redraw took.
    cost: i64,
    /// The last frame drawn off a vsync, until the vsync after it decided whether to draw.
    lead: Lead,
    /// The latches are estimated, or not known at all, because the system tells none.
    estimated: bool,
    /// When the renderer last queued a frame, as last read; [`NEVER`] until it tells.
    queued: i64,
    /// The renderer queued the frame of the redraw being drawn.
    queued_now: bool,
    /// When the last redraw that ended without its frame queued began.
    handed: Option<i64>,
    /// How long the last frame the renderer told of took from its redraw's start until the
    /// renderer queued it.
    queue_cost: Option<i64>,
    /// The vsync of `slots`.
    at: i64,
    /// The queue times of the last frames queued within three quarters of a refresh. A phone
    /// opening a screen queued its frames 6 to 9 ms after they began at 120 Hz, where the first
    /// frame of a fling after it took 3 to 5 ms: heavy frames say little of a frame drawn at once.
    light: Costs,
    /// The queue times of the last first frames of runs drawn after a rest, which took a phone
    /// up to 2 ms longer than the frames after them.
    firsts: Costs,
    /// The vsyncs rested since the last redraw began.
    rested: bool,
    /// When the first redraw of the run drawn after the last rest began, until it counts.
    first: Option<i64>,
    /// The queue time of that redraw's frame, once the renderer told it.
    first_cost: Option<i64>,
    /// How many redraws the run drawn after the last rest has, up to [`RUN`].
    run: u8,
}

/// The last [`COSTS`] queue times of some frames, in a ring.
#[derive(Debug, Clone, Copy)]
struct Costs {
    times: [i64; COSTS],
    told: usize,
}

impl Costs {
    const fn new() -> Self {
        Self { times: [0; COSTS], told: 0 }
    }

    fn push(&mut self, cost: i64) {
        self.times[self.told % COSTS] = cost;
        self.told += 1;
    }

    /// The median, once at least `least` times are told.
    fn median(&self, least: usize) -> Option<i64> {
        let mut times = self.times;
        let times = &mut times[..self.told.min(COSTS)];
        if times.len() < least.max(1) {
            return None;
        }
        times.sort_unstable();
        Some(times[times.len() / 2])
    }
}

/// No time yet.
const NEVER: i64 = i64::MIN;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lead {
    None,
    /// Being drawn, or not queued yet by a renderer that tells, while this many vsyncs came.
    Drawing(u8),
    /// Queued at this time.
    Queued(i64),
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

    /// Whether a frame drawn at `time`, while nothing is drawn, reaches the display at a later
    /// latch than the last frame: surely after the display took that frame, or, where the
    /// renderer tells when it queues frames, after the latch that takes it.
    fn may_draw_now(&self, time: i64) -> bool {
        if self.began.is_some() {
            return false;
        }
        if let Some((queued, cost)) = self.told_queue(time) {
            return !self.meets(queued, time, cost, QUEUED_MARGIN, 0);
        }
        let spread = self.slots.map_or(ESTIMATED, |slots| slots.spread);
        self.ended.map_or(true, |ended| time >= self.latch_after(ended + self.margin + spread))
    }

    /// Whether a frame begun at `time` and queued `cost` later may reach the display at the
    /// latch of the frame queued at `queued`, or before it: unless a latch surely comes between
    /// the two. The GPU finishes each up to `margin` after it is queued, and about as late for
    /// both, and latches may be `spread` from where they are taken to be. Unsure, the frame is
    /// held back: a frame wrongly held back leaves one refresh without a new frame, but one
    /// wrongly drawn waits a refresh in the queue, and so does every frame after it.
    fn meets(&self, queued: i64, time: i64, cost: i64, margin: i64, spread: i64) -> bool {
        let next = time + cost;
        // A refresh apart, a latch comes between them however late both are.
        next - queued < self.longest && self.latch_after(queued + margin + spread) > next - spread
    }

    fn vsync(&mut self, slots: Option<Slots>) {
        let slots = slots.filter(|slots| slots.period > 0);
        if let Some(slots) = slots {
            self.estimated |= slots.spread > 0;
            let before = self.slots.map_or(slots.period, |before| before.period);
            self.steady = near_period(slots.period, before);
            self.longest = before.max(slots.period);
        }
        self.slots = slots;
    }

    /// The renderer tells when it queues frames, which estimated latches need: it may queue them
    /// well after the redraw ends, on another thread.
    fn tells(&self) -> bool {
        self.estimated && self.queued != NEVER
    }

    /// Where the renderer tells when it queues frames and latches are estimated: when the last
    /// frame was queued, or will be (as long after its start as the last one told, and not
    /// before `time`), and how long a frame begun at `time` takes to be queued.
    fn told_queue(&self, time: i64) -> Option<(i64, i64)> {
        if !self.tells() || self.slots.is_none() {
            return None;
        }
        let cost = self.queue_cost.unwrap_or(self.cost);
        let queued = match (self.began, self.handed) {
            (Some(began), _) if !self.queued_now => (began + cost).max(time),
            (_, Some(began)) => (began + cost).max(time),
            _ => self.queued,
        };
        Some((queued, cost))
    }

    /// Reads when the renderer last queued a frame. It queues them in order, each before the
    /// next redraw ends, as iced's raster thread does: a frame queued is the last redraw's that
    /// ended without its frame queued, or else the one being drawn.
    fn read_queued(&mut self, presented: i64) {
        if presented == self.queued {
            return;
        }
        self.queued = presented;
        if self.estimated {
            // Latches from the frame timeline count frames queued as their redraws end; these
            // times only estimate frames drawn at once.
            self.ended = self.ended.max(Some(presented));
        }
        let began = match self.handed.take() {
            Some(began) => began,
            None if !self.queued_now => match self.began {
                Some(began) => {
                    self.queued_now = true;
                    began
                },
                None => return,
            },
            None => return,
        };
        let cost = presented - began;
        self.queue_cost = Some(cost);
        if self.slots.map_or(true, |slots| cost < slots.period * 3 / 4) {
            self.light.push(cost);
        }
        if self.first == Some(began) {
            self.first_cost = Some(cost);
        }
    }

    /// How long after its start a frame drawn at once after a rest is queued: the median of the
    /// last light frames, or at least that of the last first frames after a rest; else as long
    /// as the last frame or redraw took.
    fn expected_cost(&self) -> i64 {
        let steady = self.light.median(1).or(self.queue_cost).unwrap_or(self.cost);
        self.firsts.median(FIRSTS).map_or(steady, |first| first.max(steady))
    }

    /// A redraw begins at `time`.
    fn redraw_began(&mut self, time: i64) {
        self.began = Some(time);
        self.queued_now = false;
        if std::mem::take(&mut self.rested) {
            self.first = Some(time);
            self.first_cost = None;
            self.run = 0;
        }
        self.run = self.run.saturating_add(1);
        if self.run >= RUN {
            if let Some(cost) = self.first_cost.take() {
                self.firsts.push(cost);
                self.first = None;
            }
        }
    }

    /// Whether the vsync at `time` draws nothing for the frame drawn off a vsync.
    fn holds(&mut self, time: i64) -> bool {
        if self.lead == Lead::None {
            return false;
        }
        if let Some((queued, cost)) = self.told_queue(time) {
            // This vsync draws nothing while its frame would reach the display with the frame
            // drawn off a vsync, which then stands for it.
            let waited = match self.lead {
                Lead::Drawing(vsyncs) => vsyncs,
                _ => 0,
            };
            let hold = waited < LONGEST_WAIT && self.meets(queued, time, cost, QUEUED_MARGIN, 0);
            self.lead = if hold { Lead::Drawing(waited + 1) } else { Lead::None };
            return hold;
        }
        match self.lead {
            Lead::None => false,
            // The count keeps a redraw that never runs, as with no surface, from holding the
            // vsyncs for ever.
            Lead::Drawing(vsyncs) if vsyncs >= LONGEST_WAIT => {
                self.lead = Lead::None;
                false
            },
            // That frame stands for this vsync's, as it would take its latch or a later one: the
            // vsync after decides as below.
            Lead::Drawing(vsyncs) => {
                self.lead = Lead::Drawing(vsyncs + 1);
                true
            },
            // Estimated latches tell when the display takes frames, but a renderer that does not
            // tell when it queues may queue its frame well after the redraw ends (on another
            // thread), and a frame begun now then comes a latch after the frame drawn at once,
            // not with it. Holding back here would leave that refresh without a new frame.
            Lead::Queued(_) if self.estimated => {
                self.lead = Lead::None;
                false
            },
            Lead::Queued(queued) => {
                self.lead = Lead::None;
                let spread = self.slots.map_or(0, |slots| slots.spread);
                self.meets(queued, time, self.cost, self.margin, spread)
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Vsync {
    /// Redraw now, and keep receiving vsyncs.
    Draw,
    /// This vsync's frame was drawn ahead of it, or a frame drawn now stands for it: draw nothing
    /// now, and keep receiving vsyncs.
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
            skip: AtomicI64::new(0),
            presented: AtomicI64::new(NEVER),
            frames: Mutex::new(Frames {
                margin: MARGIN,
                slots: None,
                longest: 0,
                steady: false,
                began: None,
                ended: None,
                cost: 0,
                lead: Lead::None,
                estimated: false,
                queued: NEVER,
                queued_now: false,
                handed: None,
                queue_cost: None,
                at: 0,
                light: Costs::new(),
                firsts: Costs::new(),
                rested: true,
                first: None,
                first_cost: None,
                run: 0,
            }),
        }
    }

    /// Replaces [`MARGIN`], for comparing.
    pub(crate) fn set_margin(&self, margin: i64) {
        self.frames.lock().unwrap().margin = margin;
    }

    /// Tells that the system tells no latches: the vsync thread estimates them, or cannot.
    pub(crate) fn estimate_latches(&self) {
        self.frames.lock().unwrap().estimated = true;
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
        let mut frames = self.lock();
        if frames.slots.is_none() && !frames.estimated {
            // Not knowing the latches, take the frame drawn at once for the next vsync's: a hold
            // at worst, which is better than waiting for the vsync. Where latches are estimated,
            // the next vsync holds only while the frame drawn now is drawn, which needs none.
            drop(frames);
            return if self.request_now(true) { Asked::DrawNow } else { Asked::Wait };
        }
        self.requested.store(true, Ordering::SeqCst);
        let rested = !self.running.swap(true, Ordering::SeqCst);
        if rested && frames.may_draw_now(time) {
            self.requested.store(false, Ordering::SeqCst);
            frames.lead = Lead::Drawing(0);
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

    /// Whether the frame drawn now is the next vsync's, drawn early.
    pub(crate) fn drew_ahead(&self) -> bool {
        self.ahead.load(Ordering::SeqCst)
    }

    /// The vsync whose latch a frame drawn at once from `time` reaches, queued as long after
    /// `time` as the last frames were; it stands for that vsync's frame. `None` where the latches
    /// are not known, or the frame is drawn ahead.
    pub(crate) fn reached_vsync(&self, time: i64) -> Option<i64> {
        if self.drew_ahead() {
            return None;
        }
        let frames = self.lock();
        let slots = frames.slots?;
        let latches = slots.index(time + frames.expected_cost()).max(0);
        Some(frames.at + latches * slots.period)
    }

    pub(crate) fn running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Locks the frames, with the renderer's last queued frame read.
    fn lock(&self) -> std::sync::MutexGuard<'_, Frames> {
        let mut frames = self.frames.lock().unwrap();
        frames.read_queued(self.presented.load(Ordering::SeqCst));
        frames
    }

    /// A redraw begins at `time`.
    pub(crate) fn redraw_began(&self, time: i64) {
        self.lock().redraw_began(time);
    }

    /// The redraw ended at `time`. Its frame is queued, unless the renderer tells when it is.
    pub(crate) fn redraw_ended(&self, time: i64) {
        let mut frames = self.lock();
        let began = frames.began.take();
        if let Some(began) = began {
            frames.cost = time - began;
        }
        frames.ended = frames.ended.max(Some(time));
        if !frames.tells() {
            if let Lead::Drawing(_) = frames.lead {
                frames.lead = Lead::Queued(time);
            }
        }
        if !frames.queued_now {
            // The renderer queued the frame before it, if it ever will, before this one ended.
            frames.handed = began;
        }
    }

    /// The renderer queued a frame for the display at `time`, on any thread: during the redraw
    /// that drew it, or after it ended and before the next one ends. Never blocks.
    pub(crate) fn presented(&self, time: i64) {
        self.presented.store(time, Ordering::SeqCst);
    }

    /// The next vsync draws nothing, asked at `time`: a redraw asked for waits for the vsync after
    /// it. An app asks this when it shows its frame a refresh later than the frame's vsync gives
    /// it, as the next frame would otherwise be shown a refresh late too, and so every frame
    /// after it. A vsync more than a period after `time` does not skip: the callbacks rested in
    /// between.
    pub(crate) fn skip_next(&self, time: i64) {
        self.skip.store(time.max(1), Ordering::SeqCst);
    }

    /// Whether the vsync at `time` skips, as asked by [`Pacer::skip_next`].
    fn skips(&self, frames: &Frames, time: i64) -> bool {
        let asked = self.skip.swap(0, Ordering::SeqCst);
        // Without a known period, a vsync up to 50 ms on (20 Hz) is the next one.
        let period = if frames.longest > 0 { frames.longest } else { 50_000_000 };
        asked != 0 && time - asked <= period + period / 4
    }

    /// Called at the vsync at `time`, on the vsync thread only. `slots` is `None` where the
    /// system does not tell them and they are not estimated; [`DrawNow::Latch`] then acts as
    /// [`DrawNow::Ahead`], unless [`Pacer::estimate_latches`] was called.
    ///
    /// Under that rule the vsync after a frame drawn off a vsync draws nothing when its frame
    /// would reach the display at that frame's latch: the two would share a refresh, after which
    /// every frame waits a refresh in the queue. A vsync that comes while that frame is drawn
    /// leaves its frame to the frame's end. Every other vsync draws as without the rule.
    pub(crate) fn on_vsync(&self, slots: Option<Slots>, time: i64) -> Vsync {
        let mut frames = self.lock();
        frames.vsync(slots);
        frames.at = time;
        let skips = self.skips(&frames, time);
        if self.ahead.swap(false, Ordering::SeqCst) || frames.holds(time) || skips {
            // A request made since the frame drawn now, or since the skip, stays marked.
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
        frames.rested = true;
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
    fn a_frame_drawn_at_once_stands_for_the_vsync_whose_refresh_it_reaches() {
        assert_eq!(drawn_vsync(100, 8, 101, true), Some(108));
        assert_eq!(drawn_vsync(100, 8, 100, true), Some(108));
        assert_eq!(drawn_vsync(100, 8, 125, true), Some(132), "vsyncs that came while resting");
        // A phone at 120 Hz showed a frame drawn 2 ms after a vsync a refresh before the next
        // vsync's frame, so it stands for the vsync just past.
        assert_eq!(drawn_vsync(100, 8, 102, false), Some(100));
        assert_eq!(drawn_vsync(100, 8, 125, false), Some(124), "vsyncs that came while resting");
        assert_eq!(drawn_vsync(0, 8, 125, false), None);
        assert_eq!(drawn_vsync(100, 0, 125, true), None);
    }

    /// A phone at 120 Hz showed a frame drawn at once a refresh before the next vsync's frame
    /// when it was queued by the latch of the vsync just past, and with it when queued later.
    #[test]
    fn a_frame_drawn_at_once_stands_for_the_vsync_whose_latch_it_reaches() {
        let display = Display::steady(HZ_120, 8 * MS);
        let pacer = Pacer::new();
        assert_eq!(pacer.reached_vsync(0), None, "no latches known");
        // Frames queued 5 ms after their redraws begin, one 11 ms, then a rest.
        for vsync in 0..8 {
            pacer.request();
            assert_eq!(
                pacer.on_vsync(Some(display.slots(vsync)), display.time(vsync)),
                Vsync::Draw
            );
            let began = display.time(vsync);
            pacer.redraw_began(began);
            pacer.redraw_ended(began + MS);
            pacer.presented(began + if vsync == 3 { 11 } else { 5 } * MS);
        }
        assert_eq!(pacer.on_vsync(Some(display.slots(8)), display.time(8)), Vsync::Rest);
        let rested = display.time(200);
        assert_eq!(pacer.reached_vsync(rested + 2 * MS), Some(rested), "queued by its latch");
        assert_eq!(pacer.reached_vsync(rested + 4 * MS), Some(display.time(201)));
        for at in (0..2 * HZ_120).step_by(MS as usize / 4) {
            let time = rested + at;
            let vsync = display.slot(time + 5 * MS);
            assert_eq!(pacer.reached_vsync(time), Some(display.time(vsync)), "{at}");
        }
        assert!(pacer.request_now(true));
        assert_eq!(pacer.reached_vsync(rested), None, "drawn ahead, it is the next vsync's");
    }

    /// Draws a frame at `vsync`, begun 0.5 ms after it and queued `cost` ms after it began.
    fn draw(pacer: &Pacer, display: &Display, vsync: i64, cost: f64) {
        pacer.request();
        assert_eq!(pacer.on_vsync(Some(display.slots(vsync)), display.time(vsync)), Vsync::Draw);
        let began = display.time(vsync) + MS / 2;
        pacer.redraw_began(began);
        pacer.redraw_ended(began + MS);
        pacer.presented(began + (cost * MS as f64) as i64);
    }

    /// Recorded on a phone at 120 Hz, whose latches came 8.2 ms after its vsyncs: a settings
    /// screen opening queued its frames 6 to 9 ms after they began. After a rest, the first frame
    /// of a fling, begun 2.36 ms after a vsync, was queued 4.69 ms later, in time for that
    /// vsync's latch. The frames of the opening had placed it a refresh later.
    #[test]
    fn heavy_frames_do_not_count_for_a_frame_drawn_at_once() {
        const OPENING: [f64; 48] = [
            5.92, 5.45, 5.67, 6.80, 9.74, 8.89, 8.39, 8.40, 7.47, 8.71, 8.11, 7.35, 7.31, 7.15,
            7.62, 8.25, 8.61, 7.37, 8.44, 9.00, 8.27, 7.53, 6.09, 5.59, 16.31, 7.50, 7.86, 8.70,
            8.14, 7.16, 7.40, 7.66, 8.00, 7.77, 6.18, 7.77, 5.59, 6.93, 6.96, 8.30, 8.48, 8.89,
            8.51, 6.34, 6.69, 8.15, 7.36, 8.30,
        ];
        let display = Display::steady(HZ_120, 8_200_000);
        let pacer = Pacer::new();
        for (vsync, &cost) in (0..).zip(OPENING.iter()) {
            draw(&pacer, &display, vsync, cost);
        }
        let last = OPENING.len() as i64;
        assert_eq!(pacer.on_vsync(Some(display.slots(last)), display.time(last)), Vsync::Rest);
        let vsync = last + 200;
        let began = display.time(vsync) + 2_360_000;
        assert_eq!(display.slot(began + 4_690_000), vsync);
        assert_eq!(pacer.reached_vsync(began), Some(display.time(vsync)));
    }

    /// Recorded on the same phone: the first frame of each short fling after a rest was queued 7
    /// to 8 ms after it began, the frames after it about 6. Begun 1.46 ms after a vsync, it
    /// missed that vsync's latch, which the frames after the first had placed it in time for.
    #[test]
    fn a_frame_drawn_after_a_rest_takes_as_long_as_the_first_frames_before_it() {
        const STEADY: [f64; 8] = [5.35, 5.97, 5.93, 6.28, 5.25, 5.70, 6.05, 5.83];
        let display = Display::steady(HZ_120, 8_200_000);
        let pacer = Pacer::new();
        let mut vsync = 0;
        for first in [7.36, 7.01, 7.93, 7.13] {
            draw(&pacer, &display, vsync, first);
            for cost in STEADY.iter().chain(&STEADY) {
                vsync += 1;
                draw(&pacer, &display, vsync, *cost);
            }
            vsync += 1;
            assert_eq!(
                pacer.on_vsync(Some(display.slots(vsync)), display.time(vsync)),
                Vsync::Rest
            );
            vsync += 100;
        }
        let began = display.time(vsync) + 1_460_000;
        assert_eq!(display.slot(began + 7_360_000), vsync + 1);
        assert_eq!(pacer.reached_vsync(began), Some(display.time(vsync + 1)));
        // A lone redraw after a rest, as for a tap, does not count among them.
        for _ in 0..3 {
            draw(&pacer, &display, vsync, 1.0);
            vsync += 1;
            assert_eq!(
                pacer.on_vsync(Some(display.slots(vsync)), display.time(vsync)),
                Vsync::Rest
            );
            vsync += 100;
        }
        let began = display.time(vsync) + 1_460_000;
        assert_eq!(pacer.reached_vsync(began), Some(display.time(vsync + 1)));
    }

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
    fn a_skipped_vsync_draws_nothing_and_the_one_after_draws() {
        let pacer = Pacer::new();
        let display = Display::steady(HZ_120, 0);
        pacer.request();
        assert_eq!(pacer.on_vsync(Some(display.slots(0)), display.time(0)), Vsync::Draw);
        pacer.request();
        pacer.skip_next(display.time(0) + 5 * MS);
        assert_eq!(pacer.on_vsync(Some(display.slots(1)), display.time(1)), Vsync::Wait);
        assert!(pacer.running(), "the callbacks keep running for the request");
        assert_eq!(pacer.on_vsync(Some(display.slots(2)), display.time(2)), Vsync::Draw);
        pacer.request();
        assert_eq!(pacer.on_vsync(Some(display.slots(3)), display.time(3)), Vsync::Draw);
    }

    #[test]
    fn a_skip_asked_more_than_a_period_before_the_vsync_is_forgotten() {
        let pacer = Pacer::new();
        let display = Display::steady(HZ_120, 0);
        pacer.request();
        assert_eq!(pacer.on_vsync(Some(display.slots(0)), display.time(0)), Vsync::Draw);
        pacer.skip_next(display.time(0) + 5 * MS);
        pacer.request();
        // The vsync after the skip was asked comes three periods later: the callbacks rested.
        assert_eq!(pacer.on_vsync(Some(display.slots(3)), display.time(3)), Vsync::Draw);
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
        let slots = Some(Slots { deadline: 20 * MS, period: HZ_90, spread: 0 });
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
            let spread = if off == 0 { 0 } else { ESTIMATED };
            Slots { deadline: self.deadline(vsync) + off, period: self.rate(vsync).period, spread }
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
        /// How long after its redraw ends the GPU finishes a frame, which the display needs.
        gpu: i64,
        /// The renderer tells the pacer when it queues each frame, at `gpu` after its redraw.
        tells: bool,
        /// How long after it is queued the display can take a frame.
        tail: i64,
        /// When the frames not told yet are queued.
        untold: std::collections::VecDeque<i64>,
        /// When the last frame was queued.
        last: i64,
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
                self.pacer.redraw_began(time);
                // Before it ends the redraw waits for the frame before to be queued, as iced's
                // does for its raster thread.
                self.ends = Some((time + self.cost).max(self.last));
                if self.animates {
                    self.ask(time);
                }
            }
        }

        /// Ends the frames, and tells those queued, due by `time`, in order.
        fn run_to(&mut self, time: i64) {
            loop {
                let end = self.ends.filter(|&end| end <= time);
                let told = self.untold.front().copied().filter(|&told| told <= time);
                match (end, told) {
                    (Some(end), Some(told)) if told <= end => self.tell(),
                    (Some(end), _) => self.end(end),
                    (None, Some(_)) => self.tell(),
                    (None, None) => break,
                }
            }
        }

        fn tell(&mut self) {
            let time = self.untold.pop_front().unwrap();
            self.pacer.presented(time);
        }

        fn end(&mut self, time: i64) {
            self.ends = None;
            self.last = time + self.gpu;
            self.queued.push(self.last + self.tail);
            if self.tells {
                self.untold.push_back(self.last);
                // A renderer that queues on the redraw's thread tells before the redraw ends.
                if self.gpu == 0 {
                    self.tell();
                }
            }
            self.pacer.redraw_ended(time);
            if std::mem::take(&mut self.moved) {
                self.ask(time);
            }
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
                let mut slots = self.known.map(|off| self.display.slots_off(vsync, off));
                // Estimated latches are only known to be within the spread, even when right.
                if self.pacer.frames.lock().unwrap().estimated {
                    slots = slots.map(|slots| Slots { spread: ESTIMATED, ..slots });
                }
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
        touch_late(rule, display, at, cost, source, known, 0)
    }

    /// Returns when the display can take each frame: `gpu` after it was queued.
    fn touch_late(
        rule: DrawNow,
        display: Display,
        at: i64,
        cost: i64,
        source: Source,
        known: Option<i64>,
        gpu: i64,
    ) -> Vec<i64> {
        let renderer = Renderer { gpu, tells: false, tail: 0 };
        touch_on(Pacer::new(), rule, display, at, cost, source, known, renderer)
    }

    /// When a renderer queues its frames, `gpu` after their redraws end, and whether it tells.
    #[derive(Debug, Clone, Copy)]
    struct Renderer {
        gpu: i64,
        tells: bool,
        /// How long after a frame is queued the display can take it.
        tail: i64,
    }

    #[allow(clippy::too_many_arguments)]
    fn touch_on(
        pacer: Pacer,
        rule: DrawNow,
        display: Display,
        at: i64,
        cost: i64,
        source: Source,
        known: Option<i64>,
        renderer: Renderer,
    ) -> Vec<i64> {
        let Renderer { gpu, tells, tail } = renderer;
        let mut main = Main {
            pacer: &pacer,
            rule,
            display,
            known,
            cost,
            gpu,
            tells,
            tail,
            untold: Default::default(),
            last: i64::MIN,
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
                        let ahead = touch(DrawNow::Ahead, display, at, cost, source);
                        if queued[0] > display.time(1) {
                            // Vsync 1 came while the first frame was drawn, which stands for it.
                            let ahead = display.shown(&ahead);
                            let held = !a_frame_in_every_refresh(&ahead);
                            assert!(a_frame_in_every_refresh(&shown) || held, "a hold: {case}");
                        } else if !too_close_to_call(display, queued[0]) {
                            // So close to a latch, the first frame is taken to miss it.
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

    /// From vsync 2 on, a touch draws its frames when waiting for the vsync draws them, light
    /// or heavy: frames that take up to a refresh lose no more refreshes, and show no older
    /// content.
    #[test]
    fn after_its_first_frames_a_touch_draws_as_waiting_for_the_vsync_does() {
        for display in DISPLAYS {
            let period = display.rate(1).period;
            let heavy = [period - MARGIN - MS, period - MARGIN, period - MARGIN / 2, period - 1];
            for cost in [2 * MS, period / 2].into_iter().chain(heavy) {
                for at in across_a_refresh(display, 10) {
                    for source in [Source::Frames, Source::Moves(4 * MS)] {
                        let later = |queued: Vec<i64>| -> Vec<i64> {
                            queued.into_iter().filter(|&time| time > display.time(2)).collect()
                        };
                        let latch = touch(DrawNow::Latch, display, at, cost, source);
                        let off = touch(DrawNow::Off, display, at, cost, source);
                        let case = format!("{display:?} {source:?}, cost {cost}, at {at}");
                        assert!(display.waiting(&latch) <= display.waiting(&off), "{case}");
                        assert_eq!(later(latch), later(off), "{case}");
                    }
                }
            }
        }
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

    /// Vsync 1 comes before the display takes the frame drawn now. A slow frame drawn at it
    /// reaches the next latch, so vsync 1 draws; a fast one would reach the same latch, so it
    /// draws nothing. Either way the frames after are drawn at their vsyncs.
    #[test]
    fn a_vsync_before_the_latch_of_a_frame_drawn_now_draws_unless_it_would_share_it() {
        let display = Display::steady(HZ_90, HZ_90 * 16 / 10);
        assert!(display.deadline(0) > display.time(1));
        for source in [Source::Frames, Source::Moves(3 * MS)] {
            let queued = touch(DrawNow::Latch, display, MS, 8 * MS, source);
            assert!(queued[0] < display.time(1));
            assert_eq!(display.slot(queued[0]), 0);
            assert_eq!(display.shown(&queued)[..3], [0, 1, 2], "{source:?}");
            let drawn_at = |vsync| display.time(vsync) + 8 * MS;
            assert_eq!(queued[1..4], [drawn_at(1), drawn_at(2), drawn_at(3)], "{source:?}");

            let ahead = touch(DrawNow::Ahead, display, MS, 8 * MS, source);
            assert_eq!(display.shown(&ahead)[..2], [0, 2], "{source:?}");

            let queued = touch(DrawNow::Latch, display, 6 * MS, 2 * MS, source);
            assert_eq!(display.shown(&queued)[..3], [0, 1, 2], "{source:?}");
            let drawn_at = |vsync| display.time(vsync) + 2 * MS;
            assert_eq!(queued[1..3], [drawn_at(2), drawn_at(3)], "vsync 1 draws nothing");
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

    /// Latches estimated from the display's vsync offsets, before the frame timeline, or none:
    /// the vsync after a frame drawn at once draws nothing while that frame is drawn, as when it
    /// stands for that vsync's, and otherwise draws, as when a second frame may follow it. (A
    /// finger's moves can differ later: a move after a rest waits for the last frame's latch.)
    #[test]
    fn estimated_latches_hold_a_vsync_only_while_the_frame_drawn_at_once_is_drawn() {
        for display in DISPLAYS {
            for known in [Some(-MS), Some(MS), Some(ESTIMATED), None] {
                for at in across_a_refresh(display, 20) {
                    for cost in [2 * MS, 5 * MS] {
                        for source in [Source::Frames] {
                            let pacer = Pacer::new();
                            pacer.estimate_latches();
                            let queued = touch_on(
                                pacer,
                                DrawNow::Latch,
                                display,
                                at,
                                cost,
                                source,
                                known,
                                Renderer { gpu: 0, tells: false, tail: 0 },
                            );
                            let drawing = display.time(0) + at + cost > display.time(1);
                            let rule = if drawing { DrawNow::Ahead } else { DrawNow::Extra };
                            let like = touch_with(rule, display, at, cost, source, known);
                            assert_eq!(queued, like, "{display:?} {known:?}, cost {cost}, at {at}");
                        }
                    }
                }
            }
        }
    }

    /// A display that takes frames 17.2 ms before the vsync it shows them at, and so 6.1 ms after
    /// each 90 Hz frame time, as a 90 Hz Android 12 phone told by its vsync offsets.
    const LATE_LATCH_90: Display = Display::steady(HZ_90, HZ_90 + 6_111_111);
    const LATE_LATCH_60: Display = Display::steady(HZ_60, HZ_60 + 555_556);

    /// A renderer that queues each frame on its own thread, 5 to 8.5 ms after the redraw ends, as
    /// on that phone, but does not tell when, so a frame begun at a vsync misses the latch 6.1 ms
    /// after it: with estimated latches, a frame drawn at once and ended before the next vsync
    /// leaves no refresh without a new frame, and one in time for that latch queues no deeper.
    /// Frames drawn at once that queue later share a latch with the next vsync's in a third of
    /// these touches at 60 Hz: telling when frames are queued avoids that (see below).
    #[test]
    fn estimated_latches_leave_no_refresh_without_a_frame_when_frames_queue_late() {
        let (mut holds, mut ahead_holds) = (0, 0);
        for display in [LATE_LATCH_90, LATE_LATCH_60] {
            for lag in [5 * MS, 6 * MS, 8 * MS + MS / 2] {
                for cost in [2 * MS, 3 * MS, 5 * MS] {
                    for (at, source) in across_a_refresh(display, 40)
                        .flat_map(|at| [(at, Source::Frames), (at, Source::Moves(4 * MS))])
                    {
                        let known = Some(ESTIMATED);
                        let queued =
                            touch_late(DrawNow::Latch, display, at, cost, source, known, lag);
                        let shown = display.shown(&queued);
                        let case =
                            format!("{display:?} lag {lag}, cost {cost}, at {at}: {shown:?}");
                        let ended = display.time(0) + at + cost < display.time(1);
                        // A move just after the next vsync waits for the one after, whatever the
                        // rule.
                        if ended && source == Source::Frames {
                            assert!(a_frame_in_every_refresh(&shown), "a hold: {case}");
                        }
                        if ended && display.slot(queued[0]) == 0 {
                            assert!(!display.queues_deeper(&queued), "a frame waits: {case}");
                        }
                        holds += usize::from(!a_frame_in_every_refresh(&shown));
                        let ahead =
                            touch_late(DrawNow::Ahead, display, at, cost, source, known, lag);
                        ahead_holds +=
                            usize::from(!a_frame_in_every_refresh(&display.shown(&ahead)));
                    }
                }
            }
        }
        assert!(holds * 4 < ahead_holds, "{holds} holds, {ahead_holds} drawn ahead");
    }

    /// How a renderer on its own thread, as on the 90 Hz Android 12 phone, queues frames: 5 to
    /// 8.5 ms after their redraws end, and the display can take them 0.5 ms later (that phone's
    /// compositor missed 4 of the 11 frames queued less than 1 ms before it woke).
    const RASTER: [Renderer; 3] = [
        Renderer { gpu: 5 * MS, tells: true, tail: MS / 2 },
        Renderer { gpu: 6 * MS, tells: true, tail: MS / 2 },
        Renderer { gpu: 8 * MS + MS / 2, tells: true, tail: MS / 2 },
    ];

    /// How many touches, of how many, leave a refresh without a new frame, and the first that
    /// queues a frame a refresh deeper.
    fn late_touches(
        rule: DrawNow,
        display: Display,
        renderers: &[Renderer],
        off: i64,
    ) -> (usize, usize, Option<String>) {
        let (mut touches, mut holds, mut deeper) = (0, 0, None);
        for &renderer in renderers {
            for cost in [2 * MS, 3 * MS, 5 * MS] {
                for (at, source) in across_a_refresh(display, 40)
                    .flat_map(|at| [(at, Source::Frames), (at, Source::Moves(4 * MS))])
                {
                    let pacer = Pacer::new();
                    pacer.estimate_latches();
                    if renderer.tells {
                        // It told of the frames long before.
                        pacer.presented(-1000 * MS);
                    }
                    let known = Some(off);
                    let queued = touch_on(pacer, rule, display, at, cost, source, known, renderer);
                    let shown = display.shown(&queued);
                    touches += 1;
                    holds += usize::from(!a_frame_in_every_refresh(&shown));
                    if deeper.is_none() && display.queues_deeper(&queued) {
                        deeper = Some(format!("{renderer:?} {source:?}, cost {cost}, at {at}"));
                    }
                }
            }
        }
        (holds, touches, deeper)
    }

    /// With the renderer telling when it queues each frame, a touch at 60 or 90 Hz on that phone
    /// queues no frame deeper, and leaves a refresh without a new frame only where its first
    /// frame is queued so close to the latch that the display might miss it.
    #[test]
    fn told_queue_times_queue_no_deeper_and_almost_never_leave_a_refresh_without_a_frame() {
        let untold = RASTER.map(|renderer| Renderer { tells: false, ..renderer });
        for display in [LATE_LATCH_60, LATE_LATCH_90] {
            let (holds, touches, deeper) = late_touches(DrawNow::Latch, display, &RASTER, 0);
            assert_eq!(deeper, None, "{display:?}");
            assert!(holds * 20 < touches, "{display:?}: {holds} holds in {touches} touches");
            // So the counts can see both: not told, a third queue deeper at 60 Hz, and drawn
            // ahead, most leave a refresh without a new frame.
            let (_, _, deeper) = late_touches(DrawNow::Latch, display, &untold, 0);
            assert!(deeper.is_some(), "{display:?}");
            let (ahead, ..) = late_touches(DrawNow::Ahead, display, &untold, 0);
            assert!(holds * 8 < ahead, "{display:?}: {holds} holds, {ahead} drawn ahead");
        }
    }

    /// Latches estimated up to [`ESTIMATED`] earlier than the display's, or half a millisecond
    /// later, still queue no frame deeper: unsure, a vsync draws nothing.
    #[test]
    fn told_queue_times_queue_no_deeper_with_the_estimate_off() {
        for display in [LATE_LATCH_60, LATE_LATCH_90] {
            for off in [-ESTIMATED, -MS, -MS / 2, MS / 2] {
                let (_, _, deeper) = late_touches(DrawNow::Latch, display, &RASTER, off);
                assert_eq!(deeper, None, "{display:?}, latches estimated {off} late");
            }
        }
    }

    /// A renderer that queues its frames in the redraw, and tells, paces as well.
    #[test]
    fn a_renderer_that_queues_in_the_redraw_may_tell_too() {
        for display in [LATE_LATCH_60, LATE_LATCH_90] {
            let renderer = [Renderer { gpu: 0, tells: true, tail: MS / 2 }];
            let (holds, touches, deeper) = late_touches(DrawNow::Latch, display, &renderer, 0);
            assert_eq!(deeper, None, "{display:?}");
            assert!(holds * 16 < touches, "{display:?}: {holds} holds in {touches} touches");
        }
    }

    /// The frame timeline tells the latches, and the frame's queue time changes nothing there.
    #[test]
    fn with_the_frame_timeline_a_renderer_that_tells_changes_nothing() {
        for display in DISPLAYS {
            for at in across_a_refresh(display, 10) {
                for gpu in [0, MARGIN * 3 / 4, 6 * MS] {
                    for source in [Source::Frames, Source::Moves(4 * MS)] {
                        let renderer = Renderer { gpu, tells: true, tail: 0 };
                        let pacer = Pacer::new();
                        pacer.presented(-1000 * MS);
                        let rule = DrawNow::Latch;
                        let told =
                            touch_on(pacer, rule, display, at, 2 * MS, source, Some(0), renderer);
                        let untold = touch_late(rule, display, at, 2 * MS, source, Some(0), gpu);
                        assert_eq!(told, untold, "{display:?} {source:?}, gpu {gpu}, at {at}");
                    }
                }
            }
        }
    }

    /// With the frame timeline, frames count as queued when their redraws end, as before
    /// renderers told when they queue them.
    #[test]
    fn with_the_frame_timeline_a_frame_counts_as_queued_when_its_redraw_ends() {
        let display = Display::steady(HZ_90, HZ_90);
        let pacer = Pacer::new();
        pacer.presented(-1000 * MS);
        let on_vsync = |vsync: i64| pacer.on_vsync(Some(display.slots(vsync)), display.time(vsync));
        pacer.request();
        assert_eq!(on_vsync(0), Vsync::Draw);
        pacer.redraw_began(0);
        pacer.redraw_ended(MS);
        // Queued just before vsync 0's latch.
        pacer.presented(display.deadline(0) - MS / 2);
        assert_eq!(on_vsync(1), Vsync::Rest);
        assert_eq!(pacer.ask(DrawNow::Latch, display.time(1) + MS), Asked::DrawNow);
    }

    /// Each frame's queue time counts from its own redraw's start, also when the next redraw
    /// began before it was queued.
    #[test]
    fn a_frame_queued_after_the_next_redraw_began_is_timed_from_its_own() {
        let pacer = Pacer::new();
        pacer.estimate_latches();
        pacer.presented(0);
        pacer.redraw_began(10 * MS);
        pacer.redraw_ended(12 * MS);
        pacer.redraw_began(15 * MS);
        pacer.presented(17 * MS);
        pacer.redraw_ended(22 * MS);
        assert_eq!(pacer.lock().queue_cost, Some(7 * MS));
        pacer.presented(31 * MS);
        assert_eq!(pacer.lock().queue_cost, Some(16 * MS));
        // Queued in its redraw.
        pacer.redraw_began(40 * MS);
        pacer.presented(41 * MS);
        pacer.redraw_ended(42 * MS);
        assert_eq!(pacer.lock().queue_cost, Some(MS));
        assert_eq!(pacer.lock().handed, None);
    }

    /// A frame drawn at once and not queued by the next vsync, though the last took less, is
    /// queued after it: the vsync's frame would share its latch, so the vsync draws nothing.
    #[test]
    fn a_frame_queued_later_than_the_last_is_not_taken_for_queued_before_now() {
        let display = LATE_LATCH_90;
        let pacer = Pacer::new();
        pacer.estimate_latches();
        pacer.presented(-1000 * MS);
        let on_vsync =
            |vsync: i64| pacer.on_vsync(Some(display.slots_off(vsync, 0)), display.time(vsync));
        pacer.request();
        assert_eq!(on_vsync(0), Vsync::Draw);
        pacer.redraw_began(0);
        pacer.redraw_ended(MS);
        pacer.presented(4 * MS);
        assert_eq!(on_vsync(1), Vsync::Rest);
        let now = display.time(1) + MS / 2;
        assert_eq!(pacer.ask(DrawNow::Latch, now), Asked::DrawNow);
        pacer.redraw_began(now);
        pacer.redraw_ended(now + MS);
        pacer.request();
        // Expected 4 ms after it began, in time for the latch 6.1 ms after vsync 1, but still
        // not queued at vsync 2.
        assert_eq!(on_vsync(2), Vsync::Wait);
    }

    #[test]
    fn a_frame_drawn_now_never_queued_does_not_hold_the_vsyncs_for_ever() {
        let display = LATE_LATCH_90;
        let pacer = Pacer::new();
        pacer.estimate_latches();
        pacer.presented(-1000 * MS);
        let slots = |vsync| Some(display.slots_off(vsync, ESTIMATED));
        let on_vsync = |vsync: i64| pacer.on_vsync(slots(vsync), display.time(vsync));
        pacer.request();
        assert_eq!(on_vsync(0), Vsync::Draw);
        assert_eq!(on_vsync(1), Vsync::Rest);
        assert_eq!(pacer.ask(DrawNow::Latch, display.time(1) + MS), Asked::DrawNow);
        pacer.redraw_began(display.time(1) + MS);
        pacer.redraw_ended(display.time(1) + 2 * MS);
        assert_eq!(pacer.ask(DrawNow::Latch, display.time(1) + 3 * MS), Asked::Wait);
        // Far past the cap, so a hold that never lets go counts above it.
        let waits = (2..40).take_while(|&v| on_vsync(v) == Vsync::Wait);
        assert!(waits.count() <= usize::from(LONGEST_WAIT));
        assert!(!pacer.stranded());
    }
    /// A pacer with the estimate on and a renderer that tells, after the draw of vsync 0.
    fn told_pacer() -> Pacer {
        let pacer = Pacer::new();
        pacer.estimate_latches();
        pacer.presented(-1000 * MS);
        pacer.request();
        let slots = Some(LATE_LATCH_90.slots_off(0, ESTIMATED));
        assert_eq!(pacer.on_vsync(slots, 0), Vsync::Draw);
        pacer
    }

    /// The vsync after, with no slots (the estimate dropped): nothing to draw.
    fn lose_slots(pacer: &Pacer) {
        assert_eq!(pacer.on_vsync(None, HZ_90), Vsync::Rest);
    }

    /// Without slots a frame is drawn at once a margin after the last frame was queued, which may
    /// be after its redraw ended.
    #[test]
    fn without_slots_a_frame_drawn_now_waits_for_the_last_frame_queued() {
        let pacer = told_pacer();
        pacer.redraw_began(0);
        pacer.redraw_ended(MS);
        pacer.presented(20 * MS);
        lose_slots(&pacer);
        // The redraw ended at 1 ms but the frame was queued at 20 ms: 25 ms is too soon.
        assert_eq!(pacer.ask(DrawNow::Latch, 25 * MS), Asked::Wake);
    }

    /// A redraw that ends before the frame of the one before it was queued does not take back
    /// when that frame was queued.
    #[test]
    fn a_redraw_ending_before_an_earlier_frame_was_queued_does_not_move_the_last_back() {
        let pacer = told_pacer();
        pacer.redraw_began(0);
        pacer.redraw_ended(MS);
        pacer.presented(20 * MS);
        pacer.redraw_began(15 * MS);
        pacer.redraw_ended(18 * MS);
        lose_slots(&pacer);
        assert_eq!(pacer.ask(DrawNow::Latch, 33 * MS), Asked::Wake);
    }

    /// Without slots the told queue time gives no latch to compare with: only the redraws' ends
    /// and queue times, as without telling, decide.
    #[test]
    fn without_slots_the_told_queue_time_does_not_decide() {
        let pacer = told_pacer();
        pacer.redraw_began(0);
        pacer.redraw_ended(MS);
        pacer.presented(5 * MS);
        lose_slots(&pacer);
        assert_eq!(pacer.ask(DrawNow::Latch, 12 * MS), Asked::Wake);
    }

    /// Estimated latches may come up to [`ESTIMATED`] later than estimated: a redraw asked for
    /// while the last frame may not be taken yet waits for its vsync.
    #[test]
    fn with_estimated_latches_a_redraw_waits_while_the_last_frame_may_not_be_taken() {
        for (spread, asked) in [(0, Asked::DrawNow), (ESTIMATED, Asked::Wake)] {
            let pacer = Pacer::new();
            let slots = |vsync: i64| Slots { deadline: vsync + 10 * MS, period: HZ_90, spread };
            assert!(pacer.request());
            assert_eq!(pacer.on_vsync(Some(slots(0)), 0), Vsync::Draw);
            pacer.redraw_began(MS);
            // Queued 3 ms before the latch at 10 ms: in time, give or take the estimate's spread.
            pacer.redraw_ended(7 * MS);
            assert_eq!(pacer.on_vsync(Some(slots(HZ_90)), HZ_90), Vsync::Rest);
            assert_eq!(pacer.ask(DrawNow::Latch, 15 * MS), asked, "spread {spread}");
        }
    }

    /// One late callback leaves a gap of two periods, which keeps the estimate; a refresh rate
    /// switch leaves every gap off the period, which drops it.
    #[test]
    fn only_two_gaps_in_a_row_off_the_period_drop_the_estimate() {
        let mut gaps = Gaps::default();
        assert!(!gaps.switched(HZ_90, HZ_90));
        assert!(!gaps.switched(HZ_90, 2 * HZ_90), "one late callback");
        assert!(!gaps.switched(HZ_90, HZ_90));
        assert!(!gaps.switched(HZ_90, HZ_60));
        assert!(gaps.switched(HZ_90, HZ_60), "switched to 60 Hz");
        assert!(!gaps.switched(HZ_90, HZ_60), "dropped once, then read again");
        let mut gaps = Gaps::default();
        assert!(!gaps.switched(HZ_60, HZ_90 + MS / 2));
        assert!(gaps.switched(HZ_60, HZ_90 - MS / 2), "switched to 90 Hz");
    }

    /// The GPU finishes each frame a while after its redraw ends, which the pacer does not know:
    /// within the margin, no frame waits a refresh in the queue, with latches told.
    #[test]
    fn frames_the_gpu_finishes_late_queue_no_deeper() {
        for display in DISPLAYS {
            for known in [Some(0)] {
                for at in across_a_refresh(display, 20) {
                    for cost in [2 * MS, 5 * MS] {
                        for source in [Source::Frames, Source::Moves(4 * MS)] {
                            let gpu = MARGIN * 3 / 4;
                            let queued =
                                touch_late(DrawNow::Latch, display, at, cost, source, known, gpu);
                            let case = format!(
                                "{display:?} {known:?} {source:?}, cost {cost}, at {at}: {:?}",
                                display.shown(&queued)
                            );
                            assert!(!display.queues_deeper(&queued), "{case}");
                        }
                    }
                }
            }
        }
    }

    /// The frame pacing library's reading: the display tells its presentation deadline as
    /// `period - compositor offset + 1 ms`, and the compositor takes frames at its offset after
    /// the display's vsync, which comes `app offset` before the frame time.
    #[test]
    fn latches_from_the_display_offsets_match_the_frame_pacing_library() {
        let period = |rate: f32| (1e9 / rate as f64) as i64;
        // Refresh rate, app offset, compositor offset, and the latch after each frame time.
        let phones = [
            (60.0, MS, 6 * MS, 5 * MS),
            (90.0, 2 * MS, MS, period(90.0) - MS),
            (120.0, MS / 2, -MS, period(120.0) - 3 * MS / 2),
            (120.0, 0, 0, period(120.0)),
            (60.0, -2 * MS, 4 * MS, 6 * MS),
            // An Android 12 phone with fixed work durations (app 17.2 ms, compositor 15.1 ms).
            (90.0, MS, 7_111_111, 6_111_111),
            (60.0, MS, 1_555_556, 555_556),
        ];
        for (rate, app, compositor, latch) in phones {
            let deadline = period(rate) - compositor + MS;
            let slots = Slots::from_display(rate, app, deadline);
            let case = format!("{rate} Hz, app {app}, compositor {compositor}");
            assert_eq!(slots.map(|slots| slots.deadline), Some(latch), "{case}");
            assert_eq!(slots.map(|slots| slots.period), Some(period(rate)), "{case}");
            assert_eq!(slots.map(|slots| slots.spread), Some(ESTIMATED), "{case}");
        }
        assert_eq!(Slots::from_display(0.0, 0, 5 * MS), None);
        assert_eq!(Slots::from_display(60.0, 0, 0), None);
        assert_eq!(Slots::from_display(60.0, 0, 2 * HZ_60 + 1), None);
        assert_eq!(Slots::from_display(60.0, HZ_60, 5 * MS), None);
    }

    #[test]
    fn a_period_changes_when_the_refresh_rate_does() {
        assert!(near_period(HZ_90, HZ_90 + MS));
        assert!(!near_period(HZ_90, HZ_120));
        assert!(!near_period(HZ_90, HZ_60));
        assert!(!near_period(HZ_120, HZ_90));
    }

    #[test]
    fn a_redraw_asked_for_before_the_last_frame_is_taken_waits_for_its_vsync() {
        let display = Display::steady(HZ_90, HZ_90);
        let pacer = Pacer::new();
        pacer.request();
        assert_eq!(pacer.on_vsync(Some(display.slots(0)), 0), Vsync::Draw);
        pacer.redraw_began(0);
        // Queued too close to vsync 0's deadline to be sure it made it.
        pacer.redraw_ended(10 * MS);
        assert_eq!(pacer.on_vsync(Some(display.slots(1)), display.time(1)), Vsync::Rest);
        assert_eq!(pacer.ask(DrawNow::Latch, 12 * MS), Asked::Wake, "it may share vsync 1's latch");
        assert_eq!(pacer.on_vsync(Some(display.slots(2)), display.time(2)), Vsync::Draw);
        pacer.redraw_began(display.time(2));
        pacer.redraw_ended(display.time(2) + MS);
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
        }
        assert_eq!(on_vsync(8), Vsync::Draw);
        assert_eq!(on_vsync(9), Vsync::Rest);
    }
}
