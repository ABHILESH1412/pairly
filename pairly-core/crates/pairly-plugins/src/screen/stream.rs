//! A screen on its way to one viewer: which pictures are worth sending, and how many bits the
//! link takes.
//!
//! A link slower than its stream shows in two places: pictures wait here to be written, and what
//! was written takes longer and longer to arrive (see [`Flow`]). Playing all that out would leave
//! the viewer further and further behind, so a stream that's too late skips to the present, and
//! takes fewer bits from then on.

use std::collections::VecDeque;
use std::time::Duration;

use pairly_core::Flow;
use tokio::time::Instant;

/// How long a picture may wait to be written before the sharer skips ahead. Longer over the
/// internet: there a key frame takes a good part of a second to leave, and skipping because of
/// it would only call for the next one.
const MAX_WAIT: Duration = Duration::from_millis(300);
const MAX_WAIT_INTERNET: Duration = Duration::from_secs(1);
/// How far behind its best a link may be before the sharer skips ahead.
const MAX_LAG: Duration = Duration::from_millis(1200);
/// How often the link is checked, and how often while waiting for it to be clear.
const CHECK: Duration = Duration::from_millis(500);
const CHECK_CLEAR: Duration = Duration::from_millis(100);

/// What becomes of a picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pass {
    Send,
    /// It builds on a picture that was lost, or would only wait behind others.
    Skip,
    /// The same, and the encoder should make a key frame now.
    AskForKey,
}

pub struct Stream {
    /// The link it goes over (see [`pairly_core::PluginCtx::link_number`]).
    pub link: u64,
    internet: bool,
    /// Pictures were lost (or the stream is new): nothing more goes out until a key frame.
    behind: Option<Behind>,
    /// When each picture was queued, for the ones that may still be waiting (oldest first).
    queued: VecDeque<Instant>,
    pub rate: Rate,
}

#[derive(Clone, Copy, Default)]
struct Behind {
    /// What was sent before this has to arrive first: the key frame would only wait behind it.
    clear: Option<Instant>,
    /// The encoder was asked for the key frame.
    asked: bool,
}

impl Stream {
    pub fn new(link: u64, internet: bool, rate: Rate) -> Self {
        Self {
            link,
            internet,
            behind: Some(Behind::default()),
            queued: VecDeque::new(),
            rate,
        }
    }

    /// How often to check the link at the moment.
    pub fn check_every(&self) -> Duration {
        if self.is_waiting() {
            CHECK_CLEAR
        } else {
            CHECK
        }
    }

    /// Nothing at all should be sent: the link is still busy with what it has.
    pub fn is_waiting(&self) -> bool {
        self.behind.is_some_and(|b| b.clear.is_some())
    }

    /// Whether a picture should go out now, with `left` earlier ones still waiting here.
    pub fn picture(&mut self, key: bool, left: usize, flow: Flow, now: Instant) -> Pass {
        let wait = self.longest_wait(left, now);
        if let Some(behind) = &mut self.behind {
            if let Some(since) = behind.clear {
                if flow.arrived.is_none_or(|arrived| arrived < since) {
                    return Pass::Skip;
                }
                behind.clear = None;
            }
            if key {
                self.behind = None;
                self.rate.resume(now);
                return Pass::Send;
            }
            return if std::mem::replace(&mut behind.asked, true) {
                Pass::Skip
            } else {
                Pass::AskForKey
            };
        }
        let late = flow.lag + wait;
        self.rate.watch(late, now);
        if flow.lag > MAX_LAG {
            self.rate.lower(late, now);
            self.behind = Some(Behind {
                clear: Some(now),
                asked: false,
            });
            return Pass::Skip;
        }
        let max_wait = if self.internet {
            MAX_WAIT_INTERNET
        } else {
            MAX_WAIT
        };
        if wait > max_wait {
            self.rate.lower(late, now);
            // A key frame takes the place of the ones waiting.
            if !key {
                self.behind = Some(Behind {
                    clear: None,
                    asked: true,
                });
                return Pass::AskForKey;
            }
        }
        Pass::Send
    }

    /// Something was queued; `left` counts what waits here now.
    pub fn sent(&mut self, left: usize, now: Instant) {
        // (Not more than there are: a key frame takes the place of others.)
        let before = self.queued.len().min(left.saturating_sub(1));
        self.queued.drain(..self.queued.len() - before);
        self.queued.push_back(now);
    }

    /// How long the oldest of the `left` pictures still waiting has been.
    fn longest_wait(&mut self, left: usize, now: Instant) -> Duration {
        let sent = self.queued.len().saturating_sub(left);
        self.queued.drain(..sent);
        self.queued
            .front()
            .map_or(Duration::ZERO, |queued| now.duration_since(*queued))
    }
}

/// The bits a stream takes: as many as its quality calls for, or fewer while its link can't
/// keep up with that.
///
/// Over the internet it starts gently, and goes up quickly as long as the link takes it: too
/// much at once would stand in line for seconds. Whenever it's too much, it goes down to about
/// what the link takes, and after a while without trouble a little up again. A rate that proves
/// too much after going up is only left again: the one before was fine, and it takes longer
/// until the next try.
#[derive(Debug, Clone, Copy)]
pub struct Rate {
    /// What the quality calls for, in kilobits per second.
    full: u32,
    /// What the link takes.
    kbit: u32,
    /// What the encoder was told last, since it started.
    told: Option<u32>,
    internet: bool,
    /// Not known yet whether the link takes the full rate.
    starting: bool,
    /// The rate it last went up from, until the new one has proved right.
    before: Option<u32>,
    /// Trouble until then is still because of the rate before.
    settled: Option<Instant>,
    /// Without trouble until then it goes up.
    next: Option<Instant>,
    patience: Duration,
    /// When the link was last clear.
    clear: Option<Instant>,
    /// The least it was behind since the last look at it (and when the next one is), and the
    /// least before that. A key frame makes any link lag for a moment: one that can't keep up
    /// is one that doesn't get clear in between.
    least: Option<(Duration, Instant)>,
    least_before: Duration,
}

impl Rate {
    /// Most mobile connections take this many kilobits per second.
    const GENTLE: u32 = 1500;
    /// With fewer for the picture, the 384 of the sound are a good part of what the link takes.
    const NARROW: u32 = 1000;
    /// How long a change takes to show.
    const SETTLE: Duration = Duration::from_secs(3);
    const PATIENCE: Duration = Duration::from_secs(6);
    const MAX_PATIENCE: Duration = Duration::from_secs(150);
    /// Long enough for a key frame and what drains after it.
    const LOOK: Duration = Duration::from_secs(2);
    /// Less behind than this, a link is clear, and may take more.
    const CLEAR: Duration = Duration::from_millis(120);
    /// Never less behind than this, and getting worse, it's too slow; and in any case than this.
    const LATE: Duration = Duration::from_millis(350);
    const WORSE: Duration = Duration::from_millis(50);
    const TOO_LATE: Duration = Duration::from_millis(700);
    /// Going from clear to late quicker than this, it stood still.
    const STALL: Duration = Duration::from_millis(550);

    pub fn new(full: u32, internet: bool) -> Self {
        let kbit = if internet {
            full.min(Self::GENTLE)
        } else {
            full
        };
        Self {
            full,
            kbit,
            told: None,
            internet,
            starting: kbit < full,
            before: None,
            settled: None,
            next: None,
            patience: Self::PATIENCE,
            clear: None,
            least: None,
            least_before: Duration::ZERO,
        }
    }

    /// The same link gets a video of another quality, from an encoder that starts anew.
    pub fn with_full(self, full: u32) -> Self {
        let slowed = self.kbit < self.full && !self.starting;
        let kbit = if slowed || self.internet {
            self.kbit.clamp(Self::floor(full), full)
        } else {
            full
        };
        Self {
            full,
            kbit,
            told: None,
            starting: !slowed && kbit < full,
            before: None,
            ..self
        }
    }

    /// What the link took is no guide to the next one: all over again.
    pub fn on_another_link(&self, internet: bool) -> Self {
        Self::new(self.full, internet)
    }

    /// Below this a picture is hardly worth looking at.
    fn floor(full: u32) -> u32 {
        (full / 6).max(150).min(full)
    }

    pub fn kbit(&self) -> u32 {
        self.kbit
    }

    /// The sound should take less as well.
    pub fn light_sound(&self) -> bool {
        self.internet && self.kbit < Self::NARROW
    }

    /// What the encoder should be told, if that's something new.
    pub fn news(&mut self) -> Option<u32> {
        (self.told.replace(self.kbit) != Some(self.kbit)).then_some(self.kbit)
    }

    /// It's too much for the link, which is this far behind now.
    fn lower(&mut self, late: Duration, now: Instant) {
        if self.settled.is_some_and(|settled| now < settled) {
            return;
        }
        self.starting = false;
        if let Some(before) = self.before.take() {
            self.kbit = before;
            self.patience = (self.patience * 2).min(Self::MAX_PATIENCE);
        } else {
            // Since the link was clear, each second brought this much more than it could take.
            // (What's late by a second now was sent a second ago.)
            let took = self.clear.map_or(Duration::ZERO, |clear| {
                now.duration_since(clear).saturating_sub(late)
            });
            let part = if took > Self::STALL {
                // A little below what it takes, to get clear.
                let over = late.as_secs_f32() / took.as_secs_f32();
                (0.85 / (1.0 + over)).clamp(0.3, 0.8)
            } else {
                // Nothing got through: that says little about its speed.
                0.5
            };
            self.kbit = ((self.kbit as f32 * part) as u32).max(Self::floor(self.full));
        }
        self.settled = Some(now + Self::SETTLE);
        self.next = Some(now + self.patience);
        self.least = None;
    }

    /// The stream goes on after standing still: the link is clear.
    fn resume(&mut self, now: Instant) {
        self.settled = None;
        self.next = Some(now + self.patience);
        self.clear = Some(now);
        self.least = None;
        self.least_before = Duration::ZERO;
    }

    /// The link is clear: perhaps it takes more by now.
    fn raise(&mut self, late: Duration, now: Instant) {
        if self.starting {
            // (Also clear at this moment: the last step up may be too much already.)
            if late < Self::CLEAR {
                self.kbit = (self.kbit * 3 / 2).min(self.full);
                self.starting = self.kbit < self.full;
            }
            return;
        }
        if self.next.is_some_and(|next| now < next) {
            return;
        }
        if self.before.take().is_some() {
            // The last step up was fine, then.
            self.patience = (self.patience * 2 / 3).max(Self::PATIENCE);
        }
        if self.kbit < self.full {
            self.before = Some(self.kbit);
            self.kbit = (self.kbit + (self.kbit / 7).max(50)).min(self.full);
            self.next = Some(now + self.patience);
        }
    }

    /// To be told with every picture how far behind the link is.
    fn watch(&mut self, late: Duration, now: Instant) {
        if late < Self::CLEAR || self.clear.is_none() {
            self.clear = Some(now);
        }
        let (least, look) = match self.least {
            Some((least, look)) => (least.min(late), look),
            None => (late, now + Self::LOOK),
        };
        self.least = Some((least, look));
        if now < look {
            return;
        }
        let before = std::mem::replace(&mut self.least_before, least);
        self.least = None;
        if least > Self::TOO_LATE || (least > Self::LATE && least > before + Self::WORSE) {
            self.lower(late, now);
        } else if least < Self::CLEAR {
            self.raise(late, now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn the_wait_is_the_oldest_pictures() {
        let start = Instant::now();
        let at = |ms| start + MS * ms;
        let mut stream = Stream::new(1, false, Rate::new(6000, false));
        for (left, ms) in [(1, 0), (2, 33), (3, 66)] {
            stream.sent(left, at(ms));
        }
        assert_eq!(stream.longest_wait(3, at(100)), MS * 100);
        // Two went out meanwhile.
        assert_eq!(stream.longest_wait(1, at(100)), MS * 34);
        assert_eq!(stream.longest_wait(0, at(500)), Duration::ZERO);
        // A key frame in place of all that waited.
        for (left, ms) in [(1, 600), (2, 633), (1, 666)] {
            stream.sent(left, at(ms));
        }
        assert_eq!(stream.longest_wait(1, at(700)), MS * 34);
    }

    #[test]
    fn a_late_stream_skips_to_the_present() {
        let start = Instant::now();
        let at = |ms| start + MS * ms;
        let clear = Flow::default();
        for (internet, max) in [(false, 300), (true, 1000)] {
            let mut stream = Stream::new(1, internet, Rate::new(6000, false));
            assert_eq!(stream.rate.news(), Some(6000));
            // It starts at a key frame.
            assert_eq!(stream.picture(false, 0, clear, at(0)), Pass::AskForKey);
            assert_eq!(stream.picture(false, 0, clear, at(1)), Pass::Skip);
            assert_eq!(stream.picture(true, 0, clear, at(2)), Pass::Send);
            stream.sent(1, at(2));
            // That one doesn't leave.
            assert_eq!(stream.picture(false, 1, clear, at(max)), Pass::Send);
            stream.sent(2, at(max));
            assert_eq!(
                stream.picture(false, 2, clear, at(max + 3)),
                Pass::AskForKey
            );
            assert_eq!(stream.picture(false, 2, clear, at(max + 4)), Pass::Skip);
            let news = stream.rate.news().expect("it takes fewer bits now");
            assert!((3000..=4800).contains(&news), "{news}");
            assert_eq!(stream.rate.news(), None);
            assert_eq!(stream.picture(true, 2, clear, at(max + 5)), Pass::Send);
        }
    }

    #[test]
    fn a_late_link_gets_clear_first() {
        let start = Instant::now();
        let at = |ms| start + MS * ms;
        let flow = |lag, arrived| Flow {
            lag: MS * lag,
            arrived: Some(at(arrived)),
        };
        let mut stream = Stream::new(1, true, Rate::new(1200, true));
        assert_eq!(stream.rate.news(), Some(1200));
        assert_eq!(stream.picture(true, 0, flow(0, 0), at(0)), Pass::Send);
        assert_eq!(
            stream.picture(false, 0, flow(1200, 0), at(2000)),
            Pass::Send
        );
        assert!(!stream.is_waiting());
        assert_eq!(
            stream.picture(false, 0, flow(1201, 800), at(2001)),
            Pass::Skip
        );
        assert!(stream.is_waiting());
        assert!(stream.rate.news().is_some_and(|kbit| kbit <= 960));
        // Not even a key frame would arrive any sooner.
        assert_eq!(
            stream.picture(true, 0, flow(1300, 1900), at(3000)),
            Pass::Skip
        );
        assert_eq!(
            stream.picture(false, 0, flow(900, 2001), at(3100)),
            Pass::AskForKey
        );
        assert!(!stream.is_waiting());
        assert_eq!(
            stream.picture(false, 0, flow(0, 3000), at(3200)),
            Pass::Skip
        );
        assert_eq!(stream.picture(true, 0, flow(0, 3000), at(3300)), Pass::Send);
        assert_eq!(stream.rate.news(), None);
    }

    /// A connection that passes on `kbit(second)` kilobits per second, whatever it's given, and
    /// a stream over it.
    struct Simulation {
        /// Seconds with the picture more than a second late, or standing still: at first (half
        /// a minute), and from then on.
        bad: [f64; 2],
        /// The rate at the end of each second.
        rates: Vec<u32>,
    }

    fn simulate(full: u32, fps: u32, seconds: u32, kbit: impl Fn(u32) -> f64) -> Simulation {
        const RTT: f64 = 0.3;
        let start = Instant::now();
        let at = |s: f64| start + Duration::from_secs_f64(s);
        let mut stream = Stream::new(1, true, Rate::new(full, true));
        let mut encoder = f64::from(stream.rate.kbit());
        let (mut key_wanted, mut since_key) = (true, 0);
        // Kilobits given to the connection, and passed on by it.
        let (mut given, mut passed) = (0.0_f64, 0.0_f64);
        // Keepalives: when each was sent and after how many kilobits, then when it's answered.
        let mut asked = VecDeque::new();
        let mut answers = VecDeque::new();
        let mut last_asked = f64::MIN;
        let mut answered = None::<(f64, f64)>;
        let mut result = Simulation {
            bad: [0.0; 2],
            rates: Vec::new(),
        };
        let step = 1.0 / f64::from(fps);
        for n in 0..seconds * fps {
            let now = f64::from(n) * step;
            let speed = kbit(n / fps);
            passed = given.min(passed + speed * step);
            if now >= last_asked + stream.check_every().as_secs_f64() {
                last_asked = now;
                asked.push_back((now, given));
            }
            while let Some((sent, _)) = asked.pop_front_if(|(_, after)| *after <= passed) {
                answers.push_back((sent, now + RTT));
            }
            while let Some(answer) = answers.pop_front_if(|(_, came)| *came <= now) {
                answered = Some(answer);
            }
            let oldest = answers.front().map(|(sent, _)| *sent);
            let oldest = oldest.or(asked.front().map(|(sent, _)| *sent));
            let waiting = oldest.map_or(0.0, |sent| now - sent);
            let took = answered.map_or(0.0, |(sent, came)| came - sent);
            let lag = answered.map_or(0.0, |_| (took.max(waiting) - RTT).max(0.0));
            let flow = Flow {
                lag: Duration::from_secs_f64(lag),
                arrived: answered.map(|(sent, _)| at(sent)),
            };
            if !stream.is_waiting() {
                given += if stream.rate.light_sound() {
                    192.0
                } else {
                    384.0
                } * step;
            }
            // A key frame, every two seconds or when asked for, has the bits of 8 others.
            since_key += 1;
            let key = std::mem::take(&mut key_wanted) || since_key >= 2 * fps;
            let share = 2.0 * encoder / f64::from(2 * fps + 7);
            if key {
                since_key = 0;
            }
            let pass = stream.picture(key, 0, flow, at(now));
            key_wanted = pass == Pass::AskForKey;
            if pass == Pass::Send {
                given += if key { 8.0 * share } else { share };
            }
            if pass != Pass::Send || given - passed > speed {
                result.bad[usize::from(now >= 30.0)] += step;
            }
            if let Some(kbit) = stream.rate.news() {
                encoder = f64::from(kbit);
            }
            if (n + 1) % fps == 0 {
                result.rates.push(stream.rate.kbit());
            }
        }
        result
    }

    #[test]
    fn a_fast_link_gets_the_full_quality() {
        for (full, speed) in [(4000, 6000.0), (2500, 4000.0), (600, 1500.0)] {
            let run = simulate(full, 30, 120, |_| speed);
            assert!(run.rates[8..].iter().all(|r| *r == full), "{:?}", run.rates);
            assert!(run.bad[0] < 0.5 && run.bad[1] == 0.0, "{:?}", run.bad);
        }
    }

    #[test]
    fn a_slow_link_gets_what_it_takes() {
        for (full, speed) in [
            (4000, 3500.0),
            (4000, 2500.0),
            (4000, 1600.0),
            (2500, 2700.0),
            (2500, 1500.0),
            (1500, 1200.0),
            (1500, 700.0),
            (1000, 1000.0),
            (600, 800.0),
        ] {
            let run = simulate(full, 30, 330, |_| speed);
            let settled = &run.rates[60..];
            let mean = settled.iter().sum::<u32>() as f64 / settled.len() as f64;
            let what = format!("{full} over {speed}: {:.1?} s, {mean:.0}", run.bad);
            assert!(run.bad[0] < 13.0 && run.bad[1] < 21.0, "{what}");
            // The rest is for the sound, and for getting clear after each key frame.
            assert!((0.55..0.85).contains(&(mean / speed)), "{what}");
        }
    }

    #[test]
    fn it_recovers_with_the_link() {
        let dip = |from, to, slow: f64| {
            move |s| {
                if (from..to).contains(&s) {
                    slow
                } else {
                    6000.0
                }
            }
        };
        let run = simulate(2500, 30, 240, dip(20, 60, 1200.0));
        assert!(
            run.rates[45..60].iter().all(|r| *r < 1200),
            "{:?}",
            run.rates
        );
        assert!(
            run.rates[150..].iter().all(|r| *r == 2500),
            "{:?}",
            run.rates
        );
        // The connection stands still for a moment (a train's tunnel).
        let run = simulate(2500, 30, 120, dip(20, 23, 1.0));
        assert!(
            run.rates[80..].iter().all(|r| *r == 2500),
            "{:?}",
            run.rates
        );
        assert!(run.bad[0] + run.bad[1] < 6.0, "{:?}", run.bad);
    }

    #[test]
    fn another_quality_goes_on_from_what_the_link_took() {
        let now = Instant::now();
        let mut rate = Rate::new(2500, true);
        assert_eq!(rate.news(), Some(1500), "it starts gently");
        // Not slowed down: a sharper picture goes on from here.
        assert_eq!(rate.with_full(4000).kbit(), 1500);
        assert_eq!(rate.with_full(600).kbit(), 600);
        rate.lower(MS * 1300, now);
        let slow = rate.kbit();
        assert!(slow < 1500);
        for full in [2500, 4000] {
            let mut next = rate.with_full(full);
            assert_eq!(next.news(), Some(slow), "a new encoder is told");
            assert_eq!(next.news(), None);
        }
        assert_eq!(rate.with_full(600).kbit(), 600);
        // Another link may well take it all.
        assert_eq!(rate.on_another_link(true).kbit(), 1500);
        assert_eq!(rate.on_another_link(false).kbit(), 2500);
        // On a local network it starts at once.
        assert_eq!(Rate::new(6000, false).kbit(), 6000);
        assert_eq!(Rate::new(1500, false).with_full(6000).kbit(), 6000);
    }
}
