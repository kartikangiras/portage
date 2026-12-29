//! When a machine's processors go to another server.
//!
//! What they need of it is brought to them, unless it would take them longer to wait for it than to go. They go at once
//! when each of them works through memory that is there: nothing would run here. They go when some have waited for as
//! long as going there and back takes, as one does that works while the others idle. And they go the later, the more
//! often lately it was in vain: on the other server they waited just as much, for what is here. Processors that need
//! memory all over the machine wait everywhere, and stay where they wait for less.

use std::collections::HashMap;

use super::pages::Place;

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
/// Where they wait more than that, it is better all the same than where they waited for much longer: this is less than
/// so much of that.
const BETTER: f64 = 3.0 / 4.0;

/// What a stay on the other server says of the way there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    InVain,
    WorthIt,
    /// It was cut short by something else than the memory they came for.
    Nothing,
    /// The processors waited for so many thousandths of the time there, all of them together: in vain, unless they had
    /// waited for much more before they went.
    Waited(u32),
}

impl Verdict {
    pub fn said(self) -> u32 {
        match self {
            Self::InVain => 0,
            Self::WorthIt => 1,
            Self::Nothing => 2,
            Self::Waited(share) => share.saturating_add(3),
        }
    }

    pub fn heard(word: u32) -> Self {
        match word {
            0 => Self::InVain,
            1 => Self::WorthIt,
            2 => Self::Nothing,
            waited => Self::Waited(waited - 3),
        }
    }
}

#[derive(Default)]
pub struct Hunger {
    /// When the processors came, how often they asked for pages since, and the last ask of each one's thread for what
    /// lies in memory it works through, and where that is.
    came: f64,
    asks: u64,
    asked: HashMap<i32, (Place, u64)>,
    /// How long they waited until `shown`, and how much longer lately than half of the time, as of `counted`.
    shown: f64,
    waited: f64,
    over: f64,
    counted: f64,
    /// For what part of their last stay here they waited, all of them together.
    share: f64,
    /// How often lately it was in vain to go to each server as all of them waited, and as some had waited for long; and
    /// where they last went, and for which of the two.
    doubt: HashMap<Place, [i32; 2]>,
    went: Option<(Place, usize)>,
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
            doubt: std::mem::take(&mut self.doubt),
            ..Self::default()
        };
    }

    /// The processor of `thread` asks for a page of the server `place`; `much` when it works through memory there.
    pub fn asks(&mut self, thread: i32, place: Place, much: bool) {
        self.asks += 1;
        if much {
            self.asked.insert(thread, (place, self.asks));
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

    /// Whether the machine's `processors` had better go to the server `place` at `now`, when a crossing takes `cost`.
    pub fn go(&mut self, now: f64, place: Place, processors: usize, cost: f64) -> bool {
        let doubt = self.doubt.get(&place).copied().unwrap_or_default();
        let doubt = doubt.map(|doubt| f64::from(doubt).exp2());
        let rested = |why: usize| now - self.came > cost * JUST_CAME * doubt[why].max(1.0);
        let lately = 4 * processors as u64;
        let there = |(to, at): &(Place, u64)| *to == place && at + lately > self.asks;
        let all = self.asked.len() == processors && self.asked.values().all(there);
        let some = self.over > cost * doubt[SOME];
        let why = match (all && rested(ALL), some && rested(SOME)) {
            (true, _) => Some(ALL),
            (_, true) => Some(SOME),
            _ => None,
        };
        self.went = why.map(|why| (place, why));
        self.went.is_some()
    }

    /// What the stay of so many `processors` until `now`, when they leave, says of the way here; `cut` when they leave
    /// for something else than memory.
    pub fn verdict(&mut self, now: f64, processors: usize, cost: f64, cut: bool) -> Verdict {
        let stay = now - self.came;
        self.share = self.waited / stay.min(cost * SHOWS).max(1e-9);
        let bears = ONE_WAITS.max(EACH_WAITS * processors as f64);
        match stay > 1.2 * cost {
            true if self.share < bears => Verdict::WorthIt,
            true => Verdict::Waited((self.share * 1e3) as u32),
            false if cut => Verdict::Nothing,
            false => Verdict::InVain,
        }
    }

    /// The processors are back from where they went for memory, of which the server there says `verdict`. Answers
    /// whether it was in vain.
    pub fn learn(&mut self, verdict: Verdict) -> bool {
        let verdict = match verdict {
            Verdict::Waited(there) if f64::from(there) < self.share * 1e3 * BETTER => {
                Verdict::WorthIt
            }
            Verdict::Waited(_) => Verdict::InVain,
            known => known,
        };
        if let Some((place, why)) = self.went.take() {
            let doubt = &mut self.doubt.entry(place).or_default()[why];
            *doubt = match verdict {
                Verdict::InVain => ((*doubt).max(0) + 1).min(MOST_DOUBT),
                Verdict::WorthIt => ((*doubt).min(0) - 1).max(LEAST_DOUBT),
                Verdict::Nothing | Verdict::Waited(_) => *doubt,
            };
        }
        verdict == Verdict::InVain
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COST: f64 = 0.003;
    const THERE: Place = 2;

    #[test]
    fn processors_that_all_wait_go_and_do_not_leave_one_that_runs() {
        let mut hunger = Hunger::default();
        hunger.come(1.0, COST);
        hunger.asks(7, THERE, true);
        assert!(!hunger.go(1.0 + 0.3 * COST, THERE, 1, COST));
        assert!(hunger.go(1.0 + 0.5 * COST, THERE, 1, COST));
        assert!(!hunger.go(1.0 + 0.5 * COST, THERE, 2, COST));
        hunger.asks(8, THERE, false);
        assert!(!hunger.go(1.0 + 0.5 * COST, THERE, 2, COST));
        hunger.asks(8, THERE, true);
        assert!(hunger.go(1.0 + 0.5 * COST, THERE, 2, COST));
        // What each works through lies on a server of its own: going to either helps one of them alone.
        hunger.asks(8, THERE + 1, true);
        assert!(!hunger.go(1.0 + 0.5 * COST, THERE, 2, COST));
        hunger.asks(8, THERE, true);
        assert!(hunger.go(1.0 + 0.5 * COST, THERE, 2, COST));
        // The first found what it needs here.
        (0..8).for_each(|_| hunger.asks(8, THERE, true));
        assert!(!hunger.go(1.0 + 0.5 * COST, THERE, 2, COST));
    }

    /// One processor waits for `share` of the time: when the four go, if they do within a second.
    fn goes(hunger: &mut Hunger, share: f64) -> Option<f64> {
        let began = hunger.came;
        (1..10_000).find_map(|ask| {
            let now = began + f64::from(ask) * 1e-4;
            hunger.asks(7, THERE, true);
            hunger.waited(now - share * 1e-4 + BESIDE, now);
            hunger.go(now, THERE, 4, COST).then_some(now - began)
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
            hunger.went = Some((THERE, SOME));
            hunger.learn(Verdict::InVain);
            hunger.come(1.0, COST);
            let after = goes(&mut hunger, 1.0).unwrap();
            assert!(after > last * 1.9);
            last = after;
        }
        // Another server has nothing to do with it.
        hunger.come(1.0, COST);
        hunger.waited(1.0, 1.0 + 3.0 * COST);
        assert!(hunger.go(1.0 + 3.0 * COST, THERE + 1, 4, COST));
        // Once it was worth it, nothing speaks against it any more.
        hunger.went = Some((THERE, SOME));
        hunger.learn(Verdict::WorthIt);
        hunger.come(1.0, COST);
        assert!((goes(&mut hunger, 1.0).unwrap() - COST).abs() < 2e-4);
    }

    #[test]
    fn a_stay_was_worth_it_if_it_was_long_and_they_ran() {
        let mut hunger = Hunger::default();
        hunger.come(1.0, COST);
        let verdict = |hunger: &mut Hunger, crossings: f64, processors: usize, cut: bool| {
            hunger.verdict(1.0 + crossings * COST, processors, COST, cut)
        };
        assert_eq!(verdict(&mut hunger, 1.0, 1, false), Verdict::InVain);
        assert_eq!(verdict(&mut hunger, 1.0, 1, true), Verdict::Nothing);
        assert_eq!(verdict(&mut hunger, 2.0, 1, true), Verdict::WorthIt);
        hunger.waited(1.0, 1.0 + 1.5 * COST);
        let waited = |verdict| matches!(verdict, Verdict::Waited(_));
        assert!(waited(verdict(&mut hunger, 2.0, 1, true)));
        // Four bear it that one of them waits, and two do not.
        assert!(waited(verdict(&mut hunger, 1.6, 2, true)));
        assert_eq!(verdict(&mut hunger, 1.6, 4, true), Verdict::WorthIt);
        // What they wait for later speaks for the way back.
        hunger.waited(1.0 + 5.0 * COST, 1.0 + 9.0 * COST);
        assert_eq!(verdict(&mut hunger, 10.0, 1, true), Verdict::WorthIt);
        for verdict in [
            Verdict::InVain,
            Verdict::WorthIt,
            Verdict::Nothing,
            Verdict::Waited(0),
            Verdict::Waited(1700),
        ] {
            assert_eq!(Verdict::heard(verdict.said()), verdict);
        }
    }

    /// The part of a minute that two processors spend on the second of two servers when they wait for `first` of the
    /// time on the one and for `second` on the other, both together.
    fn on_the_second(first: f64, second: f64) -> f64 {
        let (mut sides, shares) = ([Hunger::default(), Hunger::default()], [first, second]);
        let (mut at, mut now, mut spent) = (0, 0.0, [0.0; 2]);
        sides[at].come(now, COST);
        while now < 60.0 {
            now += 1e-4;
            spent[at] += 1e-4;
            let here = &mut sides[at];
            here.asks(7, THERE, false);
            here.waited(now - shares[at] * 1e-4 + BESIDE, now);
            if here.go(now, THERE, 2, COST) {
                let verdict = here.verdict(now, 2, COST, false);
                (at, now) = (1 - at, now + COST);
                sides[at].learn(verdict);
                sides[at].come(now, COST);
            }
        }
        spent[1] / (spent[0] + spent[1])
    }

    #[test]
    fn processors_that_wait_everywhere_stay_where_they_wait_for_less() {
        assert!(on_the_second(1.7, 1.0) > 0.95);
        assert!(on_the_second(1.0, 1.7) < 0.05);
        // Nowhere is better: they stay long on either.
        let either = on_the_second(1.4, 1.4);
        assert!((0.2..0.8).contains(&either), "{either}");
    }
}
