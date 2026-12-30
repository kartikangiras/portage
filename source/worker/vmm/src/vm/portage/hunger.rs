//! When a machine's processors go to another server.
//!
//! What they need of it is brought to them, unless it would take them longer to wait for it than to go. They go at once
//! when each of them has something at hand that works through memory there, for nothing would run here, and there is more of
//! it than could be brought in the time that they take for the way there and back. They go when those that
//! need any have waited for as long as going there and back takes, more than they can bear, as one does that works while
//! the others idle. And they go the later, the more often lately it was in vain: on the other server they waited just as
//! much, for what is here. Processors that need memory all over the machine wait everywhere, and stay where they wait for
//! less.
//!
//! They stay at the machine's home the longest, for what they use comes there for good while they do ([`super::pages`]).

use std::collections::{HashMap, HashSet};

use super::pages::{HOME, Place, Works};

/// How long a page's way to who waits for it is beside the asking, in seconds: until the wait is heard of and after it
/// ended.
const BESIDE: f64 = 5e-5;
/// Processors that came this many crossings ago or less stay, and twice as many for each doubt; at home, when only some of
/// them wait, for longer, until it is known that it was worth it to go: half as long each time that it was.
const JUST_CAME: f64 = 0.4;
const AT_HOME: f64 = 16.0;
const LEAST_DOUBT: [i32; 2] = [-1, -4];
const MOST_DOUBT: i32 = 10;
/// How much they wait where they are is what they waited in the last so many crossings' time or so: just after they came
/// they wait for more than later on.
const SHOWS: f64 = 8.0;
/// They bear it where they are when they wait for less than half of the time there; several that wait at all, for less
/// than a quarter of the time of each.
const ONE_WAITS: f64 = 1.0 / 2.0;
const EACH_WAITS: f64 = 1.0 / 4.0;
/// Another server is better when they lose less than so much of the time there, and on the way there and back, that they
/// waited for here.
const BETTER: f64 = 3.0 / 4.0;

/// What a stay on the other server says of the way there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    InVain,
    WorthIt,
    /// It was cut short by something else than the memory they came for.
    Nothing,
    /// The processors lost so many thousandths of the time to it, all of them together: they waited there, and on the way
    /// none of them ran.
    Lost(u32),
}

impl Verdict {
    pub fn said(self) -> u32 {
        match self {
            Self::InVain => 0,
            Self::WorthIt => 1,
            Self::Nothing => 2,
            Self::Lost(share) => share.saturating_add(3),
        }
    }

    pub fn heard(word: u32) -> Self {
        match word {
            0 => Self::InVain,
            1 => Self::WorthIt,
            2 => Self::Nothing,
            lost => Self::Lost(lost - 3),
        }
    }
}

#[derive(Default)]
pub struct Hunger {
    /// When the processors came, how often they asked for pages since, and the last ask of each one's thread for what
    /// lies in memory that something works through, where that is, and what it is that does.
    came: f64,
    asks: u64,
    asked: HashMap<i32, (Place, u64, Works)>,
    /// How long they waited since they came, all of them together, and how long lately, what is longer ago counting for less,
    /// by how much; and how much longer than those can bear that wait at all: the last two as of `counted`.
    all: f64,
    waited: f64,
    fades: f64,
    over: f64,
    counted: f64,
    waiting: HashSet<i32>,
    /// For what part of the time they waited here before they last left, all of them together.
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
            fades: cost * SHOWS,
            counted: now,
            doubt: std::mem::take(&mut self.doubt),
            ..Self::default()
        };
    }

    /// The processor of `thread` asks for a page of the server `place`; `much` is what works through memory there, if
    /// something does.
    pub fn asks(&mut self, thread: i32, place: Place, much: Option<Works>) {
        self.asks += 1;
        if let Some(much) = much {
            self.asked.insert(thread, (place, self.asks, much));
        }
    }

    /// What speaks for going and against it, for the trace.
    pub fn says(&self) -> String {
        let why = self.went.map(|(_, why)| ["all", "some"][why]);
        let mut doubt: Vec<_> = self.doubt.iter().collect();
        doubt.sort_unstable();
        let (share, why) = (self.share, why.unwrap_or("-"));
        format!("went={why} share={share:.2} doubt={doubt:?}")
    }

    /// It waited from `began` to `ended`.
    pub fn waited(&mut self, thread: i32, began: f64, ended: f64) {
        self.waiting.insert(thread);
        let bears = ONE_WAITS.max(EACH_WAITS * self.waiting.len() as f64);
        let (took, since) = (ended - began + BESIDE, ended - self.counted);
        self.over = (self.over - since * bears).max(0.0) + took;
        self.all += took;
        self.waited = self.waited * self.faded(since) + took;
        self.counted = ended;
    }

    /// How much of what was so many seconds ago still counts.
    fn faded(&self, seconds: f64) -> f64 {
        (-seconds.max(0.0) / self.fades.max(1e-9)).exp()
    }

    /// For what part of the time they waited lately, at `now`, all of them together.
    fn waits(&self, now: f64) -> f64 {
        let time = self.fades * (1.0 - self.faded(now - self.came));
        self.waited * self.faded(now - self.counted) / time.max(1e-9)
    }

    /// Whether the machine's `processors` had better go from the server `here` to `place` at `now`, when a crossing takes
    /// `cost`, and to bring a page takes `each`, of many that follow each other and of others.
    pub fn go(
        &mut self,
        now: f64,
        here: Place,
        place: Place,
        processors: usize,
        cost: f64,
        each: [f64; 2],
    ) -> bool {
        let doubt = self.doubt.get(&place).copied().unwrap_or_default();
        let doubt = doubt.map(|doubt| f64::from(doubt).exp2());
        let rests = match here {
            HOME => [JUST_CAME * doubt[ALL].max(1.0), AT_HOME * doubt[SOME]],
            _ => doubt.map(|doubt| JUST_CAME * doubt.max(1.0)),
        };
        let rested = |why: usize| now - self.came > cost * rests[why];
        let lately = 4 * processors as u64;
        let there = |(to, at, _): &(Place, u64, Works)| *to == place && at + lately > self.asks;
        // One that takes turns on all of them is not at hand for each.
        let works = self.asked.values().map(|(.., works)| (works.what, *works));
        let which: HashMap<u32, Works> = works.collect();
        let brought = |works: &Works| f64::from(works.ahead) * each[usize::from(!works.in_a_row)];
        let longer = which.values().map(brought).sum::<f64>() > 2.0 * cost;
        let all = which.len() == processors && self.asked.values().all(there) && longer;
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
        let (stay, way) = (now - self.came, 2.0 * cost);
        let processors = processors as f64;
        self.share = match self.went {
            // They work through memory of the other server's, and would do nothing here but wait for it.
            Some((_, ALL)) if !cut => processors,
            _ => self.waits(now),
        };
        let lost = (self.all + way * processors) / (stay + way);
        match stay > 1.2 * cost {
            true => Verdict::Lost((lost * 1e3).round() as u32),
            false if cut => Verdict::Nothing,
            false => Verdict::InVain,
        }
    }

    /// The processors are back from where they went for memory, of which the server there says `verdict`. Answers
    /// whether it was in vain.
    pub fn learn(&mut self, verdict: Verdict) -> bool {
        let verdict = match verdict {
            Verdict::Lost(there) if f64::from(there) < self.share * 1e3 * BETTER => {
                Verdict::WorthIt
            }
            Verdict::Lost(_) => Verdict::InVain,
            known => known,
        };
        if let Some((place, why)) = self.went.take() {
            let doubt = &mut self.doubt.entry(place).or_default()[why];
            *doubt = match verdict {
                Verdict::InVain => ((*doubt).max(0) + 1).min(MOST_DOUBT),
                Verdict::WorthIt => ((*doubt).min(0) - 1).max(LEAST_DOUBT[why]),
                Verdict::Nothing | Verdict::Lost(_) => *doubt,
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
    /// Where they are, unless that is the machine's home.
    const AWAY: Place = 9;
    /// How long it takes to bring a page.
    const EACH: [f64; 2] = [1e-5, 4e-5];

    /// What works through a lot of memory, which is known by `what`.
    fn works(what: u32) -> Option<Works> {
        ahead(what, 1 << 14)
    }

    fn ahead(what: u32, ahead: u32) -> Option<Works> {
        let in_a_row = true;
        Some(Works {
            what,
            ahead,
            in_a_row,
        })
    }

    #[test]
    fn processors_that_all_wait_go_and_do_not_leave_one_that_runs() {
        let mut hunger = Hunger::default();
        hunger.come(1.0, COST);
        hunger.asks(7, THERE, works(1));
        assert!(!hunger.go(1.0 + 0.3 * COST, AWAY, THERE, 1, COST, EACH));
        assert!(hunger.go(1.0 + 0.5 * COST, AWAY, THERE, 1, COST, EACH));
        assert!(!hunger.go(1.0 + 0.5 * COST, AWAY, THERE, 2, COST, EACH));
        hunger.asks(8, THERE, None);
        assert!(!hunger.go(1.0 + 0.5 * COST, AWAY, THERE, 2, COST, EACH));
        // It is the same one, on the other processor now.
        hunger.asks(8, THERE, works(1));
        assert!(!hunger.go(1.0 + 0.5 * COST, AWAY, THERE, 2, COST, EACH));
        hunger.asks(8, THERE, works(2));
        assert!(hunger.go(1.0 + 0.5 * COST, AWAY, THERE, 2, COST, EACH));
        // What each works through lies on a server of its own: going to either helps one of them alone.
        hunger.asks(8, THERE + 1, works(2));
        assert!(!hunger.go(1.0 + 0.5 * COST, AWAY, THERE, 2, COST, EACH));
        hunger.asks(8, THERE, works(2));
        assert!(hunger.go(1.0 + 0.5 * COST, AWAY, THERE, 2, COST, EACH));
        // The first found what it needs here.
        (0..8).for_each(|_| hunger.asks(8, THERE, works(2)));
        assert!(!hunger.go(1.0 + 0.5 * COST, AWAY, THERE, 2, COST, EACH));
    }

    #[test]
    fn processors_do_not_go_for_what_is_sooner_brought() {
        let mut hunger = Hunger::default();
        hunger.come(1.0, COST);
        let mut goes = |first, second| {
            hunger.asks(7, THERE, first);
            hunger.asks(8, THERE, second);
            hunger.go(1.0 + COST, AWAY, THERE, 2, COST, EACH)
        };
        // The way there and back takes as long as 600 pages.
        assert!(!goes(ahead(1, 100), ahead(2, 400)));
        assert!(goes(ahead(1, 100), ahead(2, 600)));
        // Each of those that are needed in any order takes longer.
        let any = |works: Option<Works>| {
            let in_a_row = false;
            works.map(|works| Works { in_a_row, ..works })
        };
        assert!(!goes(any(ahead(1, 50)), any(ahead(2, 50))));
        assert!(goes(any(ahead(1, 100)), any(ahead(2, 100))));
    }

    /// One processor waits for `share` of the time: when the four go, if they do within a second.
    fn goes(hunger: &mut Hunger, share: f64) -> Option<f64> {
        let began = hunger.came;
        (1..10_000).find_map(|ask| {
            let now = began + f64::from(ask) * 1e-4;
            hunger.asks(7, THERE, works(1));
            hunger.waited(7, now - share * 1e-4 + BESIDE, now);
            hunger
                .go(now, AWAY, THERE, 4, COST, EACH)
                .then_some(now - began)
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
        hunger.waited(7, 1.0, 1.0 + 3.0 * COST);
        assert!(hunger.go(1.0 + 3.0 * COST, AWAY, THERE + 1, 4, COST, EACH));
        // Once it was worth it, nothing speaks against it any more.
        hunger.went = Some((THERE, SOME));
        hunger.learn(Verdict::WorthIt);
        hunger.come(1.0, COST);
        assert!((goes(&mut hunger, 1.0).unwrap() - COST).abs() < 2e-4);
    }

    #[test]
    fn a_stay_is_judged_by_what_it_lost_and_the_next_one_by_what_they_waited_lately() {
        let mut hunger = Hunger::default();
        hunger.come(1.0, COST);
        let verdict = |hunger: &mut Hunger, crossings: f64, processors: usize, cut: bool| {
            hunger.verdict(1.0 + crossings * COST, processors, COST, cut)
        };
        assert_eq!(verdict(&mut hunger, 1.0, 1, false), Verdict::InVain);
        assert_eq!(verdict(&mut hunger, 1.0, 1, true), Verdict::Nothing);
        // Nothing runs on the way there and back.
        assert_eq!(verdict(&mut hunger, 2.0, 1, true), Verdict::Lost(500));
        assert_eq!(verdict(&mut hunger, 6.0, 2, true), Verdict::Lost(500));
        // Most of the time at first, and then seldom.
        for (from, to, share, lost) in [
            (0.0, 40.0, 0.8, 34.0 / 42.0),
            (40.0, 90.0, 0.2, 44.0 / 92.0),
        ] {
            let mut at = 1.0 + from * COST;
            while at < 1.0 + to * COST {
                at += 1e-4;
                hunger.waited(7, at - share * 1e-4 + BESIDE, at);
            }
            match verdict(&mut hunger, to, 1, true) {
                Verdict::Lost(all) => assert!((f64::from(all) / 1e3 - lost).abs() < 0.01, "{all}"),
                other => panic!("{other:?}"),
            }
            assert!((hunger.share - share).abs() < 0.05, "{}", hunger.share);
        }
        // When something works through the memory there for each of them, that has only begun.
        for thread in [7, 8] {
            hunger.asks(thread, THERE, works(thread as u32));
        }
        assert!(hunger.go(1.0 + 90.0 * COST, AWAY, THERE, 2, COST, EACH));
        verdict(&mut hunger, 90.0, 2, false);
        assert_eq!(hunger.share, 2.0);
        assert!(!hunger.learn(Verdict::Lost(1400)));
        assert!(hunger.learn(Verdict::Lost(1600)));
        for verdict in [
            Verdict::InVain,
            Verdict::WorthIt,
            Verdict::Nothing,
            Verdict::Lost(0),
            Verdict::Lost(1700),
        ] {
            assert_eq!(Verdict::heard(verdict.said()), verdict);
        }
    }

    /// The part of a minute that two processors spend on the second of two servers, not the machine's home, when they wait
    /// for `first` of the time at home and for `second` there, both together. They do not stay there for long at once.
    fn on_the_second(first: f64, second: f64) -> f64 {
        let (mut sides, shares) = ([Hunger::default(), Hunger::default()], [first, second]);
        let places = [HOME, THERE];
        let (mut at, mut now, mut spent) = (0, 0.0, [0.0; 2]);
        sides[at].come(now, COST);
        while now < 60.0 {
            now += 1e-4;
            spent[at] += 1e-4;
            let here = &mut sides[at];
            here.asks(7, places[1 - at], None);
            here.waited(7, now - shares[at] * 1e-4 + BESIDE, now);
            let goes = here.go(now, places[at], places[1 - at], 2, COST, EACH);
            if goes || (at == 1 && now - here.came > 20.0 * COST) {
                let verdict = here.verdict(now, 2, COST, !goes);
                (at, now) = (1 - at, now + COST);
                sides[at].learn(verdict);
                sides[at].come(now, COST);
            }
        }
        spent[1] / (spent[0] + spent[1])
    }

    #[test]
    fn many_that_wait_a_little_stay() {
        // Four that each wait for so much of the time, a tenth of a millisecond for each page.
        let goes = |share: f64| {
            let mut hunger = Hunger::default();
            hunger.come(1.0, COST);
            (1..100_000).any(|ask| {
                let now = 1.0 + f64::from(ask) * 1e-4;
                (0..4).for_each(|thread| hunger.waited(thread, now - share * 1e-4 + BESIDE, now));
                hunger.go(now, AWAY, THERE, 4, COST, EACH)
            })
        };
        assert!(!goes(0.2) && goes(0.3));
    }

    #[test]
    fn processors_that_wait_everywhere_stay_where_they_wait_for_less() {
        let shares = [(1.7, 0.4), (1.0, 1.7), (1.4, 1.4)];
        let [much_better, worse, the_same] =
            shares.map(|(first, second)| on_the_second(first, second));
        assert!(much_better > 0.8, "{much_better}");
        assert!(worse < 0.02 && the_same < 0.02, "{worse} {the_same}");
    }
}
