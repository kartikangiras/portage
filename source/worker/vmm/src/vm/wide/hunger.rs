//! When a machine's processors go to the other server.
//!
//! What they need of it is brought to them, unless it would take them longer to wait for it than to go. They go at once
//! when each of them works through memory that is there: nothing would run here. They go when some have waited for as
//! long as going there and back takes, as one does that works while the others idle. And they go the later, the more
//! often lately it was in vain: on the other server they waited just as much, for what is here.

use std::collections::HashMap;

/// How long a page's way to who waits for it is beside the asking, in seconds: until the wait is heard of and after it
/// ended.
const BESIDE: f64 = 5e-5;
/// Processors that came this many crossings ago or less stay, and twice as many for each doubt.
const JUST_CAME: f64 = 0.4;
const LEAST_DOUBT: i32 = -1;
const MOST_DOUBT: i32 = 8;
/// So many crossings' time after they came shows whether they run where they are.
const SHOWS: f64 = 4.0;
/// They run where they are when they wait for less than half of the time there; several, for less than a third of the
/// time of each. Two that work on what lies apart run nowhere: one of them waits all the time.
const ONE_WAITS: f64 = 1.0 / 2.0;
const EACH_WAITS: f64 = 1.0 / 3.0;

/// What a stay on the other server says of the way there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    InVain,
    WorthIt,
    /// It was cut short by something else than the memory they came for.
    Nothing,
}

impl Verdict {
    pub fn said(self) -> u32 {
        self as u32
    }

    pub fn heard(word: u32) -> Self {
        match word {
            0 => Self::InVain,
            1 => Self::WorthIt,
            _ => Self::Nothing,
        }
    }
}

#[derive(Default)]
pub struct Hunger {
    /// When the processors came, how often they asked for pages since, and the last ask of each one's thread for what
    /// lies in memory it works through.
    came: f64,
    asks: u64,
    asked: HashMap<i32, u64>,
    /// How long they waited until `shown`, and how much longer lately than half of the time, as of `counted`.
    shown: f64,
    waited: f64,
    over: f64,
    counted: f64,
    /// How often lately it was in vain to go as all of them waited, and as some had waited for long; and which of the
    /// two they last went for.
    doubt: [i32; 2],
    went: Option<usize>,
}

const ALL: usize = 0;
const SOME: usize = 1;

impl Hunger {
    /// The processors came, at `now`, when a crossing takes `cost`.
    pub fn come(&mut self, now: f64, cost: f64) {
        *self = Self {
            came: now,
            shown: now + cost * SHOWS,
            counted: now,
            doubt: self.doubt,
            ..Self::default()
        };
    }

    /// The processor of `thread` asks for a page of the other server's; `much` when it works through memory there.
    pub fn asks(&mut self, thread: i32, much: bool) {
        self.asks += 1;
        if much {
            self.asked.insert(thread, self.asks);
        }
    }

    /// It waited from `began` to `ended`.
    pub fn waited(&mut self, began: f64, ended: f64) {
        let took = ended - began + BESIDE;
        self.over = (self.over - (ended - self.counted) / 2.0).max(0.0) + took;
        if ended < self.shown {
            self.waited += took;
        }
        self.counted = ended;
    }

    /// Whether the machine's `processors` had better go at `now`, when a crossing takes `cost`.
    pub fn go(&mut self, now: f64, processors: usize, cost: f64) -> bool {
        let doubt = self.doubt.map(|doubt| f64::from(doubt).exp2());
        let rested = |why: usize| now - self.came > cost * JUST_CAME * doubt[why].max(1.0);
        let lately = 4 * processors as u64;
        let all =
            self.asked.len() == processors && self.asked.values().all(|at| at + lately > self.asks);
        let some = self.over > cost * doubt[SOME];
        self.went = match (all && rested(ALL), some && rested(SOME)) {
            (true, _) => Some(ALL),
            (_, true) => Some(SOME),
            _ => None,
        };
        self.went.is_some()
    }

    /// What the stay of so many `processors` until `now` says of the way here; `cut` when they leave for something else
    /// than memory.
    pub fn verdict(&self, now: f64, processors: usize, cost: f64, cut: bool) -> Verdict {
        let stay = now - self.came;
        let bears = ONE_WAITS.max(EACH_WAITS * processors as f64);
        match stay > 1.2 * cost {
            true if self.waited < stay.min(cost * SHOWS) * bears => Verdict::WorthIt,
            false if cut => Verdict::Nothing,
            _ => Verdict::InVain,
        }
    }

    /// The processors are back from where they went for memory.
    pub fn learn(&mut self, verdict: Verdict) {
        let Some(why) = self.went.take() else {
            return;
        };
        let doubt = self.doubt[why];
        self.doubt[why] = match verdict {
            Verdict::InVain => (doubt.max(0) + 1).min(MOST_DOUBT),
            Verdict::WorthIt => (doubt.min(0) - 1).max(LEAST_DOUBT),
            Verdict::Nothing => doubt,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COST: f64 = 0.003;

    #[test]
    fn processors_that_all_wait_go_and_do_not_leave_one_that_runs() {
        let mut hunger = Hunger::default();
        hunger.come(1.0, COST);
        hunger.asks(7, true);
        assert!(!hunger.go(1.0 + 0.3 * COST, 1, COST));
        assert!(hunger.go(1.0 + 0.5 * COST, 1, COST));
        assert!(!hunger.go(1.0 + 0.5 * COST, 2, COST));
        hunger.asks(8, false);
        assert!(!hunger.go(1.0 + 0.5 * COST, 2, COST));
        hunger.asks(8, true);
        assert!(hunger.go(1.0 + 0.5 * COST, 2, COST));
        // The first found what it needs here.
        (0..8).for_each(|_| hunger.asks(8, true));
        assert!(!hunger.go(1.0 + 0.5 * COST, 2, COST));
    }

    /// One processor waits for `share` of the time: when the four go, if they do within a second.
    fn goes(hunger: &mut Hunger, share: f64) -> Option<f64> {
        let began = hunger.came;
        (1..10_000).find_map(|ask| {
            let now = began + f64::from(ask) * 1e-4;
            hunger.asks(7, true);
            hunger.waited(now - share * 1e-4 + BESIDE, now);
            hunger.go(now, 4, COST).then_some(now - began)
        })
    }

    #[test]
    fn some_that_wait_go_once_they_waited_for_as_long_as_the_way_there_and_back() {
        let mut hunger = Hunger::default();
        hunger.come(1.0, COST);
        let after = goes(&mut hunger, 1.0).unwrap();
        assert!((after - 2.0 * COST).abs() < 2e-4, "{after}");
        hunger.come(1.0, COST);
        assert_eq!(goes(&mut hunger, 0.4), None);
    }

    #[test]
    fn what_was_in_vain_is_done_later_and_what_was_worth_it_sooner() {
        let mut hunger = Hunger::default();
        let mut last = 0.0;
        for _ in 0..5 {
            hunger.went = Some(SOME);
            hunger.learn(Verdict::InVain);
            hunger.come(1.0, COST);
            let after = goes(&mut hunger, 1.0).unwrap();
            assert!(after > last * 1.9);
            last = after;
        }
        // Once it was worth it, nothing speaks against it any more.
        hunger.went = Some(SOME);
        hunger.learn(Verdict::WorthIt);
        hunger.come(1.0, COST);
        assert!((goes(&mut hunger, 1.0).unwrap() - COST).abs() < 2e-4);
    }

    #[test]
    fn a_stay_was_worth_it_if_it_was_long_and_they_ran() {
        let mut hunger = Hunger::default();
        hunger.come(1.0, COST);
        let verdict = |hunger: &Hunger, crossings: f64, processors: usize, cut: bool| {
            hunger.verdict(1.0 + crossings * COST, processors, COST, cut)
        };
        assert_eq!(verdict(&hunger, 1.0, 1, false), Verdict::InVain);
        assert_eq!(verdict(&hunger, 1.0, 1, true), Verdict::Nothing);
        assert_eq!(verdict(&hunger, 2.0, 1, true), Verdict::WorthIt);
        hunger.waited(1.0, 1.0 + 1.5 * COST);
        assert_eq!(verdict(&hunger, 2.0, 1, true), Verdict::InVain);
        // Four bear it that one of them waits, and two do not.
        assert_eq!(verdict(&hunger, 1.6, 2, true), Verdict::InVain);
        assert_eq!(verdict(&hunger, 1.6, 4, true), Verdict::WorthIt);
        // What they wait for later speaks for the way back.
        hunger.waited(1.0 + 5.0 * COST, 1.0 + 9.0 * COST);
        assert_eq!(verdict(&hunger, 10.0, 1, true), Verdict::WorthIt);
        for verdict in [Verdict::InVain, Verdict::WorthIt, Verdict::Nothing] {
            assert_eq!(Verdict::heard(verdict.said()), verdict);
        }
    }
}
