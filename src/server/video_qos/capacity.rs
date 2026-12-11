//! How far the bitrate comes down, and how it climbs back, from what the path was measured to
//! carry.
//!
//! The controller in the parent module decides *when* the bitrate has to come down: two bad
//! probe replies in a row. How far, and how it comes back, it takes from tables written for
//! targets of a few Mbps: five to fifty percent down, 150 kbps up every three seconds. With a
//! target of 13 or 20 Mbps on a path that carries 8, that is many seconds of queue on the way
//! down and minutes on the way up.
//!
//! The probe travels in the stream the video travels in, in order. So the bytes written between
//! two probes arrive between the two probes, and the viewer has only to say *when* each probe
//! reached it: those bytes over that time is the rate the path delivered them at. While a queue
//! stands in the path, that rate is what the path carries.
//!
//! Two things more are needed to trust it. A pause in the path makes replies late too, and then
//! the path catches up: in the interval after it delivers more than was sent into it. A path
//! that is full delivers less than was sent in every interval, so that is what is asked for; or
//! that it did so in one interval and the replies were late at both ends of the next, in which
//! less may have been sent (the frame rate is braked on the first late reply, and a hardware
//! encoder sends less for it) while the queue stood all through. And a screen that hardly
//! changes sends little, and little arrives; that says nothing of the path. The samples count
//! when the encoder was putting out something like its bitrate, or when the video loop was
//! waiting for its frames to be taken: a connection whose send is held up takes no frame, so
//! once the send buffers are full the encoder is slowed to the pace of the path, sent and
//! delivered are the same again, and only that wait still says the path is full.
//!
//! Then the stream goes below what the path carried in one step: well below at first, until a
//! reply comes back clean and the queue is sent, then just below. That level is remembered as a
//! ceiling, in kbps of real output, which is a property of the path and not of an encoder or a
//! resolution. The way back is fast up to it, and past it only by small steps after a wait that
//! grows each time it is met again.
//!
//! What a ceiling comes to as a ratio depends on what the encoder really puts out. A software
//! encoder keeps to its bitrate over time, by leaving frames out when the picture cannot be
//! made small enough, so that single seconds of it are far over and far under: it is taken at
//! its bitrate. A hardware encoder's rate control is set for thirty frames a second, and its
//! output goes with the frame rate: twice its bitrate at sixty. That is measured, by the frame.
//!
//! An encoder that takes a new bitrate only by being created again (VAAPI) is brought down by
//! being created again, which takes a tenth of a second: straight to where the stream settles,
//! and tried higher again after a wait.
//!
//! Without such a sample nothing here acts and the parent's tables stand as they were: a viewer
//! from before the field, more than one viewer, more than one display. The one exception is a
//! target above the presets, which is climbed to and not jumped to, and climbed back to faster
//! than the table's 150 kbps, whoever watches.

use super::*;

/// A session whose target is above this starts here and climbs: it is what the best preset asks
/// for, so a weak path starts no worse than it did before targets went up.
pub(super) const START_RATIO: f32 = BR_BEST;
/// One step of that climb, a second apart.
const START_STEP: f32 = 1.5;
const START_STEP_EVERY: Duration = Duration::from_secs(1);
/// The climb goes on while replies come back this soon above the baseline.
const CLEAN_REPLY_MS: u32 = 50;
/// A screen that changed: this many frames encoded in the second.
const CHANGING_FRAMES: usize = 2;
// Fork: a recent software VBR cut may be tried back once, with the ceiling kept for rollback.
const RECOVER_FOR: Duration = Duration::from_secs(25);
const RECOVER_COOLDOWN: Duration = Duration::from_secs(60);
const RECOVER_AFTER_CUT: Duration = Duration::from_secs(2);
/// Fork: the rate callback comes a little more or less than a second apart.
const RECOVER_STEP_SLACK: Duration = Duration::from_millis(100);

/// The delivery rate is taken over this many probe intervals together. A full path falls short
/// in each of them; after a pause the interval of catching up does not. And on a path that
/// loses packets the probes are held back with the stream until what was lost is sent again, so
/// that one interval reads too long and the next too short: together they read right.
const SAMPLES: usize = 2;
/// One interval more is kept, to know of a path that fell short and has had a queue since: the
/// cut may come a second or two after the frame rate was braked.
const SAMPLES_KEPT: usize = SAMPLES + 1;
/// Those are intervals of this or more: what went between probes sent sooner after each other
/// is taken together until it comes to this. When a probe went out a second after the last at
/// the soonest, an interval was no shorter, and that is what `KEPT_UP` and the rest are margins
/// of: half a second is timed twice as roughly by the same jitter.
const MEASURED_OVER: Duration = Duration::from_millis(900);
/// What comes between probes is kept as far back as makes `SAMPLES_KEPT` such intervals, however
/// long ago it came, and no more of it than this, whatever a peer sends.
const MOST_DELIVERIES_KEPT: usize = 16;
/// A viewer that says when the probes reach it is sent one this often, whether the one before
/// is answered or not: on a path that fills, a probe waits behind the queue, and one sent only
/// when the last is back comes seconds apart just when the path is to be measured.
pub const PROBE_EVERY: Duration = Duration::from_millis(500);
/// The deliveries confirm congestion by themselves, without the late replies the parent counts
/// (a second apart at the least, and each behind the queue), when the path fell short in each of
/// the last `SAMPLES` intervals, each probe that closed one met a queue, and the last a queue of
/// this much: a path that paused delivers more than is sent in the interval after, one that
/// carries less than is sent does not.
const CONFIRMING_QUEUE_MS: u32 = 400;
/// And it delivered at about the same rate in each of them, the least this share of the most:
/// that rate is then what the path carries. A pause in one of them, or a probe held back for
/// what was lost before it, reads as one rate far from the other, and says nothing so soon.
const SAME_RATE: f32 = 0.8;
/// And no more than this share of what was sent into it, in each: half a second is timed to a
/// few hundredths by the probes' own jitter, and a path short by less fills slowly, which the
/// parent's late replies are in time for.
const CLEARLY_SHORT: f32 = 0.9;
/// A sample older than this says nothing of now.
const SAMPLE_AGE: Duration = Duration::from_secs(3);
/// The path kept up in an interval: it delivered this share of what was sent into it, or more.
/// The two are counted between the same probes; what is left is the probes' own jitter.
const KEPT_UP: f32 = 0.97;
/// The encoder was at work: it put out this share of its nominal bitrate or more.
const AT_WORK: f32 = 0.5;
/// The video loop waited this share of its time for its frames to be taken: the send is held up.
const HELD_UP_SHARE: f32 = 0.3;
/// An interval that took less than this to arrive is too short to time: its bytes over its time
/// is not taken for what the path carries.
const TIMED: Duration = Duration::from_millis(100);

/// After a cut the stream first keeps well below what the path carried, until the queue that
/// built up on the way is sent: low enough to send it in about this long, but between a quarter
/// and half of what the path carries. At half, a queue is sent in twice its length.
const DRAIN_IN: Duration = Duration::from_secs(6);
const DEEPEST_DRAIN: f32 = 0.25;
const DRAIN: f32 = 0.5;
/// How long that takes is reckoned from the queue the last reply showed, which is less than
/// there is by the time it is acted on: the stream stays low until a reply comes back clean, or
/// this long at the most.
const SHORTEST_DRAIN: Duration = Duration::from_secs(1);
const LONGEST_DRAIN: Duration = Duration::from_secs(30);
/// Then this far below it.
const BELOW_CAPACITY: f32 = 0.85;
/// One cut takes the stream no lower than this share of where it was: a sample can be wrong.
const DEEPEST_CUT: f32 = 0.1;
/// The fast way back ends this close to the ceiling.
const NEAR_CEILING: f32 = 0.9;
/// This far past the ceiling without congestion, the ceiling is no more.
const PAST_CEILING: f32 = 1.1;
/// One probing step past the fast way back, as a share of the ceiling.
const PROBE_STEP: f32 = 0.05;
/// The queue of a cut left this much faster than the ceiling says, or more: the path carries
/// more than it was taken for (`Capacity::passed`). By less it is what it was: the probe the cut
/// was made on may have been held up on its way (for what was lost before it, or at the viewer),
/// which reads as a queue that left that much sooner.
const CARRIES_MORE: f32 = 1.25;
/// A path that was found to carry more that way is not asked again for this long: one that falls
/// short again so soon comes and goes, and is held to what it carries for as long as any.
const ASKED_ONCE_IN: Duration = Duration::from_secs(60);
/// The wait at the ceiling before probing past it: this at first, doubled each time the ceiling
/// is met again, up to the longest. Probing a path that has not changed costs a short queue each
/// time; not probing one that has, costs quality for as long as the wait. The longest wait, the
/// probing steps and the climb after them come to a minute and a half.
const FIRST_HOLD: Duration = Duration::from_secs(30);
const LONGEST_HOLD: Duration = Duration::from_secs(60);

/// A cut to this share or below is one the viewer is told about.
const NOTICEABLE_CUT: f32 = 0.8;
/// Back within this share of the most allowed, the stream is no longer "lowered".
const BACK: f32 = 0.9;

/// A hardware encoder's rate control is set for thirty frames a second: given sixty it puts out
/// twice its bitrate, given forty-five half again, as measured with VAAPI. What it puts out a
/// frame is taken from the last second that says it, and reckoned at the frame rate the stream
/// runs at; it counts from this much over its nominal bitrate on. A software encoder keeps to
/// its bitrate over time whatever the frame rate, by leaving frames out if it must, and is never
/// taken to put out more.
const OVERSHOOT_SEEN: f32 = 1.15;
const MOST_OVERSHOOT: f32 = 3.0;
/// A second says what the encoder puts out when this many frames went out in it: one frame more
/// or less is then a tenth of it at most.
const SMOOTH_FRAMES: usize = 10;
/// What it was seen to put out a frame is taken anew when two seconds in a row differ from it by
/// more than this, the same way: less is the scatter of one second to the next, and would move
/// the ratio every second; and one second alone is a change of scene.
const OUTPUT_MOVED: f32 = 0.1;
/// The frame rate its output is reckoned at is the highest of this many last seconds that said
/// what it puts out: the frame rate is braked for some seconds on a late reply and comes back,
/// and the encoder's output with it.
const FRAME_RATE_SECONDS: usize = 10;
/// What a paced software encoder may send ahead of its pace (`VideoQoS::pace_kbps`) before its
/// video loop waits: frames of a picture that can be made smaller keep the frame rate they come
/// at, and a burst of this much stands in the path for less than a person notices. Frames that
/// cannot be made smaller come at the pace.
pub const PACE_AHEAD: Duration = Duration::from_millis(150);

/// A software encoder is paced this much over the limit the stream is held under. Its rate
/// control goes by the time between frames: held back for a while, it makes the next frame that
/// much larger, so paced at the very bitrate it keeps to, it would be held to however few frames
/// a burst once left it (measured: one or two a second, of 200 KB each, where it had sent ten).
/// A fifth over, an encoder that keeps to its bitrate is never held; one that cannot make its
/// frames small enough comes at no more than this, which under the path's settled allowance (85%
/// of what it carried) is about what the path carries.
const PACE_HEADROOM: f32 = 1.2;

/// The frame rate an encoder is taken to put out its bitrate at while it has not said
/// (`set_encoder_hardware`): the one hardware encoders were always created for.
const DEFAULT_ENCODER_FPS: u32 = 30;
/// An encoder that takes a new bitrate only by being created again, created for a frame rate the
/// stream's is now this much above or below, is created again for it.
const FPS_BAND: f32 = 1.25;
/// But not at every move: the viewer's decoder allows fewer frames when it falls behind and more
/// when it catches up, back and forth every few seconds (measured with VAAPI: created again
/// eleven times in two minutes for 36 and 60 in turn, each time with a pause and a key frame).
/// Above, the encoder puts out more than its bitrate, which is put right once the stream may
/// have run that much faster for this long of the last `FPS_SPAN`, back and forth or not; below,
/// it puts out less, which does no harm and is put right for the picture once the stream has
/// stayed down for `FPS_FALLEN_FOR`. Either way it is created again only for a frame rate within
/// `FPS_BAND` of the most allowed over the last `FPS_SPAN`, which it is then not created again
/// for once more when that comes back.
const FPS_SPAN: Duration = Duration::from_secs(30);
const FPS_RISEN_FOR: Duration = Duration::from_secs(10);
const FPS_FALLEN_FOR: Duration = Duration::from_secs(30);
/// An encoder that takes a new bitrate only by being created again is created once more when it
/// puts out this much more than it was brought down to, and that no sooner than this after it
/// was created: its bitrate is known as soon as it is there, and is not proportional to the
/// ratio (for H.264 it hardly falls between two ratios that are a quarter apart), so that the
/// ratio is closed in on in two or three steps.
const OVER_LIMIT: f32 = 1.1;
const CLOSING_IN_APART: Duration = Duration::from_secs(2);
/// But not once the path has carried more than the ceiling it was cut for, with the window open,
/// second after second for this many: the narrowing is gone (a short one, on a path that is kept
/// rather than left for another, which would have forgotten the ceiling), and the ceiling is
/// forgotten instead (`restart_over_allowance`). Not on carrying `OVER_LIMIT` over where the
/// stream settles, which is under the ceiling and which a path still as narrow carries as well;
/// and not on one second, in which a path only a little wider carries the queue it held.
const CARRIED_SECONDS: u8 = 2;
/// The seconds of the video loop that are kept.
const RATE_SECONDS: usize = 3;

/// How long the window signal counts as confirmation for an encoder that restarts to change.
const WINDOW_SIGNAL_FRESH: Duration = Duration::from_millis(1500);
/// An encoder that takes a new bitrate only by being created again is created again no sooner
/// than this after the last time. Each time the picture stops for a tenth of a second (measured
/// with VAAPI: 100 and 106 ms from the request to the new encoder) and a key frame goes out.
const RESTARTS_APART: Duration = Duration::from_secs(5);
/// And the bitrate is tried higher again only this long after it came down: this at first,
/// doubled each time a try ends in another cut, up to the longest. Then by half again at a time:
/// a path that has not changed is overrun by half and not by all the target asks for.
const FIRST_WAIT_BACK: Duration = Duration::from_secs(30);
const LONGEST_WAIT_BACK: Duration = Duration::from_secs(120);
const STEP_BACK: f32 = 1.5;
/// A clean low rate does not prove that the target fits. Three complete seconds permit only
/// one bounded try, and a failed try leaves the ordinary, growing wait in charge.
const FAST_BACK_SECONDS: u8 = 3;
const FAST_BACK_STEP: f32 = 3.0;
const FAST_BACK_WAIT: Duration = Duration::from_millis(100);
/// ACK compression must not turn a single burst into evidence that the path kept up. Hardware
/// may send more than nominal, so the comparison above nominal is against actual output.
const FAST_BACK_SHARE: f32 = 0.8;
/// Where the relay's limit and not the viewer's target says where such an encoder runs, it is
/// created again only when it is this far from there: the ratio the limit comes to is worked out
/// from where the encoder is, and moves a little each time it is.
const RELAY_BAND: f32 = 0.1;
/// Such an encoder is created again for a cut to this share or below: a restart costs a tenth of
/// a second, and one a little over what the path carries stays over it for good otherwise.
const WORTH_A_RESTART: f32 = 0.95;

/// What was written between two probes, how long that took, and how long it took to arrive.
#[derive(Debug, Clone, Copy)]
pub(super) struct Delivery {
    /// When the reply came that closed it; and that of the first probe in it, which is the same
    /// one unless it is several taken together (`Deliveries::intervals`).
    at: Instant,
    first_at: Instant,
    bytes: u64,
    sent: Duration,
    received: Duration,
    /// How long the probe that closed it took to come back, and how much of that over the
    /// viewer's baseline: the queue it met.
    delay_ms: u32,
    queue_ms: u32,
}

impl Delivery {
    fn kbps(bytes: u64, over: Duration) -> u32 {
        let ms = over.as_millis().max(1) as u64;
        (bytes * 8 / ms).min(u32::MAX as u64) as u32
    }

    fn delivered_kbps(&self) -> u32 {
        Self::kbps(self.bytes, self.received)
    }

    fn sent_kbps(&self) -> u32 {
        Self::kbps(self.bytes, self.sent)
    }

    /// The path delivered what was sent into it in this interval, as near as the probes tell.
    fn kept_up(&self) -> bool {
        self.delivered_kbps() as f32 >= self.sent_kbps() as f32 * KEPT_UP
    }

    /// It delivered more than was sent into it, by more than the probes' jitter: a queue is on
    /// its way out.
    fn caught_up(&self) -> bool {
        self.delivered_kbps() as f32 > self.sent_kbps() as f32 * (2.0 - KEPT_UP)
    }

    /// The probe that closed it met a queue, as the parent takes a reply for late.
    fn late(&self) -> bool {
        self.queue_ms >= DELAY_THRESHOLD_150MS
    }

    /// The path delivered clearly less than was sent into it, by more than the probes' jitter
    /// comes to in a short interval.
    fn clearly_short(&self) -> bool {
        self.delivered_kbps() as f32 <= self.sent_kbps() as f32 * CLEARLY_SHORT
    }
}

/// What the last deliveries of a viewer say together.
#[derive(Debug, Clone, Copy)]
struct Delivered {
    /// The rate the path delivered at over all of them, in kbps, and in the latest alone; and
    /// what each is the rate of: how much arrived, in how long.
    kbps: u32,
    latest_kbps: u32,
    measured: (u64, Duration),
    latest_measured: (u64, Duration),
    /// What was sent into it in the latest.
    sent_kbps: u32,
    /// In every one of them the encoder was at work and the path fell short of what was sent.
    fell_short: bool,
    /// How many intervals there were since one of which that is true, of those kept; `None`
    /// when there was none, or it is the latest.
    since_fell_short: Option<usize>,
    /// How long the latest took to arrive.
    latest_received: Duration,
    /// It delivered more than was sent in the latest: the queue is getting shorter.
    shrinking: bool,
    /// What was sent in the interval the path last fell short in, with the encoder at work, and
    /// when that interval ended.
    sent_when_short_kbps: u32,
    fell_short_at: Option<Instant>,
    /// Every probe of the interval it last fell short in met a queue, and each one since.
    late_since_short: bool,
    /// Congestion by the deliveries alone (`Deliveries::confirmed`): how much the path delivered
    /// meanwhile, in how long.
    confirmed: Option<(u64, Duration)>,
    /// How long the latest probe took, and the queue it met.
    delay_ms: u32,
    queue_ms: u32,
}

/// A viewer's last deliveries: what came between each probe and the one before it.
#[derive(Debug, Default, Clone)]
pub(super) struct Deliveries(VecDeque<Delivery>);

impl Deliveries {
    /// The queue the latest probe met, if it is fresh.
    fn queue_ms(&self, now: Instant) -> Option<u32> {
        self.0
            .back()
            .filter(|last| now.saturating_duration_since(last.at) <= SAMPLE_AGE)
            .map(|last| last.queue_ms)
    }

    fn clear(&mut self) {
        self.0.clear();
    }

    fn push(&mut self, delivery: Delivery) {
        self.0.push_back(delivery);
        // By what it makes, not by its age: on a path that falls short, what was sent in half
        // a second arrives seconds after what was sent before it.
        let kept = self.grouped().1.min(MOST_DELIVERIES_KEPT);
        while self.0.len() > kept {
            self.0.pop_front();
        }
    }

    /// The last intervals of `MEASURED_OVER` or more, the latest first: what came between
    /// probes sent sooner after each other is taken together. Such an interval's queue is the
    /// least any of its probes met, so that it is late when each of them was.
    fn intervals(&self) -> Vec<Delivery> {
        self.grouped().0
    }

    /// Those intervals, and how many of the deliveries kept they are made of: all of them while
    /// they do not make `SAMPLES_KEPT`.
    fn grouped(&self) -> (Vec<Delivery>, usize) {
        let mut intervals = Vec::with_capacity(SAMPLES_KEPT);
        let mut open: Option<Delivery> = None;
        for (n, earlier) in self.0.iter().rev().enumerate() {
            let interval = match open.take() {
                Some(later) => Delivery {
                    first_at: earlier.first_at,
                    bytes: later.bytes + earlier.bytes,
                    sent: later.sent + earlier.sent,
                    received: later.received + earlier.received,
                    queue_ms: later.queue_ms.min(earlier.queue_ms),
                    ..later
                },
                None => *earlier,
            };
            if interval.sent < MEASURED_OVER {
                open = Some(interval);
                continue;
            }
            intervals.push(interval);
            if intervals.len() >= SAMPLES_KEPT {
                return (intervals, n + 1);
            }
        }
        (intervals, self.0.len())
    }

    /// The deliveries confirm congestion by themselves, before the late replies the parent
    /// counts do: how much the path delivered, in how long. Between each of the last `SAMPLES`
    /// probes and the one before it, however soon after it went out, the encoder was at work
    /// (`at_work_kbps` or more was sent) and the path delivered clearly less; each of those
    /// probes met a queue, the last one of `CONFIRMING_QUEUE_MS`; and the path delivered at
    /// about the same rate each time.
    fn confirmed(&self, at_work_kbps: f32) -> Option<(u64, Duration)> {
        let last = self.0.back()?;
        let recent = || self.0.iter().rev().take(SAMPLES);
        let short = |d: &Delivery| {
            d.sent_kbps() as f32 >= at_work_kbps
                && d.clearly_short()
                && d.late()
                && d.received >= TIMED
        };
        let rates = || recent().map(Delivery::delivered_kbps);
        let same_rate = rates()
            .min()
            .zip(rates().max())
            .is_some_and(|(least, most)| least as f32 >= most as f32 * SAME_RATE);
        let confirmed = self.0.len() >= SAMPLES
            && recent().all(short)
            && last.queue_ms >= CONFIRMING_QUEUE_MS
            && same_rate;
        confirmed.then(|| {
            (
                recent().map(|d| d.bytes).sum(),
                recent().map(|d| d.received).sum(),
            )
        })
    }

    /// What the last `SAMPLES` intervals say, if the latest delivery is fresh. The rate is taken
    /// over the latest and the one before it if at least `at_work_kbps` was sent in that: an
    /// interval of a screen that hardly changed says nothing of what the path carries.
    fn latest(&self, now: Instant, at_work_kbps: f32) -> Option<Delivered> {
        let last = self.0.back()?;
        if now.saturating_duration_since(last.at) > SAMPLE_AGE {
            return None;
        }
        let intervals = self.intervals();
        let latest = intervals.first()?;
        // Full: more went into the path than came out, and it was the stream that went in. An
        // interval of little sent that came up a little short says nothing of the path.
        let full = |d: &Delivery| d.sent_kbps() as f32 >= at_work_kbps && !d.kept_up();
        let recent = || intervals.iter().take(SAMPLES);
        let counted = || {
            recent()
                .skip(1)
                .filter(|d| d.sent_kbps() as f32 >= at_work_kbps)
                .chain(std::iter::once(latest))
        };
        let bytes = counted().map(|d| d.bytes).sum();
        let received = counted().map(|d| d.received).sum();
        let short = intervals.iter().position(full);
        Some(Delivered {
            kbps: Delivery::kbps(bytes, received),
            latest_kbps: latest.delivered_kbps(),
            measured: (bytes, received),
            latest_measured: (latest.bytes, latest.received),
            latest_received: latest.received,
            sent_kbps: latest.sent_kbps(),
            fell_short: recent().all(full),
            since_fell_short: short.filter(|since| *since > 0),
            shrinking: latest.caught_up(),
            sent_when_short_kbps: short.map_or(0, |at| intervals[at].sent_kbps()),
            // Of its first reply: taken together with what came before a cut, it did not fall
            // short since.
            fell_short_at: short.map(|at| intervals[at].first_at),
            late_since_short: short
                .is_some_and(|since| intervals.iter().take(since + 1).all(Delivery::late)),
            confirmed: self.confirmed(at_work_kbps),
            delay_ms: last.delay_ms,
            queue_ms: last.queue_ms,
        })
    }
}

/// What the video loop measured, second by second.
#[derive(Debug, Default, Clone)]
pub(super) struct Rates {
    sent_kbps: VecDeque<u32>,
    held_up: VecDeque<f32>,
    frames: VecDeque<usize>,
}

impl Rates {
    /// A second in which `frames` frames went out, `sent_kbps` in all, the loop waiting the share
    /// `held_up` of it for its frames to be taken.
    fn push(&mut self, sent_kbps: u32, held_up: f32, frames: usize) {
        if self.sent_kbps.len() >= RATE_SECONDS {
            self.sent_kbps.pop_front();
            self.held_up.pop_front();
            self.frames.pop_front();
        }
        self.sent_kbps.push_back(sent_kbps);
        self.held_up.push_back(held_up.clamp(0.0, 1.0));
        self.frames.push_back(frames);
    }

    /// The share of the last seconds the loop waited for its frames to be taken.
    fn held_up(&self) -> f32 {
        if self.held_up.is_empty() {
            return 0.0;
        }
        self.held_up.iter().sum::<f32>() / self.held_up.len() as f32
    }

    /// The last second's output and the frames that went out in it, if it says what the
    /// encoder puts out: they were many, and the path did not hold the loop up.
    fn last_smooth(&self) -> Option<(u32, usize)> {
        let frames = *self.frames.back()?;
        let smooth = frames >= SMOOTH_FRAMES && *self.held_up.back()? < HELD_UP_SHARE;
        smooth.then(|| (*self.sent_kbps.back().unwrap_or(&0), frames))
    }
}

/// What is known when congestion is confirmed.
#[derive(Debug, Clone, Copy)]
pub(super) struct Evidence {
    /// What the path delivered, in kbps.
    pub delivered_kbps: u32,
    /// What was sent into it in the same time.
    pub sent_kbps: u32,
    /// The path delivered less than was sent into it in every one of the last intervals.
    pub fell_short: bool,
    /// It delivered more than was sent into it in the latest: the reply was late for a queue
    /// that is on its way out.
    pub shrinking: bool,
    /// When the path last fell short with the encoder at work, of the intervals kept.
    pub fell_short_at: Option<Instant>,
    /// The path fell short an interval or two before the latest, with the encoder at work, and
    /// every reply since was late: the queue that built up stood in the path all through the
    /// latest, and the path was busy with it. The bytes of the latest then took
    /// as long to arrive as the path needs for them, however few they were: their rate is what
    /// it carries, though less was sent into it by then (the frame rate is braked on the first
    /// late reply, and a hardware encoder sends less for it). Late replies alone do not say so:
    /// on a path with jitter they come without a queue.
    pub queue_stood: bool,
    /// The encoder's bitrate at the current ratio.
    pub nominal_kbps: u32,
    /// How much more than that it puts out (`VideoQoS::overshoot`).
    pub overshoot: f32,
    /// The share of its time the video loop waited for its frames to be taken.
    pub held_up: f32,
    /// How much queue there is to send, in milliseconds of the path's rate.
    pub queue_ms: u32,
    /// The deliveries confirm congestion by themselves (`Deliveries::confirmed`), and
    /// `delivered_kbps` is the rate of the intervals they do it by.
    pub confirmed: bool,
    /// What `delivered_kbps` is the rate of: how much arrived, in how long.
    pub measured: (u64, Duration),
}

impl Evidence {
    /// The delivery says what the path carries: the path was full, with something to carry.
    fn counts(&self) -> bool {
        let at_work = self.sent_kbps as f32 >= self.nominal_kbps as f32 * AT_WORK;
        let full = (self.fell_short && at_work) || self.queue_stood || self.confirmed;
        self.delivered_kbps > 0 && self.nominal_kbps > 0 && (full || self.held_up >= HELD_UP_SHARE)
    }
}

#[derive(Debug, Clone)]
pub(super) struct Capacity {
    /// Fork: last subscription boundary and whether its ACK totals describe one stream.
    topology: Option<(Instant, bool)>,
    /// The target this state belongs to; another target starts over.
    target: Option<f32>,
    /// Climbing from `START_RATIO`, and when it last took a step.
    starting: bool,
    start_step_at: Option<Instant>,
    /// The climb ended on a reply that showed a queue: nothing is raised before this.
    raise_not_before: Option<Instant>,
    /// What the path carried when it last fell short, in kbps of real output.
    ceiling_kbps: Option<f32>,
    /// What the stream may put out under that ceiling once the queue has drained, and how far
    /// below and until when it keeps to drain it.
    settled_kbps: f32,
    drain_kbps: f32,
    drain_until: Option<Instant>,
    /// How long the wait at the ceiling is now, and until when.
    hold: Duration,
    hold_until: Option<Instant>,
    /// When the stream was last brought under what the path carried.
    cut_at: Option<Instant>,
    /// What arrived since the first of the intervals that cut was made on, and in how long by
    /// the viewer's clock, while the queue of the cut is being sent: what the path carried from
    /// then until the queue was gone (`passed`). `None` once a probe met no queue, and without
    /// a cut.
    passing: Option<(u64, Duration)>,
    /// The ceiling was raised for that, and an encoder that takes a bitrate only by being
    /// created again has yet to be created for it; and when it last was, which is not forgotten
    /// with the ceiling.
    raised: bool,
    raised_at: Option<Instant>,
    /// Fork: the first cut's ratio and deadline survive another cut or a path change.
    recover_target: Option<f32>,
    recover_until: Option<Instant>,
    recover_clean: u8,
    recover_window_blocked: bool,
    /// Fork: a temporary allowance over the unchanged ceiling, and the next clean-second check.
    recover_probe_kbps: Option<f32>,
    /// Fork: the ratio the trial began from, which a failed trial returns to even when a path
    /// change has left no ceiling to fall back on.
    recover_from: Option<f32>,
    recover_next_step: Option<Instant>,
    /// Fork: neither forgetting the ceiling nor changing the path permits another quick try.
    recover_cooldown_until: Option<Instant>,
    /// What a hardware encoder was last seen to put out a frame, as a share of what its nominal
    /// bitrate comes to a frame at the frame rate its rate control is set for; 1 until it is
    /// seen, and for a software encoder.
    output: f32,
    /// The frames a second of the last seconds that said what it puts out.
    frame_rates: VecDeque<usize>,
    /// What the last such second said, when it was not what was known: believed if the next
    /// says so too.
    output_moved: Option<f32>,
    /// Cut for the network by a fifth or more, and not back yet.
    lowered: bool,
}

impl Default for Capacity {
    fn default() -> Self {
        Capacity {
            topology: None,
            target: None,
            starting: false,
            start_step_at: None,
            raise_not_before: None,
            ceiling_kbps: None,
            settled_kbps: 0.0,
            drain_kbps: 0.0,
            drain_until: None,
            hold: Duration::ZERO,
            hold_until: None,
            cut_at: None,
            passing: None,
            raised: false,
            raised_at: None,
            recover_target: None,
            recover_until: None,
            recover_clean: 0,
            recover_window_blocked: false,
            recover_probe_kbps: None,
            recover_from: None,
            recover_next_step: None,
            recover_cooldown_until: None,
            output: 1.0,
            frame_rates: Default::default(),
            output_moved: None,
            lowered: false,
        }
    }
}

impl Capacity {
    // Fork: the cooldown belongs to the attempt, not to a ceiling or its recovery target.
    fn clear_recovery(&mut self) {
        self.recover_target = None;
        self.recover_until = None;
        self.recover_clean = 0;
        self.recover_window_blocked = false;
        self.recover_probe_kbps = None;
        self.recover_from = None;
        self.recover_next_step = None;
    }

    #[cfg(test)]
    pub(super) fn fast_recovery_probing(&self) -> bool {
        self.recover_probe_kbps.is_some()
    }

    fn fail_recovery(&mut self) {
        if self.recover_probe_kbps.is_some() {
            log::info!("qos: fast recovery failed, returning to the path allowance");
        }
        self.clear_recovery();
    }

    /// What the path carried is no longer known: it carries more than it did, or the viewers
    /// changed, or what they ask for. Whether the stream is lowered is not touched: that is said
    /// of where the stream is, which this does not move.
    fn forget_ceiling(&mut self) {
        self.ceiling_kbps = None;
        self.settled_kbps = 0.0;
        self.drain_until = None;
        self.hold = Duration::ZERO;
        self.hold_until = None;
        self.cut_at = None;
        self.passing = None;
        self.raised = false;
    }

    /// The ratio to go on with when the viewer's target is `target` and the stream is at
    /// `current`. `climbs` is false where the bitrate cannot follow from second to second.
    ///
    /// A target the presets reach is taken at once, every time it is set, as it always was. A
    /// higher one is climbed to: from `START_RATIO` at first, from where the stream is when it
    /// is raised later; set again unchanged, it changes nothing.
    fn on_target(&mut self, current: f32, target: f32, climbs: bool) -> f32 {
        if !climbs || target <= START_RATIO {
            self.target = Some(target);
            self.starting = false;
            self.forget_ceiling();
            self.lowered = false;
            return target;
        }
        if self.target == Some(target) {
            return current;
        }
        let first = self.target.is_none();
        self.target = Some(target);
        self.forget_ceiling();
        let from = if first {
            START_RATIO
        } else {
            current.min(target)
        };
        // Climbing to what is newly asked for is not "lowered for the network"; lowered for it
        // before and still short of what is asked now, is.
        self.lowered = self.lowered && from < target * BACK;
        self.starting = from < target;
        from
    }

    pub(super) fn starting(&self) -> bool {
        self.starting
    }

    /// The climb ends: the bitrate was cut, or the encoder turned out not to follow.
    pub(super) fn end_start(&mut self) {
        self.starting = false;
    }

    /// The climb ends on a reply that showed a queue: where it got to is held until `until`,
    /// and not raised further by the ordinary way up in the same breath.
    fn end_start_on_queue(&mut self, until: Instant) {
        self.starting = false;
        self.raise_not_before = Some(until);
    }

    fn raise_held(&self, now: Instant) -> bool {
        self.raise_not_before.is_some_and(|until| now < until)
    }

    /// One step of the climb, after a clean second with the screen changing; `ratio` itself when
    /// the last step was less than a second ago.
    fn start_step(&mut self, ratio: f32, most: f32, now: Instant) -> f32 {
        if self
            .start_step_at
            .is_some_and(|at| now.saturating_duration_since(at) < START_STEP_EVERY)
        {
            return ratio;
        }
        self.start_step_at = Some(now);
        let next = (ratio * START_STEP).min(most);
        if next >= most {
            self.starting = false;
        }
        next
    }

    /// Congestion is confirmed. When the delivery says what the path carries, that becomes the
    /// ceiling and the stream's allowance goes below it; `false` when it does not, and the
    /// parent's table decides.
    fn cut(&mut self, evidence: &Evidence, now: Instant) -> bool {
        if !evidence.counts() {
            return false;
        }
        // Fork: new congestion ends a probe before its evidence establishes the next ceiling.
        if self.recover_probe_kbps.is_some() {
            self.fail_recovery();
        }
        self.recover_clean = 0;
        if self.recover_target.is_some() {
            self.recover_next_step = Some(now + RECOVER_AFTER_CUT);
        }
        // Should the sample be wrong: one cut takes the stream to a tenth of where it was at the
        // lowest, while it drains and after.
        let least = evidence.nominal_kbps as f32 * evidence.overshoot * DEEPEST_CUT;
        let ceiling = (evidence.delivered_kbps as f32).max(least / BELOW_CAPACITY);
        let again = self.ceiling_kbps.is_some();
        self.hold = if again {
            (self.hold * 2).clamp(FIRST_HOLD, LONGEST_HOLD)
        } else {
            FIRST_HOLD
        };
        self.hold_until = Some(now + self.hold);
        self.cut_at = Some(now);
        // How fast the queue leaves is asked of a path that was not known to be narrow. One
        // that falls short again while it is held to what it carried, or soon after it was
        // found to carry more that way, is held to what it carries now, as it was: it comes and
        // goes, and a stream that goes back up each time meets every fall at full rate.
        let asked = self
            .raised_at
            .is_some_and(|at| now.saturating_duration_since(at) < ASKED_ONCE_IN);
        self.passing = (!again && !asked).then_some(evidence.measured);
        self.raised = false;
        self.ceiling_kbps = Some(ceiling);
        self.settled_kbps = ceiling * BELOW_CAPACITY;
        // Sending at the share `level` of what the path carries, a queue of q seconds is gone in
        // q / (1 - level).
        let queue = evidence.queue_ms as f32 / 1000.0;
        let level = (1.0 - queue / DRAIN_IN.as_secs_f32()).clamp(DEEPEST_DRAIN, DRAIN);
        self.drain_kbps = (ceiling * level).max(least).min(self.settled_kbps);
        let level = self.drain_kbps / ceiling;
        // The queue is gone when a reply comes back clean (`queue_sent`); this is how long the
        // stream waits for one before it takes the queue for gone anyway. Reckoned from the
        // queue the reply showed, which had grown by the time it was acted on: twice that.
        let drain = if level < 0.95 {
            Duration::from_secs_f32(2.0 * queue / (1.0 - level))
                .clamp(SHORTEST_DRAIN, LONGEST_DRAIN)
        } else {
            LONGEST_DRAIN
        };
        self.drain_until = Some(now + drain);
        self.starting = false;
        log::info!(
            "qos: the path carried {} kbps of {} sent, queue {} ms: {:.0} kbps for up to {:.0} s, then {:.0}",
            evidence.delivered_kbps,
            evidence.sent_kbps,
            evidence.queue_ms,
            self.drain_kbps,
            drain.as_secs_f32(),
            self.settled_kbps,
        );
        true
    }

    /// A reply came with word of `bytes` more that arrived, in `received`, its probe having met a
    /// queue of `queue_ms`. The first probe after a cut to meet none says the queue of the cut
    /// is gone, and with it what the path carried all the while: all that was written since the
    /// first of the intervals the cut was made on arrived in the time between that probe and
    /// this one. On a path that carries what the ceiling says, that comes to the ceiling. Where
    /// it comes to `CARRIES_MORE` of it, the path carries that, and that is the ceiling: a path
    /// that fell short for seconds and came back, which is not held to what it carried
    /// meanwhile; or one the intervals the cut was made on took for narrower than it is.
    ///
    /// Counted from the first of those intervals, and not from the reply the cut was made on:
    /// on a path that loses packets a probe is held back until what was lost before it is sent
    /// again, and what was behind it is there with it. Counted from such a probe, the queue
    /// would seem to leave that much faster than it does (measured: 5.9 Mbps on a path capped
    /// at 4, which the intervals before that probe had read as 2.5); counted from before it,
    /// the time it was held is in the count.
    fn passed(&mut self, bytes: u64, received: Duration, queue_ms: u32, now: Instant) {
        let Some((passed, over)) = self.passing.as_mut() else {
            return;
        };
        *passed += bytes;
        *over += received;
        // The queue stands; or all of it is too little time to tell a rate by (a cut made on
        // the send being held up may be of an interval that short), and the next probe that
        // meets no queue says over how long.
        if queue_ms >= CLEAN_REPLY_MS || *over < TIMED {
            return;
        }
        let (passed, over) = (*passed, *over);
        self.passing = None;
        let Some(ceiling) = self.ceiling_kbps else {
            return;
        };
        let kbps = Delivery::kbps(passed, over) as f32;
        if kbps < ceiling * CARRIES_MORE {
            return;
        }
        log::info!(
            "qos: the queue left at {kbps:.0} kbps: the path carries more than the {ceiling:.0} it was taken for"
        );
        self.ceiling_kbps = Some(kbps);
        self.settled_kbps = self.settled_kbps.max(kbps * BELOW_CAPACITY);
        self.drain_until = None;
        self.raised = true;
        self.raised_at = Some(now);
    }

    /// Still sending the queue of the last cut: nothing is cut further on replies that are bad
    /// because of that queue.
    fn draining(&self, now: Instant) -> bool {
        self.drain_until.is_some_and(|until| now < until)
    }

    /// A reply came back clean: the probe met no queue on its way, so the queue of the last cut
    /// is sent, however long it was reckoned to take.
    fn queue_sent(&mut self) {
        self.drain_until = None;
    }

    /// What the stream may put out under the ceiling now, in kbps; `None` without a ceiling.
    fn allowed_kbps(&self, now: Instant) -> Option<f32> {
        if let Some(probe) = self.recover_probe_kbps {
            return Some(probe);
        }
        self.ceiling_kbps?;
        Some(if self.draining(now) {
            self.drain_kbps
        } else {
            self.settled_kbps
        })
    }

    pub(super) fn has_ceiling(&self) -> bool {
        self.ceiling_kbps.is_some()
    }

    /// What the stream may put out under the ceiling with the queue sent; `None` without one.
    fn settled_under_ceiling(&self) -> Option<f32> {
        self.ceiling_kbps.map(|_| self.settled_kbps)
    }

    /// One step up under the ceiling, with every viewer's delay good and the screen changing:
    /// fast to just below it, then, the wait over, by small steps past it until it is no more.
    fn raise_allowance(&mut self, now: Instant) {
        if self.recover_probe_kbps.is_some() {
            return;
        }
        let Some(ceiling) = self.ceiling_kbps else {
            return;
        };
        if self.draining(now) {
            return;
        }
        let near = ceiling * NEAR_CEILING;
        if self.settled_kbps < near {
            self.settled_kbps = (self.settled_kbps * 1.25).min(near);
        } else if !self.hold_until.is_some_and(|until| now < until) {
            self.settled_kbps += ceiling * PROBE_STEP;
            if self.settled_kbps > ceiling * PAST_CEILING {
                // The path carries more than it did.
                log::info!("qos: {ceiling:.0} kbps is no longer what the path carries");
                self.forget_ceiling();
            }
        }
    }

    /// The next ratio on the way up without a ceiling. `excess_ms` is the worst viewer's delay
    /// above its baseline.
    fn raise_ratio(ratio: f32, excess_ms: u32) -> f32 {
        ratio
            * if excess_ms < 50 {
                1.25
            } else if excess_ms < 100 {
                1.15
            } else {
                1.05
            }
    }

    /// A hardware encoder that puts out its nominal `nominal_kbps` at `encoder_fps` frames a
    /// second put out `sent_kbps` in `frames` frames, in a second that says what it puts out, at
    /// a ratio that did not move in it.
    fn learn_output(&mut self, sent_kbps: u32, frames: usize, nominal_kbps: u32, encoder_fps: u32) {
        if nominal_kbps == 0 || frames == 0 || encoder_fps == 0 {
            return;
        }
        if self.frame_rates.len() >= FRAME_RATE_SECONDS {
            self.frame_rates.pop_front();
        }
        self.frame_rates.push_back(frames);
        let a_frame = sent_kbps as f32 / nominal_kbps as f32 * encoder_fps as f32 / frames as f32;
        // Frames far smaller than its bitrate allows are a picture that hardly changes (a
        // pointer moving over a still screen): not what it puts out when it has work to do.
        let moved =
            a_frame >= AT_WORK && (a_frame - self.output).abs() > self.output * OUTPUT_MOVED;
        if !moved {
            self.output_moved = None;
            return;
        }
        // One second of many key frames puts out more, and one of an easy picture less: it is
        // the encoder when the second after it says the same, and then by the lesser move.
        let Some(before) = self.output_moved.replace(a_frame) else {
            return;
        };
        if (before > self.output) == (a_frame > self.output) {
            self.output = if a_frame > self.output {
                a_frame.min(before)
            } else {
                a_frame.max(before)
            };
            self.output_moved = None;
        }
    }

    /// A second that says nothing of what the encoder puts out: what the one before it said is
    /// not followed by another that says the same.
    fn no_word_of_output(&mut self) {
        self.output_moved = None;
    }

    /// The encoder is a software one: what a hardware one was seen to put out says nothing of
    /// it.
    fn forget_output(&mut self) {
        self.output = 1.0;
        self.frame_rates.clear();
        self.output_moved = None;
    }

    /// How much more than its nominal bitrate an encoder that puts it out at `encoder_fps` frames
    /// a second puts out, 1 when it does not: what a hardware encoder puts out a frame, at the
    /// frame rate the stream runs at when nothing brakes it, which is no more than the `fps_cap`
    /// the viewers allow now.
    pub(super) fn overshoot(&self, fps_cap: u32, encoder_fps: u32) -> f32 {
        self.overshoot_at(self.frames_seen().min(fps_cap as usize), encoder_fps)
    }

    /// The most frames a second of the last seconds that said what the encoder puts out.
    pub(super) fn frames_seen(&self) -> usize {
        self.frame_rates.iter().copied().max().unwrap_or(0)
    }

    /// The same, at `frames` frames a second.
    pub(super) fn overshoot_at(&self, frames: usize, encoder_fps: u32) -> f32 {
        let output = (self.output * frames as f32 / encoder_fps.max(1) as f32).min(MOST_OVERSHOOT);
        if output > OVERSHOOT_SEEN {
            output
        } else {
            1.0
        }
    }

    /// The ratio went from `from` to `to`, where `most` is the most the viewer's target and the
    /// relay allow: is the stream lowered for the network, which the viewer is told about?
    fn note_change(&mut self, from: f32, to: f32, most: f32, cut: bool) {
        if cut && to <= from * NOTICEABLE_CUT && to < most * BACK {
            self.lowered = true;
        } else if to >= most * BACK {
            self.lowered = false;
        }
    }

    pub(super) fn lowered(&self) -> bool {
        self.lowered
    }
}

/// The frame rate the display's encoder puts out its bitrate at, once it has said: of a hardware
/// encoder, which a software one keeps to at any frame rate.
fn encoder_fps(display: &DisplayData) -> Option<u32> {
    (display.hardware && display.fps > 0).then_some(display.fps)
}

/// The ratio at which an encoder that puts out `nominal_kbps × overshoot` at `ratio` puts out
/// `limit_kbps`, taking its bitrate as proportional to the ratio near here. Hardware encoders are
/// not quite: asked again from the ratio this gives, a second later, the answer closes in.
fn ratio_for_kbps(ratio: f32, nominal_kbps: u32, overshoot: f32, limit_kbps: f32) -> f32 {
    ratio * limit_kbps / (nominal_kbps as f32 * overshoot.max(1.0))
}

/// For an encoder that takes a new bitrate only by being created again.
#[derive(Debug, Default, Clone)]
pub(super) struct Restart {
    /// The encoder runs below the viewer's target because this side brought it down.
    below: bool,
    /// When an encoder was last created, or asked to be, for whatever reason.
    last: Option<Instant>,
    /// How long after that the bitrate may be tried higher.
    wait_back: Duration,
    /// It was tried higher since it last came down: another cut now is the try's end.
    tried_back: bool,
    fast_seconds: u8,
    fast_sample_at: Option<Instant>,
    /// A fast try remains attributable even when it asked for the target itself.
    fast_trial: bool,
    /// Low-rate health cannot reopen a fast recovery that already overran the path.
    fast_failed: bool,
    /// The frame rate the viewers allowed when each second of the last `FPS_SPAN` was looked at,
    /// whatever encoder there was then.
    fps_seen: VecDeque<(Instant, u32)>,
    /// Since when the stream may run at fewer frames than the encoder was created for, by more
    /// than `FPS_BAND`, every second looked at.
    fps_fallen_since: Option<Instant>,
    /// For how many seconds running the ACKs carried more than the ceiling, the window not
    /// limited (`CARRIED_SECONDS`).
    carried_seconds: u8,
}

impl Restart {
    fn saw_fps(&mut self, now: Instant, fps: u32) {
        self.fps_seen.push_back((now, fps));
        while self
            .fps_seen
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > FPS_SPAN)
        {
            self.fps_seen.pop_front();
        }
    }

    /// How long of the last `FPS_SPAN` the viewers allowed more than `fps` frames a second.
    fn fps_over_for(&self, fps: f32) -> Duration {
        self.fps_seen
            .iter()
            .zip(self.fps_seen.iter().skip(1))
            .filter(|((_, seen), _)| *seen as f32 > fps)
            .map(|((at, _), (next, _))| next.saturating_duration_since(*at))
            .sum()
    }
}

/// Drops what is older than the span the window's blocking is judged over.
pub(super) fn prune_window_log<T>(log: &mut VecDeque<(Instant, T)>, now: Instant) {
    while log
        .front()
        .is_some_and(|(at, _)| now.saturating_duration_since(*at) > WINDOW_LOG_SPAN)
    {
        log.pop_front();
    }
}

/// Whether the in-flight window limited this display over the last second, judged on the frames
/// and waits of that second, so that blocked frames taking turns with unblocked ones count. Run
/// once a second.
fn window_limited(display: &mut DisplayData, now: Instant) -> bool {
    prune_window_log(&mut display.window_frames, now);
    prune_window_log(&mut display.window_waits, now);
    let frames = display.window_frames.len();
    let blocked = display.window_frames.iter().filter(|(_, b)| *b).count();
    let waited: u64 = display.window_waits.iter().map(|(_, ms)| *ms).sum();
    // Too few frames in the second say how little the encoder put out (a still screen, one
    // keyframe held up a few frames), not that the path is narrow: nothing is judged on them.
    if frames < WINDOW_LIMITED_FRAMES {
        display.window_limited_checks = 0;
        display.window_blocked_for = Duration::ZERO;
        return false;
    }
    let limited = (blocked >= WINDOW_LIMITED_FRAMES
        && blocked as f32 >= frames as f32 * WINDOW_LIMITED_SHARE)
        || waited >= WINDOW_LIMITED_WAIT_MS;
    display.window_limited_checks = if limited {
        display.window_limited_checks.saturating_add(1)
    } else {
        0
    };
    // Continuous blocking for `WINDOW_DIRECT_CUT_AFTER`, or limiting twice running, or that
    // much waiting in one second.
    display.window_blocked_for >= WINDOW_DIRECT_CUT_AFTER
        || display.window_limited_checks >= 2
        || waited >= WINDOW_DIRECT_CUT_AFTER.as_millis() as u64
}

impl VideoQoS {
    /// Fork: subscription boundaries invalidate measurements, not the running encoder's ratio
    /// or restart cooldown. Encoder recreation alone never calls this.
    pub(in crate::server) fn video_subscriptions_changed(&mut self, at: Instant, single: bool) {
        if self.capacity.topology == Some((at, single)) {
            return;
        }
        self.capacity.clear_recovery();
        self.capacity.forget_ceiling();
        self.capacity.topology = Some((at, single));
        self.ratio_cap = None;
        self.pace_kbps = None;
        self.window_signal = None;
        for user in self.users.values_mut() {
            user.deliveries.clear();
        }
        for display in self.displays.values_mut() {
            display.delivered_kbps = None;
            display.rates = Default::default();
            display.window_wait_ms = 0;
            display.window_blocked = false;
            display.window_blocked_period = false;
            display.window_blocked_for = Duration::ZERO;
            display.window_blocked_at = None;
            display.window_frames.clear();
            display.window_waits.clear();
            display.window_limited_checks = 0;
        }
    }

    fn capacity_measurable(&self) -> bool {
        self.users.len() == 1
            && self.displays.len() == 1
            && self.capacity.topology.map_or(true, |(_, single)| single)
    }

    fn measured_after_topology(&self, interval: Duration) -> bool {
        self.capacity
            .topology
            .map_or(true, |(at, _)| self.since(at) >= interval)
    }

    /// A probe came back, after `delay_ms`. Between the probe before it and this one the
    /// connection wrote `bytes` of video, in `sent` by this side's clock; the viewer says they
    /// reached it in `received`, by its own.
    pub fn user_delivery(
        &mut self,
        id: i32,
        bytes: u64,
        sent: Duration,
        received: Duration,
        delay_ms: u32,
    ) {
        // Fork: the interval starts at the previous probe's send, before this reply's delay.
        if self.capacity.topology.is_some()
            && (!self.capacity_measurable()
                || !self.measured_after_topology(
                    sent.saturating_add(Duration::from_millis(delay_ms as u64)),
                ))
        {
            return;
        }
        let at = self.now();
        let Some(user) = self.users.get_mut(&id) else {
            return;
        };
        let baseline = user.delay.rtt_calculator.get_rtt().unwrap_or_default();
        let queue_ms = delay_ms.saturating_sub(baseline);
        user.deliveries.push(Delivery {
            at,
            first_at: at,
            bytes,
            sent,
            received,
            delay_ms,
            queue_ms,
        });
        // As `evidence`: of one viewer of one display the deliveries are the stream's.
        if self.users.len() == 1 && self.displays.len() == 1 {
            self.capacity.passed(bytes, received, queue_ms, at);
        }
    }

    /// The viewer `id`'s video now goes over another path: what the old one delivered and the
    /// ceiling learned on it say nothing of the new one, so both are forgotten and the new path
    /// is measured afresh. The stream is not moved: where it is now stays until the new path
    /// says otherwise.
    pub fn path_changed(&mut self, id: i32) {
        if let Some(user) = self.users.get_mut(&id) {
            user.deliveries.clear();
            self.capacity.forget_ceiling();
            // Fork: a release often switches paths; its first-cut target must survive that. A
            // trial under way says nothing of the new path: it ends, and its cooldown stays.
            if self.capacity.recover_probe_kbps.is_some() {
                self.capacity.clear_recovery();
            }
            self.capacity.recover_clean = 0;
            if self.fast_recovery_supported() {
                self.keep_under_limits();
            }
        }
    }

    /// The deliveries alone say the path is full (`Delivered::confirmed`).
    fn confirmed_by_deliveries(&self) -> bool {
        if !self.capacity_measurable() {
            return false;
        }
        let at_work = self.bitrate() as f32 * AT_WORK;
        self.users
            .values()
            .next()
            .and_then(|user| user.deliveries.latest(self.now(), at_work))
            .is_some_and(|delivered| delivered.confirmed.is_some())
    }

    /// A reply of the viewer `id` that brought a delivery is dealt with, its delay taken where
    /// it is the one the delay is taken from (`user_network_delay`): where the deliveries confirm
    /// congestion by themselves, the stream is brought under what the path carries now, as
    /// `adjust_ratio` does when the parent's late replies confirm it, which come later. An
    /// encoder that takes a bitrate only by being created again is looked at in
    /// `restart_only_step`, every second.
    pub fn cut_on_delivery(&mut self, id: i32) {
        if !self.users.contains_key(&id) || !self.in_vbr_state() || !self.confirmed_by_deliveries()
        {
            return;
        }
        let now = self.now();
        if self.capacity.draining(now) {
            return;
        }
        let (from, least, asked) = (self.ratio, self.min_ratio(), self.most_asked());
        let most = (self.max_ratio() * MAX_BR_MULTIPLE).max(least);
        let Some(to) = self.cut_by_delivery(from, least) else {
            return;
        };
        self.capacity.end_start();
        let to = to.clamp(least, most);
        if let Some(user) = self.users.get_mut(&id) {
            // As `adjust_ratio` leaves it: the parent's frame rate waits for two replies after
            // a cut of the bitrate before it comes down for the same queue (the probe it has
            // out may be from before the cut), and for none where the bitrate did not come down.
            if user.delay.replies_after_bitrate_reduction.is_none() {
                user.delay.replies_after_bitrate_reduction = Some(if to < from { 0 } else { 2 });
            }
        }
        self.ratio = to;
        self.note_ratio_change(from, asked, true);
        self.reset_send_counters();
        self.adjust_ratio_instant = now;
    }

    /// The viewer's connection goes through the relay.
    pub fn user_relayed(&mut self, id: i32, relayed: bool) {
        if let Some(user) = self.users.get_mut(&id) {
            user.relayed = relayed;
        }
    }

    /// The display's encoder cannot change its bitrate while it runs, but may be created again
    /// for a new one.
    pub fn set_restartable(&mut self, video_service_name: &str, restartable: bool) {
        if let Some(display) = self.displays.get_mut(video_service_name) {
            display.restartable = restartable;
        }
    }

    /// Whether the display's video loop is to create its encoder again for the ratio it now
    /// reads. Each display is asked for itself, and answers once.
    pub fn take_restart_request(&mut self, video_service_name: &str) -> bool {
        self.displays
            .get_mut(video_service_name)
            .is_some_and(|display| std::mem::take(&mut display.restart))
    }

    /// Asks every display's video loop to create its encoder again.
    fn request_restart(&mut self, now: Instant) {
        self.displays
            .values_mut()
            .for_each(|display| display.restart = true);
        // Counted from the asking: the loop that answers may take its time.
        self.restart.last = Some(now);
        self.restart.fast_seconds = 0;
        self.restart.fast_sample_at = None;
    }

    /// The ratio to create an encoder with. Where the stream is, but for the climb from the
    /// start: then the target. An encoder that follows the ratio while it runs is brought to
    /// where the climb is before its first frame; one that does not, runs at the target, as it
    /// always did. Which of the two it is, is known only once it is there.
    pub fn ratio_for_creation(&mut self) -> f32 {
        if self.restart.below && self.record() {
            // A recording starts, and while it runs the encoder is not created again for the
            // network: it is created now at what the viewer asks for, and not once more for
            // that when the recording has begun, which would cut the recording in two.
            self.restart.below = false;
            self.restart.tried_back = false;
            self.capacity.forget_ceiling();
            self.capacity.lowered = false;
            self.ratio = self.most_asked();
        }
        if self.capacity.starting() {
            self.max_ratio()
        } else {
            self.ratio()
        }
    }

    /// The bitrate of an encoder that was created with `ratio`, which is not always where the
    /// stream is (`ratio_for_creation`).
    pub fn store_bitrate_at(&mut self, ratio: f32, bitrate: u32) {
        self.bitrate_store = bitrate;
        self.bitrate_ratio = ratio;
    }

    /// Bitrate control is off, or the encoders cannot be controlled: the ratio is the viewer's
    /// target, as it always was.
    pub(super) fn follow_target(&mut self) {
        let known = self.displays.values().all(|display| display.known);
        let target = self.latest_quality().ratio();
        if !known && (self.restart.below || self.ratio < target) {
            // An encoder this side holds down or holds to the relay's limit, while another
            // display's is being created: what that one can do is not known yet, and nothing is
            // let go on its account.
            return;
        }
        self.ratio = target;
        if known {
            self.release_restart_hold();
            self.encoder_cannot_follow();
        }
    }

    /// An encoder's bitrate does not follow the ratio while it runs: there is no climb from the
    /// start for it, it has its target.
    pub(super) fn encoder_cannot_follow(&mut self) {
        if self.capacity.starting() {
            self.capacity.end_start();
            self.ratio = self.latest_quality().ratio();
        }
        if !self.restart.below && !self.restart_only() {
            self.capacity.lowered = false;
        }
    }

    /// `TestDelay.qos_state`: 1 while the stream is lowered for the network.
    pub fn qos_state(&self) -> u32 {
        self.capacity.lowered() as u32
    }

    /// A viewer came or went: the relay's limit is read again, and what was learned of the path
    /// described the viewers there were.
    pub(super) fn viewers_changed(&mut self) {
        self.relay_cap_kbps = Config::get_option(base::config::keys::OPTION_RELAY_MAX_BITRATE)
            .parse()
            .unwrap_or(0);
        self.capacity.clear_recovery();
        self.capacity.forget_ceiling();
        self.ratio_cap = None;
        self.pace_kbps = None;
        self.restart_wait_anew();
    }

    /// A video loop started: an encoder is being created. What the last one put out of its
    /// bitrate is kept until it is known what this one is (`set_encoder_hardware`): created again
    /// for another bitrate it is the same encoder.
    pub(super) fn encoder_created(&mut self) {
        self.restart.last = Some(self.now());
        self.restart.fast_seconds = 0;
        self.restart.fast_sample_at = None;
        self.steady_seconds = 0;
        // The frame rates allowed of late are kept (`fps_moved`): the next encoder is created for
        // one within reach of them. How long they stayed under the last one's says nothing of it.
        self.restart.fps_fallen_since = None;
    }

    /// The display's encoder is a hardware one, whose output goes with the frame rate, or a
    /// software one, which keeps to its bitrate; and it puts out its bitrate at `fps` frames a
    /// second (`EncoderApi::set_fps`).
    pub fn set_encoder_hardware(&mut self, video_service_name: &str, hardware: bool, fps: u32) {
        let Some(display) = self.displays.get_mut(video_service_name) else {
            return;
        };
        let became_hardware = hardware && !display.hardware;
        display.hardware = hardware;
        if display.fps != fps {
            // A second that ran at the old frame rate and the new says nothing of either; the
            // first one an encoder says does not end such a second.
            display.fps_moved = display.fps > 0;
            display.fps = fps;
        }
        if self.displays.values().all(|display| !display.hardware) {
            self.capacity.forget_output();
        }
        if became_hardware && self.capacity.recover_target.is_some() {
            self.capacity.clear_recovery();
            self.keep_under_limits();
        }
    }

    /// What a software encoder's video loop is paced to, in kbps, while the stream is held under
    /// the relay's limit or the path's ceiling: at the lowest quality a picture new in every
    /// frame cannot be made smaller, and such an encoder keeps to its bitrate only by leaving
    /// frames out, and that only after its buffer ran low. What it sends over this rate makes
    /// the loop wait before the next frame (`video_service::pace`), so the frame rate comes
    /// down instead, frame by frame. A hardware encoder keeps to its bitrate and is not paced.
    pub fn pace_kbps(&self) -> Option<f32> {
        self.pace_kbps
    }

    pub fn inflight_window_inputs(
        &self,
        name: &str,
        encoder_target_kbps: u32,
        conn_ids: &[i32],
    ) -> (Option<f32>, Option<u32>) {
        if !self.displays.contains_key(name) {
            return (None, None);
        }
        let displays = self.displays.len().max(1) as f32;
        let limit = match (self.relay_kbps(), self.capacity.allowed_kbps(self.now())) {
            (Some(relay), Some(path)) => Some(relay.min(path / displays)),
            (relay, path) => relay.or(path.map(|path| path / displays)),
        };
        let target = (encoder_target_kbps > 0).then_some(encoder_target_kbps as f32);
        let rate = match (limit, target) {
            (Some(limit), Some(target)) => Some(limit.min(target)),
            (limit, target) => limit.or(target),
        };
        let rtt = conn_ids
            .iter()
            .filter_map(|id| self.users.get(id))
            .filter_map(|user| user.delay.rtt_calculator.get_rtt())
            .max();
        (rate, rtt)
    }

    /// The frames a video loop says it encoded in a second, for whether the screen changes: a
    /// loop that was paced had a picture to send, however few frames that came to.
    pub fn frames_or_paced(send_counter: usize, paced: bool) -> usize {
        if paced {
            send_counter.max(DYNAMIC_SCREEN_THRESHOLD)
        } else {
            send_counter
        }
    }

    /// The frame rate the viewers allow the stream: what a hardware encoder is sized for, so
    /// that it puts out its bitrate when the stream runs at it.
    pub fn asked_fps(&self) -> u32 {
        self.highest_fps()
    }

    /// How much more than its nominal bitrate the encoder puts out, as it runs: of the display's
    /// encoder that puts out its bitrate at the lowest frame rate.
    pub(super) fn overshoot(&self) -> f32 {
        let fps = self.displays.values().filter_map(encoder_fps).min();
        self.capacity
            .overshoot(self.highest_fps(), fps.unwrap_or(DEFAULT_ENCODER_FPS))
    }

    /// How much more than its nominal bitrate the encoder a ratio is chosen for puts out: one
    /// that takes a new bitrate while it runs is that one; one that takes it only by being
    /// created again is a new one, created for the frame rate the stream may run at now.
    pub(super) fn overshoot_next(&self) -> f32 {
        if !self.restart_only() {
            return self.overshoot();
        }
        let fps = self.highest_fps();
        // The frames seen are of the frame rate allowed before, when it has risen since: the
        // stream is taken to come up to the new one.
        let frames = if self.fps_risen() {
            fps as usize
        } else {
            self.capacity.frames_seen().min(fps as usize)
        };
        self.capacity.overshoot_at(frames, fps)
    }

    /// The stream may run at more frames than an encoder was created for, by more than
    /// `FPS_BAND`: it puts out more than its bitrate.
    pub(super) fn fps_risen(&self) -> bool {
        let fps = self.highest_fps() as f32;
        self.displays
            .values()
            .filter_map(encoder_fps)
            .any(|encoder| fps > encoder as f32 * FPS_BAND)
    }

    /// Or at fewer: it puts out less.
    fn fps_fallen(&self) -> bool {
        let fps = self.highest_fps() as f32;
        self.displays
            .values()
            .filter_map(encoder_fps)
            .any(|encoder| fps * FPS_BAND < encoder as f32)
    }

    /// The frame rate allowed now, looked at once a second: whether an encoder that takes a new
    /// bitrate only by being created again is to be created again for it as one it puts out more
    /// than its bitrate at, and as one it puts out less at (`FPS_SPAN`).
    fn fps_moved(&mut self, now: Instant) -> (bool, bool) {
        let fps = self.highest_fps();
        self.restart.saw_fps(now, fps);
        let fallen = self.fps_fallen();
        let fallen_for = if fallen {
            let since = *self.restart.fps_fallen_since.get_or_insert(now);
            now.saturating_duration_since(since)
        } else {
            self.restart.fps_fallen_since = None;
            Duration::ZERO
        };
        // Within reach of the most allowed of late: an encoder created for this one is not
        // created again when that comes back.
        let most = self.restart.fps_seen.iter().map(|(_, seen)| *seen).max();
        if most.is_some_and(|most| fps as f32 * FPS_BAND < most as f32) {
            return (false, false);
        }
        let risen_for = self
            .displays
            .values()
            .filter_map(encoder_fps)
            .min()
            .map_or(Duration::ZERO, |encoder| {
                self.restart.fps_over_for(encoder as f32 * FPS_BAND)
            });
        (
            self.fps_risen() && risen_for >= FPS_RISEN_FOR,
            fallen && fallen_for >= FPS_FALLEN_FOR,
        )
    }

    /// The most the viewer's target and the relay allow.
    pub(super) fn most_asked(&self) -> f32 {
        let target = self.latest_quality().ratio();
        match self.relay_ratio() {
            Some(relay) => target.min(relay),
            None => target,
        }
    }

    /// The most the ratio may be now: that, or less under a ceiling.
    pub(super) fn max_ratio(&self) -> f32 {
        let target = self.latest_quality().ratio();
        match self.ratio_cap {
            Some(cap) => target.min(cap),
            None => target,
        }
    }

    /// The relay's limit for each display's stream, in kbps, while a viewer is relayed.
    fn relay_kbps(&self) -> Option<f32> {
        let relayed = self.relay_cap_kbps > 0 && self.users.values().any(|user| user.relayed);
        // Every display has its own stream through the same relay.
        relayed.then(|| self.relay_cap_kbps as f32 / self.displays.len().max(1) as f32)
    }

    fn relay_ratio(&self) -> Option<f32> {
        let nominal = self.bitrate();
        let limit = self.relay_kbps()?;
        (nominal > 0)
            .then(|| ratio_for_kbps(self.bitrate_ratio, nominal, self.overshoot_next(), limit))
    }

    /// One viewer that says when the probes reach it, of one display: the deliveries describe
    /// one path and one encoder.
    fn evidence(&self) -> Option<Evidence> {
        if !self.capacity_measurable() {
            return None;
        }
        let user = self.users.values().next()?;
        let display = self.displays.values().next()?;
        let nominal_kbps = self.bitrate();
        let delivered = user
            .deliveries
            .latest(self.now(), nominal_kbps as f32 * AT_WORK)?;
        // The path fell short, and every reply since was late, that of the interval it fell
        // short in and of each one after: the queue stood through the latest.
        // And what the path delivered in the latest is less than was sent into it when it fell
        // short: a path that paused and now catches up delivers more, and carries the stream.
        let queue_stood = delivered.since_fell_short.is_some()
            && delivered.late_since_short
            && delivered.latest_received >= TIMED
            && (delivered.latest_kbps as f32) < delivered.sent_when_short_kbps as f32 * KEPT_UP;
        // What the path carries is its rate over the intervals together. Where that rests on the
        // queue having stood through the latest alone (the frame rate was braked on the first
        // late reply, and a hardware encoder then sent less), it is the rate of the latest: the
        // one before began before there was a queue.
        // Confirmed by the deliveries alone, it is the rate of the short intervals that
        // confirm it: the second before them was before the path fell short.
        let measured = match delivered.confirmed {
            Some(measured) => measured,
            None if queue_stood && !delivered.fell_short => delivered.latest_measured,
            None => delivered.measured,
        };
        let delivered_kbps = Delivery::kbps(measured.0, measured.1);
        let sent_kbps = delivered.sent_kbps;
        // The probe that just came back saw the queue there was when it went out. It was under
        // way for its whole delay, and all that time more went into the path than came out.
        // Of the latest probe, or of the replies the delay is taken from where they say more:
        // they count a probe that is still out, which no delivery has come of.
        let saw = delivered.queue_ms.max(user.delay.avg_delay()) as f32;
        let under_way = user.delay.delay_history.back().copied().unwrap_or_default();
        let under_way = delivered.delay_ms.max(under_way) as f32;
        let growth = (sent_kbps as f32 / delivered_kbps.max(1) as f32 - 1.0).clamp(0.0, 4.0);
        Some(Evidence {
            delivered_kbps,
            sent_kbps,
            fell_short: delivered.fell_short,
            shrinking: delivered.shrinking,
            fell_short_at: delivered.fell_short_at,
            queue_stood,
            nominal_kbps,
            overshoot: self.overshoot(),
            held_up: display.rates.held_up(),
            queue_ms: (saw + under_way * growth) as u32,
            confirmed: delivered.confirmed.is_some(),
            measured,
        })
    }

    /// The way up takes the path's measure and not the table's 150 kbps: the viewer says when
    /// the probes reach it, or asks for more than the presets, which the table was not made for.
    pub(super) fn climbs_by_measure(&self) -> bool {
        self.capacity.recover_probe_kbps.is_some()
            || self.evidence().is_some()
            || self.latest_quality().ratio() > START_RATIO
    }

    // Fork: the fast path is confined to one measurable software VBR stream.
    fn fast_recovery_supported(&self) -> bool {
        self.in_vbr_state()
            && self.capacity_measurable()
            && self.displays.values().all(|display| !display.hardware)
    }

    fn cut_capacity(&mut self, evidence: &Evidence, now: Instant) -> bool {
        if self.fast_recovery_supported()
            && evidence.counts()
            && self.capacity.recover_target.is_none()
            && !self
                .capacity
                .recover_cooldown_until
                .is_some_and(|until| now < until)
        {
            self.capacity.recover_target = Some(self.ratio);
            self.capacity.recover_until = Some(now + RECOVER_FOR);
        }
        let probing = self.capacity.recover_probe_kbps.is_some();
        if probing && evidence.counts() {
            self.log_recovery_blocked(
                format_args!("rollback on capacity cut: {evidence:?}"),
                None,
                None,
            );
        }
        let cut = self.capacity.cut(evidence, now);
        if cut && probing {
            self.keep_under_limits();
        }
        cut
    }

    // Fork: use raw delivery intervals, not the lagging ACK EMA, to reject an overloaded probe.
    fn recover_capacity(&mut self, sent_bytes: usize, elapsed: Duration, has_ack: bool) {
        let Some(target) = self.capacity.recover_target else {
            return;
        };
        if !self.fast_recovery_supported() {
            self.capacity.clear_recovery();
            return;
        }
        let now = self.now();
        // Fork: the deadline is for starting a trial; one under way runs to its end.
        if self.capacity.recover_probe_kbps.is_none()
            && self.capacity.recover_until.is_some_and(|until| now >= until)
        {
            self.capacity.clear_recovery();
            return;
        }
        let nominal = self.bitrate() as f32;
        let Some(user) = self.users.values().next() else {
            return;
        };
        let delivered = user.deliveries.latest(now, nominal * AT_WORK);
        let fell_short = delivered.is_some_and(|delivery| delivery.fell_short);
        let reduced = user.delay.ratio_reduction().is_some();
        let window_blocked = self
            .displays
            .values()
            .any(|display| display.window_blocked_period);
        let congested = user.delay.avg_delay() >= DELAY_THRESHOLD_150MS
            || user.deliveries.queue_ms(now).unwrap_or(0) >= DELAY_THRESHOLD_150MS
            || reduced;
        if self.capacity.recover_probe_kbps.is_some() && (congested || fell_short) {
            self.log_recovery_blocked(
                "rollback",
                Some(sent_bytes as f32 * 8.0 / 1000.0 / elapsed.as_secs_f32()),
                Some(has_ack),
            );
            self.roll_back_recovery();
            return;
        }
        if self
            .capacity
            .recover_next_step
            .is_some_and(|at| now + RECOVER_STEP_SLACK < at)
        {
            return;
        }
        self.capacity.recover_next_step = Some(now + START_STEP_EVERY);
        if self.capacity.recover_probe_kbps.is_some()
            && window_blocked
            && self.capacity.recover_window_blocked
        {
            self.log_recovery_blocked(
                "rollback on repeated window blocking",
                Some(sent_bytes as f32 * 8.0 / 1000.0 / elapsed.as_secs_f32()),
                Some(has_ack),
            );
            self.roll_back_recovery();
            return;
        }
        self.capacity.recover_window_blocked = window_blocked;
        let clean = !congested
            && !window_blocked
            && !fell_short
            && !self.capacity.draining(now)
            && nominal > 0.0
            && sent_bytes as f32 * 8.0 / 1000.0 / elapsed.as_secs_f32() >= nominal * 0.6
            // Fork: keep the legacy path without connection ACK totals on its ordinary climb.
            && has_ack;
        if !clean {
            if self.capacity.recover_probe_kbps.is_none() {
                self.log_recovery_blocked(
                    "not clean",
                    Some(sent_bytes as f32 * 8.0 / 1000.0 / elapsed.as_secs_f32()),
                    Some(has_ack),
                );
            } else if window_blocked {
                self.log_recovery_blocked(
                    "hold on window blocking",
                    Some(sent_bytes as f32 * 8.0 / 1000.0 / elapsed.as_secs_f32()),
                    Some(has_ack),
                );
            }
            self.capacity.recover_clean = 0;
            return;
        }
        self.capacity.recover_clean = self.capacity.recover_clean.saturating_add(1);
        let most = self.most_asked();
        let target = target.min(most);
        // Fork: converting the allowance back to a ratio can round just below the target.
        if self.capacity.recover_probe_kbps.is_some()
            && self.ratio >= target * (1.0 - 4.0 * f32::EPSILON)
        {
            log::info!("qos: fast recovery succeeded at ratio {:.2}", self.ratio);
            self.capacity.forget_ceiling();
            self.capacity.clear_recovery();
            self.keep_under_limits();
            return;
        }
        if self.capacity.recover_probe_kbps.is_none() && self.capacity.recover_clean < 2 {
            return;
        }
        if self.capacity.recover_probe_kbps.is_none() {
            if self
                .capacity
                .recover_cooldown_until
                .is_some_and(|until| now < until)
            {
                return;
            }
            self.capacity.recover_cooldown_until = Some(now + RECOVER_COOLDOWN);
            self.capacity.recover_from = Some(self.ratio);
            log::info!("qos: fast recovery started toward ratio {target:.2}");
        }
        let from = self.ratio;
        self.ratio = (from * START_STEP).min(target);
        self.capacity.recover_probe_kbps =
            Some(nominal * self.ratio / self.bitrate_ratio.max(f32::EPSILON));
        self.keep_under_limits();
        self.note_ratio_change(from, most, false);
    }

    fn log_recovery_blocked(
        &self,
        reason: impl std::fmt::Display,
        sent_kbps: Option<f32>,
        has_ack: Option<bool>,
    ) {
        if self.capacity.recover_target.is_none() {
            return;
        }
        let Some(user) = self.users.values().next() else {
            return;
        };
        let now = self.now();
        let nominal = self.bitrate() as f32;
        let delivered = user.deliveries.latest(now, nominal * AT_WORK);
        hbb_common::throttled_log!(
            START_STEP_EVERY,
            info,
            "qos: fast recovery {reason}: avg_delay={} ms queue_ms={} ms limit={} ms window_blocked={} reduced={} fell_short={} delivery_sent={:?} delivery_received={:?} kbps draining={} sent={:?} min_sent={:.0} nominal={:.0} kbps has_ack={:?}",
            user.delay.avg_delay(),
            user.deliveries.queue_ms(now).unwrap_or(0),
            DELAY_THRESHOLD_150MS,
            self.displays
                .values()
                .any(|display| display.window_blocked_period),
            user.delay.ratio_reduction().is_some(),
            delivered.is_some_and(|delivery| delivery.fell_short),
            delivered.map(|delivery| delivery.sent_kbps),
            delivered.map(|delivery| delivery.latest_kbps),
            self.capacity.draining(now),
            sent_kbps,
            nominal * 0.6,
            nominal,
            has_ack,
        );
    }

    // Fork: a failed trial goes back to where it began, ceiling or not, and says so in the state.
    fn roll_back_recovery(&mut self) {
        let from = self.capacity.recover_from;
        let before = self.ratio;
        self.capacity.fail_recovery();
        self.keep_under_limits();
        if let Some(from) = from {
            self.ratio = self.ratio.min(from);
        }
        if self.ratio < before {
            let most = self.most_asked();
            self.capacity.note_change(before, self.ratio, most, true);
        }
    }

    /// The ratio for confirmed congestion at `ratio`, where the deliveries say what the path
    /// carries; `None` where they do not and the parent's table decides. `Some(ratio)` while the
    /// queue of the last such cut is still being sent.
    pub(super) fn cut_by_delivery(&mut self, ratio: f32, least: f32) -> Option<f32> {
        let now = self.now();
        if self.capacity.draining(now) {
            return Some(ratio);
        }
        let evidence = self.evidence()?;
        // The path has not fallen short again since the stream was brought under what it
        // carried, and delivers more than is sent: the reply was late for the queue of that cut,
        // which is on its way out and took longer than was reckoned. Nothing is cut for it, by
        // the table either. A path that fell short again since (and delivers more than is sent
        // now only because the frame rate was braked), a queue that stands (as much delivered as
        // sent, the replies late all the same) or a send that is held up is another matter, and
        // goes on to be looked at.
        let since_cut = match (self.capacity.cut_at, evidence.fell_short_at) {
            (Some(cut), Some(short)) => short > cut,
            _ => false,
        };
        if self.capacity.has_ceiling()
            && evidence.shrinking
            && evidence.held_up < HELD_UP_SHARE
            && !since_cut
        {
            return Some(ratio);
        }
        if !self.cut_capacity(&evidence, now) {
            return None;
        }
        let allowed = self.capacity.allowed_kbps(now)?;
        // From the ratio the encoder's bitrate is the bitrate of, which is `ratio` unless the
        // video loop has yet to take the last change.
        let to = ratio_for_kbps(
            self.bitrate_ratio,
            evidence.nominal_kbps,
            evidence.overshoot,
            allowed,
        );
        // Down, whatever the sample said, and not below a tenth of where the stream was.
        Some(to.min(ratio).max(ratio * DEEPEST_CUT).max(least))
    }

    /// The next ratio on the way up from `ratio`, every viewer's delay good and the screen
    /// changing; the caller keeps it under `max_ratio`, which this may have raised.
    pub(super) fn raise_by_measure(&mut self, ratio: f32, excess_ms: u32) -> f32 {
        let now = self.now();
        if self.capacity.recover_probe_kbps.is_some() || self.capacity.raise_held(now) {
            return ratio;
        }
        if !self.capacity.has_ceiling() {
            return Capacity::raise_ratio(ratio, excess_ms);
        }
        self.capacity.raise_allowance(now);
        self.keep_under_limits();
        // Under a ceiling the ratio is the one the allowance comes to; the ceiling gone with
        // this step, the ratio goes on from where it is.
        match self.ratio_cap {
            Some(cap) if self.capacity.has_ceiling() => cap,
            _ => ratio,
        }
    }

    /// The ratio to go on with after a viewer set its image quality.
    pub(super) fn ratio_for_target(&mut self) -> f32 {
        let target = self.latest_quality().ratio();
        // Fork: an unchanged target keeps the pending recovery's cap and pacing effective.
        if self.capacity.recover_target.is_some()
            && self.capacity.target == Some(target)
            && self.fast_recovery_supported()
        {
            self.keep_under_limits();
            return self.ratio;
        }
        // Fork: a new target, or a stream the trial is no longer for, ends any recovery.
        self.capacity.clear_recovery();
        self.ratio_cap = None;
        self.pace_kbps = None;
        self.restart_wait_anew();
        // Whether the encoder follows the ratio while it runs is not asked here: the quality may
        // come before the encoder, or while it is being created. One that does not follow takes
        // its target when it says so (`encoder_cannot_follow`).
        self.capacity.on_target(self.ratio, target, self.abr_config)
    }

    /// One second of the climb from the start, for a display that encoded `encoded` frames in it.
    ///
    /// It begins once every viewer's frame rate has done its own start: the two would add up, and
    /// a queue from the bitrate would end the frame rate's start for good. It does not touch
    /// `adjust_ratio_instant`, so a cut that becomes due is not kept waiting by it. A screen that
    /// does not change keeps it waiting; a reply that shows a queue ends it.
    pub(super) fn climb_from_start(&mut self, encoded: usize) {
        if !self.capacity.starting() || self.users.is_empty() {
            return;
        }
        if self.users.values().any(|user| {
            user.delay.delay_history.is_empty() || user.delay.startup_good_samples != u8::MAX
        }) {
            return;
        }
        let excess = self
            .users
            .values()
            .map(|user| user.delay.avg_delay())
            .max()
            .unwrap_or_default();
        if excess >= CLEAN_REPLY_MS {
            let until = self.now() + Duration::from_secs(ADJUST_RATIO_INTERVAL as u64);
            self.capacity.end_start_on_queue(until);
            return;
        }
        if encoded < CHANGING_FRAMES {
            return;
        }
        let (most, now) = (self.max_ratio(), self.now());
        self.ratio = self.capacity.start_step(self.ratio, most, now);
    }

    /// What the video loop of a display measured since it last said: the bytes and the frames
    /// that went out (a frame the encoder left out is none), and how long it waited for its
    /// frames to be taken, in `elapsed`.
    pub fn update_display_rates(
        &mut self,
        video_service_name: &str,
        sent_bytes: usize,
        sent_frames: usize,
        held_up: Duration,
        elapsed: Duration,
    ) {
        self.update_display_rates_with_ack(
            video_service_name,
            sent_bytes,
            sent_frames,
            held_up,
            elapsed,
            None,
        );
    }

    pub fn update_display_rates_with_ack(
        &mut self,
        video_service_name: &str,
        sent_bytes: usize,
        sent_frames: usize,
        held_up: Duration,
        elapsed: Duration,
        delivered_kbps: Option<f32>,
    ) {
        let secs = elapsed.as_secs_f32();
        if secs <= 0.0 {
            return;
        }
        // Fork: connection ACK totals describe one stream only, measured wholly after the change.
        let delivered_kbps = delivered_kbps.filter(|_| {
            self.capacity_measurable() && self.measured_after_topology(elapsed)
        });
        let nominal = self.bitrate();
        let window_oversend = self.restart_only()
            && nominal > 0
            && delivered_kbps.is_some_and(|rate| rate.is_finite() && rate >= nominal as f32 * 1.25);
        let alone = self.displays.len() == 1;
        // What was sent in a second says something of the encoder at its ratio only if it ran at
        // one ratio all through it: the one asked for when the second began (`second_ends`),
        // which the video loop takes with its next frame; a ratio moved since, on a reply, is
        // not that one. An encoder that takes a new bitrate only by being created again runs at
        // the ratio it was created with whatever is asked for, from then on (`encoder_created`).
        let one_fps = self
            .displays
            .get_mut(video_service_name)
            .is_some_and(|display| !std::mem::take(&mut display.fps_moved));
        let one_ratio = self.restart_only() || self.bitrate_ratio == self.ratio_at_rates;
        self.steady_seconds = if one_ratio && one_fps {
            self.steady_seconds.saturating_add(1)
        } else {
            0
        };
        let steady = self.steady_seconds >= 1;
        let Some(display) = self.displays.get_mut(video_service_name) else {
            return;
        };
        let window_wait = Duration::from_millis(display.window_wait_ms);
        let ack_kbps = delivered_kbps;
        let window_blocked = display.window_wait_ms >= WINDOW_WAIT_MEANINGFUL_MS;
        display.window_blocked_period = window_blocked && !window_oversend;
        display.window_wait_ms = 0;
        let delivered_kbps = delivered_kbps.map(|sample| {
            let smoothed = display
                .delivered_kbps
                .map_or(sample, |previous| previous * 0.5 + sample * 0.5);
            display.delivered_kbps = Some(smoothed);
            smoothed
        });
        if delivered_kbps.is_none() {
            display.delivered_kbps = None;
        }
        display.rates.push(
            (sent_bytes as f32 * 8.0 / 1000.0 / secs) as u32,
            held_up.as_secs_f32() / secs,
            // By the second, as the frames are counted elsewhere.
            (sent_frames as f32 / secs).round() as usize,
        );
        // With one encoder its nominal bitrate is the one stored; with more, whose it is is not
        // known here.
        if alone && display.hardware && !window_blocked {
            let fps = encoder_fps(display).unwrap_or(DEFAULT_ENCODER_FPS);
            match display.rates.last_smooth().filter(|_| steady) {
                Some((sent, frames)) => self.capacity.learn_output(sent, frames, nominal, fps),
                None => self.capacity.no_word_of_output(),
            }
        }
        let now = self.now();
        let display = self.displays.get_mut(video_service_name);
        let (limited, window) = display.map_or((false, None), |display| {
            let limited = window_limited(display, now);
            let blocked = display.window_frames.iter().filter(|(_, b)| *b).count();
            let waited: u64 = display.window_waits.iter().map(|(_, ms)| *ms).sum();
            let checks = display.window_limited_checks;
            (limited, Some((display.window_frames.len(), blocked, waited, checks)))
        });
        if self.restart_only() {
            self.note_restart_recovery_second(
                sent_bytes,
                sent_frames,
                held_up,
                elapsed,
                ack_kbps,
                limited && !window_oversend,
                if window_oversend {
                    Duration::ZERO
                } else {
                    window_wait
                },
            );
        }
        // An encoder that takes a bitrate only by being created again has no direct cut: the
        // signal is handed to `restart_only_step`, which reads it within `WINDOW_SIGNAL_FRESH`.
        let signal = self.note_window_signal(limited, delivered_kbps);
        let carried = delivered_kbps
            .zip(self.capacity.ceiling_kbps)
            .is_some_and(|(delivered, ceiling)| !limited && delivered > ceiling);
        self.restart.carried_seconds = if carried {
            self.restart.carried_seconds.saturating_add(1)
        } else {
            0
        };
        // Once a second, while the window holds frames back: every input of the direct cut, so a
        // field log shows which one held it back. Quiet while nothing is held back.
        if let Some((frames, blocked, waited, checks)) =
            window.filter(|&(_, blocked, waited, _)| blocked > 0 || waited > 0)
        {
            log::info!(
                "[WIN-QOS] {video_service_name}: frames {frames} blocked {blocked} waited {waited} ms checks {checks} limited {limited} vbr {} restart_only {} signal {} delivered {:?} kbps nominal {} kbps draining {}",
                self.in_vbr_state(),
                self.restart_only(),
                signal,
                delivered_kbps.map(|rate| rate as u32),
                self.bitrate(),
                self.capacity.draining(now),
            );
        }
        self.cut_on_window(video_service_name, limited, delivered_kbps);
        self.recover_capacity(sent_bytes, elapsed, delivered_kbps.is_some());
        self.keep_under_limits();
    }

    /// The window blocked and the ACKs carried `delivered_kbps` of the `nominal` asked: what the
    /// path carries, as evidence of a confirmed cut.
    fn window_evidence(&self, delivered_kbps: f32, nominal: u32) -> Evidence {
        Evidence {
            delivered_kbps: delivered_kbps as u32,
            sent_kbps: nominal,
            fell_short: true,
            shrinking: false,
            fell_short_at: None,
            queue_stood: true,
            nominal_kbps: nominal,
            overshoot: self.overshoot(),
            held_up: 1.0,
            queue_ms: 0,
            confirmed: true,
            measured: (delivered_kbps as u64 * 125, Duration::from_secs(1)),
        }
    }

    /// The window signal, the rule of `cut_on_window`: limited, and the ACKs carry less than
    /// four fifths of the nominal. Kept for the restart-only path while it holds, dropped when
    /// it does not. `true` when taken.
    fn note_window_signal(&mut self, limited: bool, delivered_kbps: Option<f32>) -> bool {
        let nominal = self.bitrate();
        let signal = (limited && !self.in_vbr_state() && self.restart_only() && nominal > 0)
            .then_some(delivered_kbps)
            .flatten()
            .filter(|rate| rate.is_finite() && *rate > 0.0 && *rate < nominal as f32 * 0.8);
        let taken = signal.is_some();
        self.window_signal = signal.map(|rate| (self.now(), rate));
        taken
    }

    /// The fresh window signal: what the ACKs carried.
    pub(super) fn fresh_window_signal(&self) -> Option<f32> {
        let (at, rate) = self.window_signal?;
        (self.now().saturating_duration_since(at) <= WINDOW_SIGNAL_FRESH).then_some(rate)
    }

    fn cut_on_window(
        &mut self,
        _video_service_name: &str,
        limited: bool,
        delivered_kbps: Option<f32>,
    ) {
        if !limited || !self.in_vbr_state() {
            return;
        }
        let Some(delivered_kbps) = delivered_kbps.filter(|rate| rate.is_finite() && *rate > 0.0)
        else {
            return;
        };
        let nominal = self.bitrate();
        if nominal == 0 || delivered_kbps >= nominal as f32 * 0.8 {
            return;
        }
        // The 200 ms in-flight allowance absorbs an isolated SCTP retransmit. Random 3% loss
        // therefore does not reach this path unless it also keeps the window blocked and leaves
        // the cumulative ACK rate below 80% for the same sustained interval.
        let (from, least, most) = (
            self.ratio,
            self.min_ratio(),
            (self.max_ratio() * MAX_BR_MULTIPLE).max(self.min_ratio()),
        );
        let now = self.now();
        if self.capacity.draining(now) {
            return;
        }
        let evidence = self.window_evidence(delivered_kbps, nominal);
        if !self.cut_capacity(&evidence, now) {
            return;
        }
        let Some(allowed) = self.capacity.allowed_kbps(now) else {
            return;
        };
        let to = ratio_for_kbps(self.bitrate_ratio, nominal, evidence.overshoot, allowed)
            .min(from)
            .max(from * DEEPEST_CUT)
            .max(least)
            .clamp(least, most);
        if to >= from {
            return;
        }
        self.capacity.end_start();
        self.ratio = to;
        self.note_ratio_change(from, most, true);
        self.reset_send_counters();
        self.adjust_ratio_instant = now;
    }

    /// A video loop's second is over and the ratio is what the next one runs at.
    pub(super) fn second_ends(&mut self) {
        self.ratio_at_rates = self.ratio;
    }

    /// The stream's real output stays under the relay's limit and under the path's ceiling, where
    /// the bitrate follows the ratio while the encoder runs. The ratio that comes to is worked
    /// out from where the stream is, every second, so that it closes in on an encoder whose
    /// output is not proportional to the ratio.
    fn keep_under_limits(&mut self) {
        let (nominal, now) = (self.bitrate(), self.now());
        // Every viewer's replies come back clean: the probes meet no queue, so the queue of the
        // last cut is sent, whether the screen changes or not. The probes for the delivery say
        // so too: a cut may come of them while the last reply the delay was taken from is one
        // from before the queue.
        let clean = self.users.values().all(|user| {
            user.delay.avg_delay() < CLEAN_REPLY_MS
                && user.deliveries.queue_ms(now).unwrap_or(0) < CLEAN_REPLY_MS
        });
        if clean && self.capacity.draining(now) {
            self.capacity.queue_sent();
        }
        let limit = match (self.relay_kbps(), self.capacity.allowed_kbps(now)) {
            (Some(relay), Some(path)) => Some(relay.min(path)),
            (relay, path) => relay.or(path),
        };
        let Some(limit) = limit.filter(|_| nominal > 0 && self.in_vbr_state()) else {
            self.ratio_cap = None;
            self.pace_kbps = None;
            return;
        };
        // Each display's video loop is paced for itself: the relay's limit is shared out
        // already, the path's allowance is for all of them.
        let displays = self.displays.len().max(1) as f32;
        let display_limit = match (self.relay_kbps(), self.capacity.allowed_kbps(now)) {
            (Some(relay), Some(path)) => Some(relay.min(path / displays)),
            (relay, path) => relay.or(path.map(|path| path / displays)),
        };
        self.pace_kbps = display_limit.map(|limit| limit * PACE_HEADROOM);
        // From the ratio the encoder's bitrate is the bitrate of: asked twice before the video
        // loop takes a change, the answer is the same.
        let cap = ratio_for_kbps(self.bitrate_ratio, nominal, self.overshoot(), limit);
        let cap = cap.max(self.min_ratio());
        self.ratio_cap = Some(cap);
        let most = self.max_ratio();
        if self.ratio > most {
            self.ratio = most;
        }
    }

    /// The ratio changed in `adjust_ratio`, from `from`; `most` is what the viewer's target and
    /// the relay allowed before it did.
    pub(super) fn note_ratio_change(&mut self, from: f32, most: f32, cut: bool) {
        let to = self.ratio;
        self.capacity.note_change(from, to, most, cut);
        // Fork: this also sees a parent's table reduction without delivery evidence.
        if cut && to < from && self.capacity.recover_target.is_some() {
            self.capacity.recover_clean = 0;
            self.capacity.recover_next_step = Some(self.now() + RECOVER_AFTER_CUT);
            if self.capacity.recover_probe_kbps.is_some() {
                self.log_recovery_blocked("rollback on ratio reduction", None, None);
                self.capacity.fail_recovery();
                self.keep_under_limits();
            }
        }
    }

    /// Bitrate control is on, and every display's encoder takes a new bitrate only by being
    /// created again, which it may be.
    pub fn restart_only(&self) -> bool {
        self.abr_config
            && !self.displays.is_empty()
            && self
                .displays
                .values()
                .all(|display| !display.support_changing_quality && display.restartable)
    }

    /// Only whole seconds from the current encoder count. A missing callback or a restart
    /// breaks the run, so old samples cannot authorize another step at a new bitrate.
    fn note_restart_recovery_second(
        &mut self,
        sent_bytes: usize,
        sent_frames: usize,
        held_up: Duration,
        elapsed: Duration,
        delivered_kbps: Option<f32>,
        limited: bool,
        window_wait: Duration,
    ) {
        let now = self.now();
        let sent = sent_bytes as f32 * 8.0 / 1000.0 / elapsed.as_secs_f32();
        let nominal = self.bitrate();
        let reason = if !self.restart_only() || !self.capacity_measurable() {
            Some("topology")
        } else if elapsed < Duration::from_secs(1) || elapsed > SAMPLE_AGE {
            Some("elapsed")
        } else if !self.measured_after_topology(elapsed) {
            Some("topology")
        } else if !self
            .restart
            .last
            .is_some_and(|last| self.since(last) >= elapsed)
            || self.bitrate_ratio != self.ratio
            || nominal == 0
            || self.displays.values().any(|display| display.restart)
        {
            Some("restarting")
        } else if limited {
            Some("window_limited")
        } else if window_wait >= FAST_BACK_WAIT {
            Some("window_wait")
        } else if held_up >= FAST_BACK_WAIT {
            Some("held_up")
        } else if sent_frames < CHANGING_FRAMES {
            Some("frames")
        } else if sent < nominal as f32 * FAST_BACK_SHARE {
            Some("sent_share")
        } else if delivered_kbps.is_none() {
            Some("ack_missing")
        } else if !delivered_kbps.is_some_and(|rate| {
            rate.is_finite() && rate >= sent * FAST_BACK_SHARE && rate <= sent / FAST_BACK_SHARE
        }) {
            Some("ack_share")
        } else {
            self.users.values().find_map(|user| {
                if user.delay.rtt_calculator.get_rtt().is_none() {
                    Some("rtt_unknown")
                } else {
                    match user.deliveries.0.back() {
                        Some(probe) if now.saturating_duration_since(probe.at) >= elapsed => {
                            Some("probe_stale")
                        }
                        Some(probe) if probe.queue_ms >= CLEAN_REPLY_MS => Some("probe_queue"),
                        Some(_) => None,
                        None => Some("probe_stale"),
                    }
                }
            })
        };
        if let Some(reason) = reason.filter(|_| self.restart.below) {
            hbb_common::throttled_log!(
                Duration::from_secs(5),
                info,
                "qos: fast recovery waits: {reason} (delivered={delivered_kbps:?} sent={sent:.0} nominal={nominal} kbps frames={sent_frames} limited={limited} window_wait={} ms held_up={} ms elapsed={} ms since_restart={:?} ms ratio={:.2}/{:.2} probe_rtt_age_queue={:?})",
                window_wait.as_millis(),
                held_up.as_millis(),
                elapsed.as_millis(),
                self.restart.last.map(|last| self.since(last).as_millis()),
                self.bitrate_ratio,
                self.ratio,
                self.users.values().next().map(|user| (
                    user.delay.rtt_calculator.get_rtt(),
                    user.deliveries.0.back().map(|probe| (
                        now.saturating_duration_since(probe.at).as_millis(),
                        probe.queue_ms,
                    )),
                )),
            );
        }
        let clean = reason.is_none();
        // The video loop measures its second a moment before it is handed here, and starts the
        // next one a moment after: the two clocks differ by less than a millisecond either way,
        // so the slack goes both ways. A missed second is a whole one out.
        let consecutive = self.restart.fast_sample_at.is_some_and(|at| {
            let since = now.saturating_duration_since(at);
            since + RECOVER_STEP_SLACK >= elapsed && since <= elapsed + RECOVER_STEP_SLACK
        });
        // A clean second that breaks a clean run only by when it came: the reasons above do not
        // show it, and it is the one left to tell apart.
        if clean && !consecutive && self.restart.fast_seconds > 0 && self.restart.below {
            hbb_common::throttled_log!(
                Duration::from_secs(5),
                info,
                "qos: fast recovery waits: gap (since last sample {:?} ms, second {} ms, run {})",
                self.restart
                    .fast_sample_at
                    .map(|at| now.saturating_duration_since(at).as_millis()),
                elapsed.as_millis(),
                self.restart.fast_seconds,
            );
        }
        self.restart.fast_seconds = if clean {
            if consecutive {
                self.restart.fast_seconds.saturating_add(1)
            } else {
                1
            }
        } else {
            0
        };
        self.restart.fast_sample_at = Some(now);
    }

    /// One second of bitrate control by restart.
    ///
    /// Down: when congestion is confirmed and the deliveries say what the path carries, straight
    /// to where the stream settles if that is lower by a twentieth or more; and again, no sooner than
    /// `RESTARTS_APART` later, if the encoder then puts out more than that after all (its
    /// bitrate is not proportional to the ratio, and one step does not always get there). Up:
    /// after a wait with every reply good and the screen changing, by half again, and after each
    /// further such wait by half again, until the most the viewer and the relay allow is reached.
    pub(super) fn restart_only_step(&mut self, encoded: usize) {
        let now = self.now();
        let target = self.latest_quality().ratio();
        // Through the relay no more than its limit, which is worked out from where the encoder is.
        let most = self.most_asked();
        self.capacity.end_start();
        if !self.restart.below {
            // Where it always was: the viewer's target, which a change of preset moves; or the
            // relay's limit.
            self.ratio = most;
            self.capacity.lowered = false;
        }
        // Looked at every second, whatever is done in it.
        let (fps_risen, fps_fallen) = self.fps_moved(now);
        let since_restart = self
            .restart
            .last
            .map(|last| now.saturating_duration_since(last));
        let apart = since_restart.map_or(true, |since| since >= RESTARTS_APART);
        // The in-flight window holds the queue short, so the delay and the deliveries may never
        // confirm what the ACKs say: the path carries less than is asked.
        let window = self.fresh_window_signal();
        let confirmed = window.is_some()
            || self
                .users
                .values()
                .any(|user| user.delay.needs_bitrate_reduction())
            || self.confirmed_by_deliveries();
        let evidence = window.map(|rate| self.window_evidence(rate, self.bitrate()));
        if confirmed && self.restart.fast_trial && !self.restart.fast_failed {
            log::info!("qos: fast encoder recovery failed on confirmed congestion; ordinary backoff resumes");
            self.restart.fast_failed = true;
            self.restart.fast_seconds = 0;
        }
        if confirmed && apart && self.restart_down(most, now, evidence) {
            return;
        }
        // The stream may run at more frames than the encoder was created for: it puts out more
        // than it is taken to, and is created again for the frame rate, also on a congested path
        // that a restart for the path was not worth it for. At fewer it puts out less, which is
        // put right where nothing holds it down: held down or congested, that does no harm, and
        // the wait to step back up is not started anew for it. Neither at every move
        // (`FPS_SPAN`).
        let asked = self.displays.values().any(|display| display.restart);
        let fallen = !confirmed && !self.restart.below && fps_fallen;
        if apart && !asked && (fps_risen || fallen) {
            log::info!(
                "qos: encoder created again for {} fps, ratio {:.2}",
                self.highest_fps(),
                self.ratio
            );
            self.request_restart(now);
            return;
        }
        if confirmed {
            return;
        }
        let fast_ready = self.restart.fast_seconds >= FAST_BACK_SECONDS
            && self
                .restart
                .fast_sample_at
                .is_some_and(|at| now.saturating_duration_since(at) <= WINDOW_SIGNAL_FRESH);
        if self.restart.fast_trial && !self.restart.fast_failed && self.ratio >= most && fast_ready
        {
            self.restart.fast_trial = false;
        }
        if !self.restart.below {
            // The viewer moved a custom quality, which the video loop does not create the
            // encoder again for by itself (a slider is dragged through many values), or the
            // relay's limit comes to another ratio now that the encoder's output is known: the
            // loop is asked to here, where the last time is known, so that the encoder's bitrate
            // is the one of the ratio again.
            let band = if most < target { RELAY_BAND } else { 0.01 };
            let moved = self.bitrate() > 0 && (self.bitrate_ratio - most).abs() > most * band;
            let asked = self.displays.values().any(|display| display.restart);
            if moved && apart && !asked {
                if most < target {
                    log::info!(
                        "qos: the relay's limit comes to ratio {most:.2}, the encoder is at {:.2}",
                        self.bitrate_ratio
                    );
                }
                self.request_restart(now);
            }
            return;
        }
        if self.ratio >= most {
            // The viewer's target came down to where the stream is held: nothing is held down
            // any more, and the encoder is created at the target as for any change of it;
            // unless it is there already.
            if self.bitrate_ratio == most {
                self.ratio = most;
                self.restart.below = false;
                self.restart.tried_back = false;
                self.capacity.forget_ceiling();
                self.capacity.lowered = false;
            } else if apart {
                self.restart_to(most, most, now);
            }
            return;
        }
        let closing_in = since_restart.map_or(true, |since| since >= CLOSING_IN_APART);
        if closing_in && self.restart_over_allowance(now) {
            return;
        }
        let waited = since_restart.is_some_and(|since| since >= self.restart.wait_back);
        let good = self
            .users
            .values()
            .all(|user| user.delay.avg_delay() < DELAY_THRESHOLD_150MS);
        // No way back up while the window holds the stream.
        if self.displays.values().any(|display| display.window_blocked_period) {
            return;
        }
        if self.capacity.raised && apart && good && !self.restart.fast_failed {
            // The queue of the cut left faster than the path was taken to carry
            // (`Capacity::passed`): the encoder is created again for what it is known to carry
            // now, without the wait, which is for a path that is not known to carry more.
            self.capacity.raised = false;
            let settled = self.capacity.settled_kbps;
            let (from, nominal) = (self.bitrate_ratio, self.bitrate());
            let to = ratio_for_kbps(from, nominal, self.overshoot_next(), settled).min(most);
            let to = if to >= most * BACK { most } else { to };
            if to >= most {
                self.restart_to(most, most, now);
                return;
            }
            if to * WORTH_A_RESTART > self.ratio {
                // As `restart_to`, but for the ceiling, which is kept: it is what the path was
                // measured to carry and not a try for more, and the encoder is held to it
                // (`restart_over_allowance`).
                let from = self.ratio;
                log::info!("qos: encoder created again for what the path carries now, ratio {from:.2} -> {to:.2}");
                self.ratio = to;
                self.capacity.note_change(from, to, most, false);
                self.request_restart(now);
                return;
            }
        }
        // A fast try that failed holds the next one off until an ordinary step has held for as
        // long as a fast step asks: the path carries more than when it failed, as when the loss
        // that failed it is gone. Not a fast try that failed without a cut (`fast_trial` stays):
        // the stream is still where that try took it.
        if self.restart.fast_failed
            && self.restart.tried_back
            && !self.restart.fast_trial
            && fast_ready
        {
            log::info!(
                "qos: an ordinary step held after a failed fast recovery; fast steps resume"
            );
            self.restart.fast_failed = false;
        }
        if apart && fast_ready && !self.restart.fast_failed && encoded >= CHANGING_FRAMES {
            let from = self.ratio;
            let to = (from * FAST_BACK_STEP).min(most);
            log::info!(
                "qos: encoder created again on the way back (fast), ratio {from:.2} -> {to:.2}"
            );
            self.restart.fast_trial = true;
            self.ratio = to;
            self.capacity.forget_ceiling();
            if to >= most {
                self.restart.below = false;
                self.restart.tried_back = false;
                self.capacity.lowered = false;
            } else {
                self.capacity.note_change(from, to, most, false);
            }
            self.request_restart(now);
            return;
        }
        if !waited || !good || encoded < CHANGING_FRAMES {
            return;
        }
        // By half again; all the way when that comes within reach of the target, which would
        // else cost one more pause for the last tenth.
        let step = self.ratio * STEP_BACK;
        let to = if step >= most * BACK { most } else { step };
        if std::mem::replace(&mut self.restart.tried_back, true) {
            // The try before this one held: the path carries more than it did, and the next
            // wait is the first again.
            self.restart.wait_back = FIRST_WAIT_BACK;
            self.restart.fast_failed = false;
        }
        self.restart_to(to, most, now);
    }

    /// Held down under what the path carried, the encoder puts out more than it was brought
    /// down to: it is created again for what it really puts out. `true` when it is.
    fn restart_over_allowance(&mut self, now: Instant) -> bool {
        // Where the stream settles: such an encoder is not taken lower first to send the queue.
        let Some(allowed) = self.capacity.settled_under_ceiling() else {
            return false;
        };
        // What it puts out at the frame rate the stream runs at when nothing brakes it, as seen
        // of this encoder since it was created.
        let (from, nominal) = (self.bitrate_ratio, self.bitrate());
        let out = nominal as f32 * self.overshoot();
        // Of the encoder that runs at the ratio asked for, not of one about to be replaced.
        let asked = self.displays.values().any(|display| display.restart);
        if nominal == 0 || asked || from != self.ratio || out <= allowed * OVER_LIMIT {
            return false;
        }
        if self.restart.carried_seconds >= CARRIED_SECONDS {
            // The path carries more than it was cut for, with no queue to hold the window up: the
            // narrowing is gone. The stream stays where it is, and comes back up as after any
            // ceiling that is no more; a path that is still narrow is measured afresh.
            log::info!(
                "qos: the path carries more than the {:.0} kbps it was cut for, with the window open: that ceiling is forgotten",
                self.capacity.ceiling_kbps.unwrap_or_default()
            );
            self.capacity.forget_ceiling();
            return false;
        }
        // The next one is created for the frame rate the stream may run at now.
        let to =
            ratio_for_kbps(from, nominal, self.overshoot_next(), allowed).max(self.min_ratio());
        if to > from * NEAR_CEILING {
            // At the floor, or as good as there: another encoder would put out the same.
            return false;
        }
        log::info!(
            "qos: the encoder puts out {out:.0} kbps where {allowed:.0} are allowed: created again, ratio {from:.2} -> {to:.2}"
        );
        self.ratio = to;
        self.request_restart(now);
        true
    }

    /// Congestion is confirmed for an encoder that takes a new bitrate only by restart: if the
    /// deliveries say what the path carries and where the stream settles under it is lower than
    /// where it is by enough to be worth it, the encoder is created again for it, straight there.
    /// `true` when it is.
    fn restart_down(&mut self, most: f32, now: Instant, window: Option<Evidence>) -> bool {
        let Some(evidence) = window.or_else(|| self.evidence()) else {
            return false;
        };
        // Looked at, and left as it was if nothing comes of it.
        let before = self.capacity.clone();
        if !self.capacity.cut(&evidence, now) {
                return false;
        }
        // Where the encoder is, which is the ratio its bitrate belongs to.
        let from = self.bitrate_ratio;
        let to = ratio_for_kbps(
            from,
            evidence.nominal_kbps,
            self.overshoot_next(),
            self.capacity.settled_kbps,
        )
        .max(from * DEEPEST_CUT)
        .max(self.min_ratio());
        if to > from * WORTH_A_RESTART {
            self.capacity = before;
            return false;
        }
        log::info!(
            "qos: the path carried {} kbps of {} sent: encoder created again, ratio {from:.2} -> {to:.2}",
            evidence.delivered_kbps,
            evidence.sent_kbps
        );
        self.ratio = to;
        self.capacity.note_change(from, to, most, true);
        // The wait before the next try grows when a try ended in this cut, not when the cut
        // before it did not go far enough.
        self.restart.wait_back = if std::mem::take(&mut self.restart.fast_trial) {
            self.restart.fast_failed = true;
            self.restart.tried_back = false;
            (self.restart.wait_back.max(FIRST_WAIT_BACK) * 2).min(LONGEST_WAIT_BACK)
        } else if !self.restart.below || self.restart.wait_back.is_zero() {
            FIRST_WAIT_BACK
        } else if std::mem::take(&mut self.restart.tried_back) {
            (self.restart.wait_back * 2).min(LONGEST_WAIT_BACK)
        } else {
            self.restart.wait_back
        };
        self.restart.below = true;
        self.request_restart(now);
        true
    }

    /// The encoder is created again for the ratio `to` on the way back up, of which `most` is
    /// the most the viewer's target and the relay allow.
    fn restart_to(&mut self, to: f32, most: f32, now: Instant) {
        let from = self.ratio;
        log::info!("qos: encoder created again on the way back, ratio {from:.2} -> {to:.2}");
        self.ratio = to;
        // A try of its own: a fast try before it that failed without a cut is over, the stream
        // no longer where it took it, and a cut after this one is not that try's.
        self.restart.fast_trial = false;
        // A try for more than the path carried when the encoder was brought down: what it
        // carried then is no longer what the encoder is held to. If the path carries no more,
        // the next cut says what it does.
        self.capacity.forget_ceiling();
        if to >= most {
            // All the way back.
            self.restart.below = false;
            self.restart.tried_back = false;
            self.capacity.lowered = false;
            self.restart.fast_failed = false;
        } else {
            self.capacity.note_change(from, to, most, false);
        }
        self.request_restart(now);
    }

    /// The viewers changed, or what they ask for: an encoder held down by restart does not wait
    /// out what the path of the viewers before did to it. The stream stays where it is, and the
    /// way back starts with the first wait.
    pub(super) fn restart_wait_anew(&mut self) {
        if self.restart.below {
            self.restart.wait_back = FIRST_WAIT_BACK;
            self.restart.tried_back = false;
        }
    }

    /// The encoders are no longer held down by restart, as when one may no longer be created
    /// again: an encoder this side brought down is created once more, at the target.
    pub(super) fn release_restart_hold(&mut self) {
        if std::mem::take(&mut self.restart.below) {
            let now = self.now();
            self.capacity.forget_ceiling();
            self.request_restart(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inflight_inputs_use_display_limits_and_local_target_without_changing_qos() {
        let mut qos = VideoQoS::default();
        qos.test_now = Some(Instant::now());
        qos.new_display("one".into());
        qos.new_display("two".into());
        qos.users.insert(1, UserData::default());
        qos.user_relayed(1, true);
        qos.store_bitrate(123);
        qos.displays.get_mut("one").unwrap().rates.push(1, 0.0, 1);
        assert_eq!(
            qos.inflight_window_inputs("one", 6_000, &[]),
            (Some(6_000.0), None)
        );
        assert_eq!(qos.inflight_window_inputs("one", 0, &[]), (None, None));
        assert!(qos.capacity.cut(&evidence(8_000, 20_000, 0.0), qos.now()));
        qos.pace_kbps = Some(9_100.0);
        qos.ratio_cap = Some(0.7);
        let ratio = qos.ratio;
        assert_eq!(
            qos.inflight_window_inputs("one", 6_000, &[]).0,
            Some(2_000.0)
        );
        assert_eq!(
            qos.inflight_window_inputs("one", 1_000, &[]).0,
            Some(1_000.0)
        );
        assert_eq!(qos.inflight_window_inputs("one", 0, &[]).0, Some(2_000.0));
        qos.relay_cap_kbps = 3_000;
        assert_eq!(
            qos.inflight_window_inputs("one", 6_000, &[]).0,
            Some(1_500.0)
        );
        qos.relay_cap_kbps = 6_000;
        assert_eq!(
            qos.inflight_window_inputs("one", 6_000, &[]).0,
            Some(2_000.0)
        );
        assert_eq!(qos.capacity.allowed_kbps(qos.now()), Some(4_000.0));
        assert_eq!(qos.pace_kbps, Some(9_100.0));
        assert_eq!(qos.ratio_cap, Some(0.7));
        assert_eq!(qos.ratio, ratio);
        qos.capacity.forget_ceiling();
        assert_eq!(
            qos.inflight_window_inputs("one", 6_000, &[]).0,
            Some(3_000.0)
        );
        assert_eq!(
            qos.inflight_window_inputs("one", 1_000, &[]).0,
            Some(1_000.0)
        );
        assert_eq!(
            qos.inflight_window_inputs("missing", 6_000, &[]),
            (None, None)
        );
    }

    #[test]
    fn inflight_rtt_is_the_largest_subscribed_baseline_without_a_floor() {
        let mut qos = VideoQoS::default();
        qos.new_display("one".into());
        for (id, rtt) in [(1, 5), (2, 90), (3, 500)] {
            let mut user = UserData::default();
            user.delay.rtt_calculator.update(rtt);
            qos.users.insert(id, user);
        }
        qos.users.insert(4, UserData::default());
        qos.users
            .get_mut(&1)
            .unwrap()
            .delay
            .rtt_calculator
            .update(800);
        assert_eq!(
            qos.inflight_window_inputs("one", 0, &[1, 2, 4, 99]).1,
            Some(90)
        );
        assert_eq!(qos.inflight_window_inputs("one", 0, &[1]).1, Some(5));
        assert_eq!(qos.inflight_window_inputs("one", 0, &[4, 99]).1, None);
        assert_eq!(qos.inflight_window_inputs("one", 0, &[]).1, None);
    }

    #[test]
    fn window_wait_accumulates_until_rates_update_and_keeps_last_frame_state() {
        let mut qos = VideoQoS::default();
        qos.new_display("one".into());
        qos.new_display("two".into());
        qos.record_window_wait("missing", Duration::from_millis(50));
        assert_eq!(qos.window_wait("missing"), None);
        assert_eq!(qos.window_wait("one"), Some((0, false)));
        qos.record_window_wait("one", Duration::from_millis(20));
        qos.record_window_wait("one", Duration::from_millis(30));
        assert_eq!(qos.window_wait("one"), Some((50, false)));
        qos.record_window_wait("one", Duration::from_millis(10));
        qos.record_window_wait("two", Duration::from_millis(7));
        qos.record_window_frame("one", true);
        qos.update_display_rates("one", 0, 0, Duration::ZERO, Duration::ZERO);
        assert_eq!(qos.window_wait("one"), Some((60, true)));
        qos.update_display_rates("one", 0, 0, Duration::ZERO, Duration::from_secs(1));
        assert_eq!(qos.window_wait("one"), Some((0, true)));
        assert_eq!(qos.window_wait("two"), Some((7, false)));
        qos.record_window_wait("one", Duration::from_millis(3));
        assert_eq!(qos.window_wait("one"), Some((3, true)));
        qos.record_window_frame("one", false);
        assert_eq!(qos.window_wait("one"), Some((3, false)));
    }

    #[test]
    fn mp2_path_change_forgets_what_the_old_path_delivered() {
        let mut qos = VideoQoS::default();
        qos.test_now = Some(Instant::now());
        qos.on_connection_open(7);
        qos.user_delivery(7, 100_000, Duration::from_secs(1), Duration::from_secs(1), 40);
        qos.capacity.ceiling_kbps = Some(3_000.0);
        assert!(!qos.users[&7].deliveries.0.is_empty());
        // Another viewer's change leaves them alone.
        qos.path_changed(8);
        assert!(!qos.users[&7].deliveries.0.is_empty());
        qos.path_changed(7);
        assert!(qos.users[&7].deliveries.0.is_empty());
        assert_eq!(qos.capacity.ceiling_kbps, None);
    }

    fn evidence(delivered_kbps: u32, sent_kbps: u32, held_up: f32) -> Evidence {
        Evidence {
            delivered_kbps,
            sent_kbps,
            fell_short: (delivered_kbps as f32) < sent_kbps as f32 * KEPT_UP,
            shrinking: delivered_kbps as f32 > sent_kbps as f32 * (2.0 - KEPT_UP),
            fell_short_at: None,
            queue_stood: false,
            nominal_kbps: 20_000,
            overshoot: 1.0,
            held_up,
            queue_ms: 1_000,
            confirmed: false,
            // A second of it.
            measured: (delivered_kbps as u64 * 125, Duration::from_secs(1)),
        }
    }

    #[test]
    fn a_delivery_counts_only_when_the_path_was_full_with_something_to_carry() {
        // The viewer does not say when the probes reach it.
        assert!(!evidence(0, 20_000, 1.0).counts());
        // The encoder at work and less arrived than was sent, much less or a little: the path
        // was full, and what arrived is what it carries.
        assert!(evidence(8_000, 20_000, 0.0).counts());
        assert!(evidence(18_500, 20_000, 0.0).counts());
        // All that was sent arrived: the delay has another cause, and the path carries more.
        assert!(!evidence(19_900, 20_000, 0.0).counts());
        assert!(!evidence(26_000, 20_000, 0.0).counts());
        // A screen that hardly changes: little is sent, the path is not known.
        assert!(!evidence(250, 320, 0.0).counts());
        // The send buffers are full: the encoder is down to the path's pace, far below its
        // bitrate, sent and delivered are the same again, and the wait says why.
        assert!(evidence(4_000, 4_000, 0.5).counts());
    }

    #[test]
    fn a_cut_goes_well_below_what_the_path_carried_then_just_below() {
        let now = Instant::now();
        let mut c = Capacity::default();
        assert!(c.cut(&evidence(8_000, 20_000, 0.0), now));
        // A second of queue is sent in two at half the path's rate. The stream stays there for
        // twice as long, should no reply come back clean before: the queue had grown by the
        // time the reply that showed it was acted on.
        assert_eq!(c.allowed_kbps(now), Some(4_000.0));
        assert!(c.draining(now + Duration::from_millis(3_900)));
        assert_eq!(
            c.allowed_kbps(now + Duration::from_millis(4_100)),
            Some(6_800.0)
        );

        // Six seconds of queue: at a quarter of what the path carries, where it is sent in eight.
        let mut c = Capacity::default();
        let long = Evidence {
            queue_ms: 6_000,
            ..evidence(8_000, 20_000, 0.0)
        };
        assert!(c.cut(&long, now));
        assert_eq!(c.allowed_kbps(now), Some(2_000.0));
        assert!(c.draining(now + Duration::from_millis(15_900)));
        assert!(!c.draining(now + Duration::from_millis(16_100)));
        // A reply that comes back clean met no queue: it is sent, whatever was reckoned.
        c.queue_sent();
        assert!(!c.draining(now + Duration::from_millis(8_500)));
        assert_eq!(
            c.allowed_kbps(now + Duration::from_millis(8_500)),
            Some(6_800.0)
        );
        // And however long the queue, the stream is not kept low for more than half a minute.
        let mut c = Capacity::default();
        let longest = Evidence {
            queue_ms: 60_000,
            ..evidence(8_000, 20_000, 0.0)
        };
        assert!(c.cut(&longest, now));
        assert!(!c.draining(now + LONGEST_DRAIN));
    }

    #[test]
    fn a_queue_that_stood_through_the_interval_says_what_the_path_carries() {
        // The frame rate was braked on the first late reply: a hardware encoder then sent a
        // fifth of its bitrate, less than the path carries, and all of it arrived. But the path
        // had fallen short before, and the replies at both ends of this interval were late.
        let stood = Evidence {
            queue_stood: true,
            ..evidence(8_000, 4_000, 0.0)
        };
        assert!(stood.counts());
        // Without that, such an interval says nothing: the path kept up.
        assert!(!evidence(8_000, 4_000, 0.0).counts());
        let mut c = Capacity::default();
        assert!(c.cut(&stood, Instant::now()));
        assert_eq!(c.ceiling_kbps, Some(8_000.0));
    }

    #[test]
    fn a_delivery_that_does_not_count_leaves_the_table_to_decide() {
        let now = Instant::now();
        let mut c = Capacity::default();
        assert!(!c.cut(&evidence(300, 320, 0.0), now));
        assert!(!c.cut(&evidence(0, 20_000, 0.9), now));
        assert_eq!(c.allowed_kbps(now), None);
    }

    #[test]
    fn a_sample_far_too_low_does_not_take_the_stream_to_the_floor() {
        let now = Instant::now();
        let mut c = Capacity::default();
        // Held up, and 100 kbps arrived of 20 Mbps: believed down to a tenth of where it was,
        // even with a long queue to send.
        let wrong = Evidence {
            queue_ms: 9_000,
            ..evidence(100, 150, 0.9)
        };
        assert!(c.cut(&wrong, now));
        assert_eq!(c.allowed_kbps(now), Some(2_000.0));
        assert_eq!(c.allowed_kbps(now + LONGEST_DRAIN), Some(2_000.0));
        // A sample that is right is believed, however far down it says: 10 of 20 Mbps is 10.
        let mut c = Capacity::default();
        assert!(c.cut(&evidence(10_000, 20_000, 0.0), now));
        assert_eq!(c.ceiling_kbps, Some(10_000.0));
    }

    /// What came in the half second up to `ms`: `bytes`, in `received_ms`, the probe having
    /// met a queue of `queue_ms`.
    fn half(now: Instant, ms: u64, bytes: u64, received_ms: u64, queue_ms: u32) -> Delivery {
        Delivery {
            at: now + Duration::from_millis(ms),
            first_at: now + Duration::from_millis(ms),
            bytes,
            sent: Duration::from_millis(500),
            received: Duration::from_millis(received_ms),
            delay_ms: queue_ms + 20,
            queue_ms,
        }
    }

    #[test]
    fn what_comes_between_probes_half_a_second_apart_is_taken_by_the_second() {
        let now = Instant::now();
        // 8 Mbps in half seconds, all of it there in the time it was sent in, but for the
        // probes' jitter: one 30 ms late, the next on time. Half second by half second the
        // path reads 6% short and then 6% over; by the second it kept up, as it did.
        let mut d = Deliveries::default();
        for (n, received) in [530, 470, 530, 470].into_iter().enumerate() {
            d.push(half(now, 500 * n as u64, 500_000, received, 0));
        }
        let at = now + Duration::from_millis(1_500);
        let said = d.latest(at, 4_000.0).unwrap();
        assert_eq!(
            (said.kbps, said.latest_kbps, said.sent_kbps),
            (8_000, 8_000, 8_000)
        );
        assert!(!said.fell_short && !said.shrinking && said.since_fell_short.is_none());
        assert_eq!(said.latest_received, Duration::from_secs(1));
        // The seconds are counted back from the latest probe, and what does not fill one is
        // left out: with a fifth half second, the last two and the two before them.
        d.push(half(now, 2_000, 500_000, 1_000, 600));
        let said = d.latest(at + Duration::from_millis(500), 4_000.0).unwrap();
        assert_eq!(said.latest_kbps, 8_000_000 / 1_470);
        assert_eq!(said.latest_received, Duration::from_millis(1_470));
        // Late by the second when each probe in it was: this one's first was not.
        assert!(!said.late_since_short && said.since_fell_short.is_none());
        assert_eq!(
            (said.queue_ms, said.delay_ms),
            (600, 620),
            "of the latest probe"
        );
        // A probe a second or more after the last is a second by itself, as it always was.
        let mut d = Deliveries::default();
        d.push(Delivery {
            sent: Duration::from_secs(1),
            ..half(now, 0, 1_000_000, 2_000, 0)
        });
        d.push(half(now, 0, 500_000, 500, 0));
        assert_eq!(d.intervals().len(), 1, "half a second alone is none");
        d.push(half(now, 0, 500_000, 500, 0));
        assert_eq!(d.intervals().len(), 2);
        // Kept: what makes the last three such intervals, and no more.
        let mut d = Deliveries::default();
        for n in 0..10 {
            d.push(half(now, 500 * n, 500_000, 500, 0));
        }
        assert_eq!(d.0.len(), 2 * SAMPLES_KEPT);
        // However long ago it came: on a path that carries a quarter of what is sent, each half
        // second arrives two seconds after the one before it, and the three intervals are
        // there all the same. Taken together, an interval is dated by its first reply as well.
        let mut d = Deliveries::default();
        for n in 0..10 {
            d.push(half(now, 2_000 * n, 500_000, 2_000, 900));
        }
        assert_eq!(d.0.len(), 2 * SAMPLES_KEPT);
        let intervals = d.intervals();
        assert_eq!(intervals.len(), SAMPLES_KEPT);
        assert_eq!(intervals[0].at, now + Duration::from_secs(18));
        assert_eq!(intervals[0].first_at, now + Duration::from_secs(16));
        let said = d.latest(now + Duration::from_secs(18), 4_000.0).unwrap();
        assert!(said.fell_short && said.late_since_short);
        assert_eq!(said.fell_short_at, Some(now + Duration::from_secs(16)));
        // Sixteen at the most, of probes that never make an interval.
        let mut d = Deliveries::default();
        for n in 0..40 {
            d.push(Delivery {
                sent: Duration::from_millis(10),
                ..half(now, 10 * n, 10_000, 10, 0)
            });
        }
        assert_eq!(d.0.len(), MOST_DELIVERIES_KEPT);
        assert!(d.intervals().is_empty());
    }

    #[test]
    fn the_deliveries_confirm_a_path_clearly_short_twice_over_with_a_queue_that_stands() {
        let now = Instant::now();
        let said = |halves: &[(u64, u64, u32)]| {
            let mut d = Deliveries::default();
            // A second in which the path kept up comes first.
            d.push(half(now, 0, 500_000, 500, 0));
            d.push(half(now, 500, 500_000, 500, 0));
            for (n, (bytes, received, queue)) in halves.iter().enumerate() {
                d.push(half(now, 1_000 + 500 * n as u64, *bytes, *received, *queue));
            }
            d.confirmed(4_000.0)
        };
        // 8 Mbps into a path that carries 4: each half second takes a second to arrive, and
        // the probes meet a queue of half a second, then of a second. Confirmed: a megabyte in
        // two seconds, 4 Mbps.
        assert_eq!(
            said(&[(500_000, 1_000, 500), (500_000, 1_000, 1_000)]),
            Some((1_000_000, Duration::from_secs(2)))
        );
        // Once is not twice.
        assert_eq!(said(&[(500_000, 1_000, 500)]), None);
        // A pause: far short, then caught up.
        assert_eq!(said(&[(500_000, 1_400, 900), (500_000, 200, 600)]), None);
        // Short at rates far apart: a pause in one of them, or a probe held back.
        assert_eq!(said(&[(500_000, 2_000, 900), (500_000, 700, 1_100)]), None);
        // A little short: left to the late replies, which are in time for a queue that grows
        // by a twentieth of a second a second.
        assert_eq!(said(&[(500_000, 530, 300), (500_000, 530, 450)]), None);
        // No queue to speak of, or one probe that met none: the path is not full.
        assert_eq!(said(&[(500_000, 1_000, 200), (500_000, 1_000, 390)]), None);
        assert_eq!(said(&[(500_000, 1_000, 100), (500_000, 1_000, 600)]), None);
        // Hardly anything was sent.
        assert_eq!(said(&[(20_000, 1_000, 500), (20_000, 1_000, 1_000)]), None);
    }

    #[test]
    fn what_arrived_until_the_queue_of_a_cut_was_gone_says_what_the_path_carries() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        // Cut for a path that delivered 8 Mbps over a second: a megabyte in it.
        let cut_at = |c: &mut Capacity, at: Instant| {
            c.cut(&evidence(8_000, 20_000, 0.0), at);
            assert_eq!(c.ceiling_kbps, Some(8_000.0));
        };
        let cut = |c: &mut Capacity| cut_at(c, t0);
        // The queue leaves at the 8 Mbps the path was taken to carry: 4 Mbit every half second
        // while it stands, and so much in all when a probe meets none. Nothing changes.
        let mut c = Capacity::default();
        cut(&mut c);
        for _ in 0..5 {
            c.passed(500_000, ms(500), 600, t0);
            assert!(c.passing.is_some());
        }
        c.passed(500_000, ms(500), 10, t0);
        assert_eq!(c.ceiling_kbps, Some(8_000.0));
        assert!(c.passing.is_none() && !c.raised);
        // Said once: what arrives later, with no queue, is what was sent and no more.
        c.passed(5_000_000, ms(500), 10, t0);
        assert_eq!(c.ceiling_kbps, Some(8_000.0));
        // It leaves three times as fast: with the second the cut was made on, 2 MB more in a
        // second come to 16 Mbps. The stream settles under that, and is not kept sending a
        // queue that is gone.
        let mut c = Capacity::default();
        cut(&mut c);
        c.passed(1_500_000, ms(500), 600, t0);
        c.passed(1_500_000, ms(500), 10, t0 + ms(1_000));
        assert_eq!(c.ceiling_kbps, Some(16_000.0));
        assert_eq!(c.settled_kbps, 16_000.0 * BELOW_CAPACITY);
        assert!(c.raised && !c.draining(t0 + ms(1_000)));
        assert_eq!(c.raised_at, Some(t0 + ms(1_000)));
        // The probe the cut was made on was held back for what was lost before it, and what was
        // behind it was there with it: 8 Mbit seem to arrive in the 600 ms after it, 13 Mbps.
        // Counted from the second before, in which the probe was held, it is 16 Mbit in 1.6 s:
        // a quarter more than was taken, not two thirds.
        let mut c = Capacity::default();
        cut(&mut c);
        c.passed(1_000_000, ms(600), 10, t0);
        assert_eq!(c.ceiling_kbps, Some(10_000.0));
        // A fifth more in all is what it was.
        let mut c = Capacity::default();
        cut(&mut c);
        c.passed(1_400_000, ms(1_000), 10, t0);
        assert_eq!(c.ceiling_kbps, Some(8_000.0));
        // A cut made on too short a time to tell a rate by, and a clean probe right after it:
        // nothing is said until there is time enough.
        let mut c = Capacity::default();
        c.cut(
            &Evidence {
                measured: (50_000, ms(50)),
                ..evidence(8_000, 20_000, 1.0)
            },
            t0,
        );
        c.passed(100_000, ms(10), 10, t0);
        assert!(c.passing.is_some());
        assert_eq!(c.ceiling_kbps, Some(8_000.0));
        c.passed(350_000, ms(440), 10, t0);
        assert!(c.passing.is_none());
        assert_eq!(c.ceiling_kbps, Some(8_000.0));
        // Without a cut there is nothing to say.
        let mut c = Capacity::default();
        c.passed(1_000_000, ms(1_000), 10, t0);
        assert_eq!(c.ceiling_kbps, None);
        // A path that falls short again under its ceiling is not asked: it is held to what it
        // carries now, however fast the queue leaves.
        let mut c = Capacity::default();
        cut(&mut c);
        c.passed(3_000_000, ms(1_000), 10, t0);
        assert_eq!(c.ceiling_kbps, Some(16_000.0));
        c.cut(&evidence(6_000, 12_000, 0.0), t0 + ms(20_000));
        assert!(c.passing.is_none());
        c.passed(3_000_000, ms(1_000), 10, t0 + ms(21_000));
        assert_eq!(c.ceiling_kbps, Some(6_000.0));
        assert!(!c.raised);
        // Nor one whose ceiling is gone (an encoder created again on the way back forgets it)
        // within a minute of having been found to carry more; after that it is asked again.
        let mut c = Capacity::default();
        cut(&mut c);
        c.passed(3_000_000, ms(1_000), 10, t0);
        c.forget_ceiling();
        cut_at(&mut c, t0 + ms(20_000));
        assert!(c.passing.is_none());
        c.forget_ceiling();
        cut_at(&mut c, t0 + ASKED_ONCE_IN);
        assert!(c.passing.is_some());
    }

    #[test]
    fn the_way_back_is_fast_to_the_ceiling_then_waits_then_probes() {
        let t0 = Instant::now();
        let mut c = Capacity::default();
        c.cut(&evidence(8_000, 20_000, 0.0), t0);
        assert_eq!(c.ceiling_kbps, Some(8_000.0));
        // While the queue drains nothing rises.
        c.raise_allowance(t0 + Duration::from_secs(1));
        assert_eq!(c.settled_kbps, 6_800.0);
        // A reply comes back clean. Then one step to just under the ceiling, and no further for
        // the half minute.
        c.queue_sent();
        let mut now = t0 + Duration::from_secs(3);
        c.raise_allowance(now);
        assert_eq!(c.settled_kbps, 7_200.0);
        while now < t0 + FIRST_HOLD {
            c.raise_allowance(now);
            assert_eq!(c.settled_kbps, 7_200.0);
            now += Duration::from_secs(3);
        }
        // Then a twentieth of the ceiling at a time, and a tenth past it the ceiling is gone.
        c.raise_allowance(now);
        assert_eq!(c.settled_kbps, 7_600.0);
        for _ in 0..3 {
            now += Duration::from_secs(3);
            c.raise_allowance(now);
        }
        assert_eq!(c.settled_kbps, 8_800.0);
        assert!(c.has_ceiling(), "at a tenth past it, not past that yet");
        c.raise_allowance(now + Duration::from_secs(3));
        assert!(!c.has_ceiling());
        assert_eq!(c.allowed_kbps(now), None);
    }

    #[test]
    fn a_ceiling_met_again_is_waited_at_longer() {
        let t0 = Instant::now();
        let mut c = Capacity::default();
        c.cut(&evidence(8_000, 20_000, 0.0), t0);
        assert_eq!(c.hold, FIRST_HOLD);
        c.cut(&evidence(7_500, 8_000, 0.4), t0);
        assert_eq!(c.hold, LONGEST_HOLD.min(FIRST_HOLD * 2));
        for _ in 0..5 {
            c.cut(&evidence(7_500, 8_000, 0.4), t0);
        }
        assert_eq!(c.hold, LONGEST_HOLD);
        // Gone and met anew, the wait starts over.
        c.forget_ceiling();
        c.cut(&evidence(8_000, 20_000, 0.0), t0);
        assert_eq!(c.hold, FIRST_HOLD);
    }

    #[test]
    fn a_high_target_is_climbed_to_and_a_preset_is_taken_at_once() {
        let t0 = Instant::now();
        let mut c = Capacity::default();
        // The session's first target, the balanced preset: as it always was.
        assert_eq!(c.on_target(0.67, 0.67, true), 0.67);
        assert!(!c.starting());
        // Raised to a custom 6: from where the stream is.
        assert_eq!(c.on_target(0.67, 6.0, true), 0.67);
        assert!(c.starting());
        // The same target again, say with another option: nothing starts over.
        c.end_start();
        assert_eq!(c.on_target(3.0, 6.0, true), 3.0);
        assert!(!c.starting());
        // Lowered to a preset: at once, and again each time it is set, as it always was.
        assert_eq!(c.on_target(3.0, 1.5, true), 1.5);
        assert_eq!(c.on_target(0.9, 1.5, true), 1.5);
        assert!(!c.starting());

        // A session that opens with a high target starts at the best preset's level, and takes
        // one step a second however often it is asked.
        let mut c = Capacity::default();
        assert_eq!(c.on_target(0.67, 6.0, true), START_RATIO);
        assert!(c.starting());
        let (mut ratio, mut steps) = (START_RATIO, 0);
        for half_second in 0.. {
            let now = t0 + Duration::from_millis(500 * half_second);
            let next = c.start_step(ratio, 6.0, now);
            steps += (next != ratio) as u32;
            ratio = next;
            if !c.starting() {
                break;
            }
            assert!(half_second < 20);
        }
        assert_eq!((ratio, steps), (6.0, 4), "1.5, 2.25, 3.4, 5.1, 6");

        // Where the bitrate cannot follow from second to second, the target is taken at once.
        let mut c = Capacity::default();
        assert_eq!(c.on_target(0.67, 6.0, false), 6.0);
        assert!(!c.starting());
    }

    #[test]
    fn lowered_is_a_cut_of_a_fifth_that_is_not_back() {
        let mut c = Capacity::default();
        // The table's five percent is not worth a word.
        c.note_change(6.0, 5.7, 6.0, true);
        assert!(!c.lowered());
        c.note_change(6.0, 2.0, 6.0, true);
        assert!(c.lowered());
        c.note_change(2.0, 4.0, 6.0, false);
        assert!(c.lowered(), "on the way back, not there yet");
        c.note_change(4.0, 5.5, 6.0, false);
        assert!(!c.lowered());
        // The climb from the start is not a cut.
        c.note_change(1.5, 2.25, 6.0, false);
        assert!(!c.lowered());
    }

    /// Seconds of (kbps sent, share held up, frames sent).
    fn rates(seconds: &[(u32, f32, usize)]) -> Rates {
        let mut rates = Rates::default();
        for (sent, held, frames) in seconds {
            rates.push(*sent, *held, *frames);
        }
        rates
    }

    #[test]
    fn what_a_hardware_encoder_puts_out_goes_with_the_frame_rate() {
        let mut c = Capacity::default();
        // Asked for 10 Mbps at sixty frames a second, it puts out 20: its rate control is set
        // for thirty, and every frame gets a thirtieth of the bitrate. That is what is taken of
        // a hardware encoder until it shows otherwise, so the first second says it.
        c.learn_output(20_000, 60, 10_000, 30);
        assert_eq!(c.overshoot(60, 30), 2.0);
        // The scatter of one second to the next is not taken for a change.
        c.learn_output(21_000, 60, 10_000, 30);
        c.learn_output(19_000, 60, 10_000, 30);
        assert_eq!(c.overshoot(60, 30), 2.0);
        // Nor is one second of many key frames, or one of an easy picture.
        c.learn_output(30_000, 60, 10_000, 30);
        c.learn_output(20_000, 60, 10_000, 30);
        c.learn_output(12_000, 60, 10_000, 30);
        c.learn_output(20_000, 60, 10_000, 30);
        assert_eq!(c.overshoot(60, 30), 2.0);
        // Nor two seconds that are not one after the other.
        c.learn_output(30_000, 60, 10_000, 30);
        c.no_word_of_output();
        c.learn_output(30_000, 60, 10_000, 30);
        assert_eq!(c.overshoot(60, 30), 2.0);
        c.no_word_of_output();
        // A late reply brakes the frame rate for some seconds, and it puts out less: it is
        // still reckoned at the sixty the stream comes back to.
        c.learn_output(10_000, 30, 10_000, 30);
        c.learn_output(5_000, 15, 10_000, 30);
        assert_eq!(c.overshoot(60, 30), 2.0);
        // A picture that changes thirty times a second, for good: it keeps to its bitrate.
        for _ in 0..FRAME_RATE_SECONDS {
            c.learn_output(10_000, 30, 10_000, 30);
        }
        assert_eq!(c.overshoot(60, 30), 1.0);
        // An encoder that puts out half again a frame, whatever the frame rate; by the lesser
        // of the two seconds that say so.
        c.learn_output(16_000, 30, 10_000, 30);
        c.learn_output(15_000, 30, 10_000, 30);
        assert_eq!(c.overshoot(60, 30), 1.5);
        // Nothing is made of more than three times its bitrate.
        for _ in 0..FRAME_RATE_SECONDS {
            c.learn_output(50_000, 60, 10_000, 30);
        }
        assert_eq!(c.overshoot(60, 30), MOST_OVERSHOOT);
        // A software encoder comes in its place.
        c.forget_output();
        assert_eq!(c.overshoot(60, 30), 1.0);
    }

    #[test]
    fn a_second_of_few_frames_or_held_up_says_nothing_of_the_encoder() {
        // Asked for 240 kbps of a picture it cannot make a frame of under 320 kbit, a software
        // encoder sends a frame in some seconds, two in others, none in others.
        for second in [(640, 0.0, 2), (0, 0.0, 0), (320, 0.0, 1), (2_880, 0.0, 9)] {
            assert_eq!(
                rates(&[second]).last_smooth().map(|(kbps, _)| kbps),
                None,
                "{second:?}"
            );
        }
        // Held up by the path, the loop sends what the path takes and not what the encoder would.
        assert_eq!(
            rates(&[(40_000, 0.6, 60)])
                .last_smooth()
                .map(|(kbps, _)| kbps),
            None
        );
        // Sixty frames with nothing in the way: that is the encoder.
        assert_eq!(
            rates(&[(20_000, 0.1, 60)])
                .last_smooth()
                .map(|(kbps, _)| kbps),
            Some(20_000)
        );
        // It is the last second that is asked about.
        let seconds = [(20_000, 0.0, 60), (640, 0.0, 2)];
        assert_eq!(rates(&seconds).last_smooth().map(|(kbps, _)| kbps), None);
    }

    #[test]
    fn the_rate_delivered_is_taken_over_both_intervals_and_a_pause_is_not_a_full_path() {
        let now = Instant::now();
        let delivery = |bytes, sent_ms, received_ms| Delivery {
            at: now,
            first_at: now,
            bytes,
            sent: Duration::from_millis(sent_ms),
            received: Duration::from_millis(received_ms),
            delay_ms: 0,
            queue_ms: 0,
        };
        // A megabyte a second (8 Mbps) into a path that carries half of it. What was lost on the
        // way is sent again and holds the first probe back: the first megabyte reads 2.6 s, the
        // second 1.4 s, four seconds for the two as it was.
        let mut d = Deliveries::default();
        d.push(delivery(1_000_000, 1_000, 2_600));
        d.push(delivery(1_000_000, 1_000, 1_400));
        let said = d.latest(now, 4_000.0).unwrap();
        assert_eq!(said.kbps, 4_000, "not the 5714 of the shorter interval");
        assert!(said.fell_short && !said.shrinking);
        assert_eq!(
            said.since_fell_short, None,
            "it is the latest that fell short"
        );
        // After a pause the path catches up: it did not fall short in every interval, and in
        // the latest it kept up.
        let mut d = Deliveries::default();
        d.push(delivery(1_000_000, 1_000, 3_000));
        d.push(delivery(1_000_000, 1_000, 500));
        let said = d.latest(now, 4_000.0).unwrap();
        assert!(!said.fell_short && said.shrinking);
        // A screen that hardly changed, then one that moves: the interval before says nothing
        // of the path. The rate is that of the latest alone, and the path is not taken to have
        // fallen short interval after interval for the little that came late in the first.
        let mut d = Deliveries::default();
        d.push(delivery(12_500, 1_000, 1_250));
        d.push(delivery(1_000_000, 1_000, 2_000));
        let said = d.latest(now, 4_000.0).unwrap();
        assert_eq!(said.kbps, 4_000, "not the 2492 of the two together");
        assert!(!said.fell_short && said.since_fell_short.is_none());
        // Full in the first interval; in the next two a quarter as much is sent (the frame rate
        // was braked) and arrives in a quarter of the time: the queue is on its way out, and
        // the path is as busy as it was.
        let mut d = Deliveries::default();
        d.push(delivery(1_000_000, 1_000, 2_000));
        d.push(delivery(250_000, 1_000, 500));
        let said = d.latest(now, 4_000.0).unwrap();
        assert!(!said.fell_short && said.shrinking);
        assert_eq!(said.since_fell_short, Some(1));
        assert_eq!(said.latest_kbps, 4_000);
        assert!(said.latest_received >= TIMED);
        d.push(delivery(250_000, 1_000, 500));
        assert_eq!(d.latest(now, 4_000.0).unwrap().since_fell_short, Some(2));
        // One more and it is no longer known when the path fell short.
        d.push(delivery(250_000, 1_000, 500));
        assert_eq!(d.latest(now, 4_000.0).unwrap().since_fell_short, None);
        // An old word says nothing of now.
        assert!(d
            .latest(now + SAMPLE_AGE + Duration::from_millis(1), 4_000.0)
            .is_none());
    }

    #[test]
    fn the_ratio_for_a_limit_closes_in_on_an_encoder_that_is_not_proportional() {
        // An encoder whose bitrate per ratio falls as the ratio rises, as the hardware ones':
        // 2073 kbps × ratio × (1 + 1 / (1 + (2073 × ratio − 2000) / 1000)).
        let nominal = |ratio: f32| {
            let base = 2073.0 * ratio;
            let factor = if base > 2000.0 {
                1.0 + 1.0 / (1.0 + (base - 2000.0) * 0.001)
            } else {
                2.0
            };
            (base * factor) as u32
        };
        for (from, limit) in [(1.5, 10_000.0), (6.0, 1_700.0)] {
            let mut ratio = from;
            for _ in 0..4 {
                ratio = ratio_for_kbps(ratio, nominal(ratio), 1.0, limit);
            }
            let kbps = nominal(ratio) as f32;
            assert!(
                (kbps - limit).abs() < limit * 0.02,
                "{kbps} for {limit} at ratio {ratio}"
            );
        }
    }
}
