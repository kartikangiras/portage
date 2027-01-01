//! When a machine's processors go to another server.
//!
//! What they need of it is brought to them, unless it would take them longer to wait for it than to go. They go at once
//! when each of them has something at hand that works through memory there, for nothing would run here, and there is more of
//! it than could be brought in the time that they take for the way there and back. They go when those that
//! need any have waited for as long as going there and back takes, more than they can bear, as one does that works while
//! the others idle. Once it was in vain, they do not go again for a while, each time for twice as long: on the other server
//! they waited just as much, for what is here. Processors that need memory all over the machine wait everywhere, and stay
//! where they wait for less.
//!
//! A stay is judged by what it had lost at its best moment, for what they do after that is no fault of the way there. Where
//! they had nearly all they needed, twice in a row, they go again as soon as they need any of that part of the memory.
//!
//! They stay at the machine's home the longest, for what they use comes there for good while they do ([`super::pages`]).

use std::collections::{HashMap, HashSet};

use super::pages::{HOME, Place, Run, Works};

/// How long a page's way to who waits for it is beside the asking, in seconds: until the wait is heard of and after it
/// ended.
const BESIDE: f64 = 5e-5;
/// Processors that came this many crossings ago or less stay; at home, when only some of them wait, for longer, until it is
/// known that it was worth it to go: half as long each time that it was.
const JUST_CAME: f64 = 0.4;
const AT_HOME: f64 = 16.0;
/// Once they went in vain, they do not go for the same reason for twice as many crossings as this, and each time that it
/// is in vain again for twice as long: for all of them, and for some.
const IN_VAIN: [f64; 2] = [0.4, 2.0];
const LEAST_DOUBT: [i32; 2] = [-1, -4];
const MOST_DOUBT: [i32; 2] = [7, 10];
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
/// The machine needs memory all over when more than so much of what it asked for lately was a page or two at a time, of
/// as many asks as this or so. A database does that between its audits, and a program that works through its memory in rows
/// does not.
const FEW: u32 = 2;
const ALL_OVER: f64 = 0.9;
const LATELY: f64 = 1024.0;
/// Then, where less than half of the machine lies and more than half of it on one other server, they bear it when each of
/// them waits for less than so much of the time.
const FAR_FROM_MOST: f64 = 1.0 / 8.0;

/// How many pages side by side are one region of the machine's memory. The processors go to one as soon as they need any of
/// it once it was worth it so often in a row, and they waited for less than so much of the time there.
const REGION: u32 = 32 << 10;
const KNOWN: i8 = 2;
const HAS_ALL: f64 = 1.0 / 4.0;
const SHORT: f64 = 0.6;

/// What a stay on the other server says of the way there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    InVain,
    WorthIt,
    /// It was cut short by something else than the memory they came for.
    Nothing,
    /// The processors lost so many thousandths of the time to it, all of them together, for they waited there, and on the way
    /// none of them ran; and for so many hundredths of the time there they waited, as many as there are.
    Lost(u32, u32),
}

impl Verdict {
    pub fn said(self) -> u32 {
        match self {
            Self::InVain => 0,
            Self::WorthIt => 1,
            Self::Nothing => 2,
            Self::Lost(share, waited) => 3 + share.min(1 << 24) * 128 + waited.min(127),
        }
    }

    pub fn heard(word: u32) -> Self {
        match word {
            0 => Self::InVain,
            1 => Self::WorthIt,
            2 => Self::Nothing,
            lost => Self::Lost((lost - 3) / 128, (lost - 3) % 128),
        }
    }
}

#[derive(Default)]
pub struct Hunger {
    /// How many processors there are, and how long a crossing takes.
    processors: f64,
    cost: f64,
    /// When the processors came, how often they asked for pages since, and the last ask of each one's thread for what
    /// lies in memory that something works through, where that is, and what it is that does.
    came: f64,
    asks: u64,
    asked: HashMap<i32, (Place, u64, Works)>,
    /// How long they waited since they came, all of them together, and how long that was at the time that speaks the most for
    /// their coming, and how long after they came it was; how long they waited lately, what is longer ago counting for less,
    /// by how much; and how much longer than those can bear that wait at all: the last two as of `counted`.
    all: f64,
    best: Option<(f64, f64)>,
    waited: f64,
    fades: f64,
    over: f64,
    counted: f64,
    waiting: HashSet<i32>,
    /// Which threads wait for pages that others had asked for already, for which, and since when.
    also: HashMap<i32, (u32, f64)>,
    /// For what part of the time they waited here before they last left, all of them together.
    share: f64,
    /// How often lately it was in vain to go to each server as all of them waited, and as some had waited for long, and when
    /// it last was; and where they last went, and for which of the two.
    doubt: HashMap<Place, [Doubt; 2]>,
    went: Option<(Place, usize, u32)>,
    /// How often in a row it was worth it to go to each region for all of them.
    known: HashMap<u32, i8>,
    /// The place that has more than half of the machine's memory, if one has, as of the last ask, and whether that is
    /// another one than where they are.
    mostly: Option<Place>,
    elsewhere: bool,
    /// What part of the asks lately were for a page or two, and not for a row of them.
    scattered: f64,
}

const ALL: usize = 0;
const SOME: usize = 1;
const FULL: usize = 2;

/// How often in a row it was in vain, or below zero how often it was not, and when the processors last came back from a way
/// in vain.
#[derive(Debug, Clone, Copy, Default)]
struct Doubt {
    times: i32,
    since: f64,
}

impl Hunger {
    /// The `processors` came, at `now`, when a crossing takes `cost`.
    pub fn come(&mut self, now: f64, processors: usize, cost: f64) {
        *self = Self {
            came: now,
            processors: processors as f64,
            cost,
            fades: cost * SHOWS,
            counted: now,
            doubt: std::mem::take(&mut self.doubt),
            known: std::mem::take(&mut self.known),
            scattered: self.scattered,
            ..Self::default()
        };
    }

    /// The processor of `thread` asks for a page of the server `place`; `much` is what works through memory there, if
    /// something does.
    pub fn asks(&mut self, thread: i32, place: Place, much: Option<Works>) {
        self.asks += 1;
        self.also.remove(&thread);
        if let Some(much) = much {
            self.asked.insert(thread, (place, self.asks, much));
        }
    }

    /// So many `pages` are asked for at once now, as the server `here` does that knows where more than half of the
    /// machine's memory lies, if anywhere.
    pub fn lies(&mut self, mostly: Option<Place>, here: Place, pages: u32) {
        self.mostly = mostly;
        self.elsewhere = mostly.is_some_and(|most| most != here);
        let few = f64::from(u8::from(pages <= FEW));
        self.scattered += (few - self.scattered) / LATELY;
    }

    /// Whether the machine needs a page here and a page there now, all over its memory, as a database does. Then it finds
    /// the most where most of its memory lies, whatever it waited for on the last stay, and is better off there.
    fn all_over(&self) -> bool {
        self.scattered > ALL_OVER
    }

    /// What speaks for going and against it, for the trace.
    pub fn says(&self) -> String {
        let why = self.went.map(|(_, why, _)| ["all", "some", "full"][why]);
        let doubt = self
            .doubt
            .iter()
            .map(|(at, doubt)| (*at, doubt.map(|doubt| doubt.times)));
        let mut doubt: Vec<_> = doubt.collect();
        doubt.sort_unstable();
        let (share, why) = (self.share, why.unwrap_or("-"));
        format!("went={why} share={share:.2} doubt={doubt:?}")
    }

    /// The processor of `thread` waits from `now` on for `page`, which comes already.
    pub fn waits_too(&mut self, thread: i32, page: u32, now: f64) {
        self.also.insert(thread, (page, now));
    }

    /// The pages of `run` came at `ended`, for which `thread` waited since `began`, and maybe others.
    pub fn came(&mut self, run: Run, thread: i32, began: f64, ended: f64) {
        self.waited(thread, began, ended);
        let also = std::mem::take(&mut self.also);
        for (thread, (page, began)) in also {
            match run.pages().any(|other| other == page) {
                true => self.waited(thread, began.min(ended), ended),
                false => _ = self.also.insert(thread, (page, began)),
            }
        }
    }

    /// It waited from `began` to `ended`.
    fn waited(&mut self, thread: i32, began: f64, ended: f64) {
        self.waiting.insert(thread);
        // Where the least of the machine lies, what needs memory all over it waits the most: they bear little of it.
        let bears = match self.elsewhere && self.all_over() {
            true => FAR_FROM_MOST * self.processors,
            false => ONE_WAITS.max(EACH_WAITS * self.waiting.len() as f64),
        };
        self.shows(began);
        let (took, since) = (ended - began + BESIDE, ended - self.counted);
        self.over = (self.over - since * bears).max(0.0) + took;
        self.all += took;
        self.waited = self.waited * self.faded(since) + took;
        self.counted = ended;
    }

    /// What part of the time from when they left the other server until `stay` after they came they had lost by then, having
    /// waited for `all`.
    fn lost(&self, (all, stay): (f64, f64)) -> f64 {
        let way = 2.0 * self.cost;
        (all + way * self.processors) / (stay + way)
    }

    /// Whatever they did before `now` may be over: a stay is as good as it was at its best.
    fn shows(&mut self, now: f64) {
        let so_far = (self.all, now - self.came);
        if self
            .best
            .is_none_or(|best| self.lost(so_far) < self.lost(best))
        {
            self.best = Some(so_far);
        }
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

    /// Whether the machine's `processors` had better go from the server `here` to `place` at `now`, where `page` is that one
    /// of them needs, when a crossing takes `cost`, and to bring a page takes `each`, of many that follow each other and of
    /// others.
    #[allow(clippy::too_many_arguments)]
    pub fn go(
        &mut self,
        now: f64,
        here: Place,
        (place, page): (Place, u32),
        processors: usize,
        cost: f64,
        each: [f64; 2],
        full: bool,
    ) -> bool {
        let doubt = self.doubt.get(&place).copied().unwrap_or_default();
        let times = doubt.map(|doubt| f64::from(doubt.times).exp2());
        let (stays, vain) = match here {
            HOME => (
                [JUST_CAME, AT_HOME * times[SOME].min(1.0)],
                [IN_VAIN[ALL], AT_HOME],
            ),
            _ => ([JUST_CAME; 2], IN_VAIN),
        };
        let rested = |why: usize| {
            // What needs memory all over the machine does not doubt the way to where most of it lies: whatever a stay
            // there said, less is missing there.
            let doubted = doubt[why].times > 0
                && now - doubt[why].since < cost * vain[why] * times[why]
                && !(self.all_over() && self.mostly == Some(place));
            now - self.came > cost * stays[why] && !doubted
        };
        let lately = 4 * processors as u64;
        let there = |(to, at, _): &(Place, u64, Works)| *to == place && at + lately > self.asks;
        // One that takes turns on all of them is not at hand for each.
        let works = self.asked.values().map(|(.., works)| (works.what, *works));
        let which: HashMap<u32, Works> = works.collect();
        let brought = |works: &Works| f64::from(works.ahead) * each[usize::from(!works.in_a_row)];
        let longer = which.values().map(brought).sum::<f64>() > 2.0 * cost;
        let all = which.len() == processors && self.asked.values().all(there) && longer;
        let region = page / REGION;
        let known = self.known.get(&region).is_some_and(|known| *known >= KNOWN);
        // What needs memory all over the machine does not leave the server that has most of it for one of its programs
        // that works through a region: the others find most of their work here, and it waits while they are away.
        let known = known && !(self.all_over() && self.mostly == Some(here));
        let all = all || known;
        let some = self.over > cost * times[SOME].min(1.0);
        let why = match (all && rested(ALL), some && rested(SOME)) {
            (true, _) => Some(ALL),
            (_, true) => Some(SOME),
            _ => full.then_some(FULL),
        };
        self.went = why.map(|why| (place, why, region));
        self.went.is_some()
    }

    /// What the stay of the processors until `now`, when they leave, says of the way here; `cut` when they leave for
    /// something else than memory.
    pub fn verdict(&mut self, now: f64, cut: bool) -> Verdict {
        self.share = match self.went {
            // They work through memory of the other server's, and would do nothing here but wait for it.
            Some((_, ALL, _)) if !cut => self.processors,
            _ => self.waits(now),
        };
        self.shows(now);
        let (all, stay) = self.best.unwrap_or_default();
        let waited = all / (stay * self.processors).max(1e-9);
        match now - self.came > SHORT * self.cost {
            true => Verdict::Lost(
                (self.lost((all, stay)) * 1e3).round() as u32,
                (waited * 1e2).round() as u32,
            ),
            false if cut => Verdict::Nothing,
            false => Verdict::InVain,
        }
    }

    /// The processors are back at `now` from where they went for memory, of which the server there says `verdict`. Answers
    /// whether it was in vain.
    pub fn learn(&mut self, now: f64, verdict: Verdict) -> bool {
        let (verdict, waited) = match verdict {
            Verdict::Lost(lost, waited) => {
                let better = f64::from(lost) / 1e3 < self.share * BETTER;
                let verdict = [Verdict::InVain, Verdict::WorthIt][usize::from(better)];
                (verdict, f64::from(waited) / 1e2)
            }
            known => (known, 0.0),
        };
        if let Some((place, why, region)) = self.went.take() {
            if verdict != Verdict::Nothing {
                let known = self.known.entry(region).or_default();
                let well = verdict == Verdict::WorthIt && waited < HAS_ALL;
                *known = if well { (*known + 1).min(KNOWN) } else { 0 };
            }

            let doubt = self.doubt.entry(place).or_default().get_mut(why);
            let Some(Doubt { times, since }) = doubt else {
                return verdict == Verdict::InVain;
            };
            match verdict {
                Verdict::InVain => {
                    (*times, *since) = (((*times).max(0) + 1).min(MOST_DOUBT[why]), now)
                }
                Verdict::WorthIt => *times = ((*times).min(0) - 1).max(LEAST_DOUBT[why]),
                Verdict::Nothing | Verdict::Lost(..) => {}
            }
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
        hunger.come(1.0, 4, COST);
        hunger.asks(7, THERE, works(1));
        assert!(!hunger.go(1.0 + 0.3 * COST, AWAY, (THERE, 0), 1, COST, EACH, false));
        assert!(hunger.go(1.0 + 0.5 * COST, AWAY, (THERE, 0), 1, COST, EACH, false));
        assert!(!hunger.go(1.0 + 0.5 * COST, AWAY, (THERE, 0), 2, COST, EACH, false));
        hunger.asks(8, THERE, None);
        assert!(!hunger.go(1.0 + 0.5 * COST, AWAY, (THERE, 0), 2, COST, EACH, false));
        // It is the same one, on the other processor now.
        hunger.asks(8, THERE, works(1));
        assert!(!hunger.go(1.0 + 0.5 * COST, AWAY, (THERE, 0), 2, COST, EACH, false));
        hunger.asks(8, THERE, works(2));
        assert!(hunger.go(1.0 + 0.5 * COST, AWAY, (THERE, 0), 2, COST, EACH, false));
        // What each works through lies on a server of its own: going to either helps one of them alone.
        hunger.asks(8, THERE + 1, works(2));
        assert!(!hunger.go(1.0 + 0.5 * COST, AWAY, (THERE, 0), 2, COST, EACH, false));
        hunger.asks(8, THERE, works(2));
        assert!(hunger.go(1.0 + 0.5 * COST, AWAY, (THERE, 0), 2, COST, EACH, false));
        // The first found what it needs here.
        (0..8).for_each(|_| hunger.asks(8, THERE, works(2)));
        assert!(!hunger.go(1.0 + 0.5 * COST, AWAY, (THERE, 0), 2, COST, EACH, false));
    }

    #[test]
    fn processors_do_not_go_for_what_is_sooner_brought() {
        let mut hunger = Hunger::default();
        hunger.come(1.0, 4, COST);
        let mut goes = |first, second| {
            hunger.asks(7, THERE, first);
            hunger.asks(8, THERE, second);
            hunger.go(1.0 + COST, AWAY, (THERE, 0), 2, COST, EACH, false)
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
                .go(now, AWAY, (THERE, 0), 4, COST, EACH, false)
                .then_some(now - began)
        })
    }

    #[test]
    fn some_that_wait_go_once_they_waited_for_as_long_as_the_way_there_and_back() {
        let mut hunger = Hunger::default();
        hunger.come(1.0, 4, COST);
        let after = goes(&mut hunger, 1.0).unwrap();
        assert!((after - 2.0 * COST).abs() < 2e-4, "{after}");
        hunger.come(1.0, 4, COST);
        assert_eq!(goes(&mut hunger, 0.4), None);
    }

    #[test]
    fn what_was_in_vain_is_done_later_and_what_was_worth_it_sooner() {
        let mut hunger = Hunger::default();
        let mut last = 0.0;
        for _ in 0..5 {
            hunger.went = Some((THERE, SOME, 0));
            hunger.learn(1.0, Verdict::InVain);
            hunger.come(1.0, 4, COST);
            let after = goes(&mut hunger, 1.0).unwrap();
            assert!(after > last * 1.9);
            last = after;
        }
        // It counts from when it was in vain, however often they came since.
        hunger.come(1.0 + last, 4, COST);
        assert!((goes(&mut hunger, 1.0).unwrap() - 2.0 * COST).abs() < 2e-4);
        // Another server has nothing to do with it.
        hunger.come(1.0, 4, COST);
        hunger.waited(7, 1.0, 1.0 + 3.0 * COST);
        assert!(hunger.go(1.0 + 3.0 * COST, AWAY, (THERE + 1, 0), 4, COST, EACH, false));
        // Once it was worth it, nothing speaks against it any more.
        hunger.went = Some((THERE, SOME, 0));
        hunger.learn(1.0, Verdict::WorthIt);
        hunger.come(1.0, 4, COST);
        assert!((goes(&mut hunger, 1.0).unwrap() - COST).abs() < 2e-4);
    }

    #[test]
    fn far_from_most_of_the_machine_they_bear_little_and_go_back_whatever_a_stay_there_said() {
        let mut hunger = Hunger::default();
        let goes_with = |hunger: &mut Hunger, mostly: Option<Place>, share: f64| {
            hunger.scattered = 1.0;
            hunger.come(1.0, 4, COST);
            hunger.lies(mostly, AWAY, 1);
            goes(hunger, share)
        };
        // One of four that waits all the time stays where nobody has most of the machine, and where this server has:
        // the others run. Where another server has most of it, that is more than they bear.
        assert_eq!(goes_with(&mut hunger, None, 0.45), None);
        assert_eq!(goes_with(&mut hunger, Some(AWAY), 0.45), None);
        let after = goes_with(&mut hunger, Some(THERE), 0.75).unwrap();
        assert!(after < 12.0 * COST, "{after}");
        // Not for the little that is missing where they have nearly all they need.
        assert_eq!(goes_with(&mut hunger, Some(THERE), 0.3), None);
        // It was in vain five times: it is the way to most of the machine all the same.
        let doubt = Doubt { times: 5, since: 1.0 };
        hunger.doubt.insert(THERE, [doubt; 2]);
        assert!(goes_with(&mut hunger, None, 1.0).unwrap() > 20.0 * COST);
        assert!(goes_with(&mut hunger, Some(THERE), 1.0).unwrap() < 4.0 * COST);
        // What works through its memory in rows bears what it bears anywhere, and doubts as it does anywhere.
        hunger.scattered = 0.0;
        hunger.come(1.0, 4, COST);
        hunger.lies(Some(THERE), AWAY, 64);
        assert!(goes(&mut hunger, 1.0).unwrap() > 20.0 * COST);
        hunger.doubt.clear();
        hunger.come(1.0, 4, COST);
        hunger.lies(Some(THERE), AWAY, 64);
        assert_eq!(goes(&mut hunger, 0.45), None);
        // What it asks for says which of the two it is: a page or two at a time, nine times of ten.
        let mut hunger = Hunger::default();
        (0..5000).for_each(|ask| hunger.lies(None, AWAY, if ask % 2 == 0 { 2 } else { 64 }));
        assert!(!hunger.all_over());
        (0..5000).for_each(|ask| hunger.lies(None, AWAY, if ask % 40 == 0 { 64 } else { 2 }));
        assert!(hunger.all_over());
    }

    #[test]
    fn processors_go_at_once_to_a_region_where_they_had_all_they_needed() {
        let mut hunger = Hunger::default();
        let page = 5 * REGION + 7;
        let goes = |hunger: &mut Hunger, page: u32, after: f64| {
            hunger.come(1.0, 2, COST);
            hunger.go(
                1.0 + after * COST,
                AWAY,
                (THERE, page),
                2,
                COST,
                EACH,
                false,
            )
        };
        let learn = |hunger: &mut Hunger, verdict: Verdict| {
            hunger.went = Some((THERE, ALL, page / REGION));
            hunger.share = 2.0;
            hunger.learn(1.0, verdict)
        };
        // Once is not enough.
        assert!(!learn(&mut hunger, Verdict::Lost(600, 10)));
        assert!(!goes(&mut hunger, page, 0.5));
        assert!(!learn(&mut hunger, Verdict::Lost(600, 10)));
        assert!(goes(&mut hunger, page, 0.5));
        // Not from where most of the machine lies, for one of them.
        let from_most = |hunger: &mut Hunger, mostly: Place, few: bool| {
            hunger.scattered = f64::from(u8::from(few));
            hunger.come(1.0, 2, COST);
            hunger.lies(Some(mostly), AWAY, 64);
            hunger.go(1.0 + 0.5 * COST, AWAY, (THERE, page), 2, COST, EACH, false)
        };
        // What needs memory all over the machine stays there; what works through it in rows goes, as from anywhere.
        assert!(!from_most(&mut hunger, AWAY, true) && from_most(&mut hunger, THERE, true));
        assert!(from_most(&mut hunger, AWAY, false) && from_most(&mut hunger, THERE, false));
        hunger.scattered = 0.0;
        // Not before they are here for a moment, and not to what lies elsewhere.
        assert!(!goes(&mut hunger, page, 0.3));
        assert!(!goes(&mut hunger, page + REGION, 0.5));
        // It was worth it, but they waited there for much: it is not known any more.
        assert!(!learn(&mut hunger, Verdict::Lost(600, 40)));
        assert!(!goes(&mut hunger, page, 0.5));
        // What was in vain for all of them is not done again at once, and each time for twice as long.
        (0..2).for_each(|_| _ = learn(&mut hunger, Verdict::Lost(600, 10)));
        assert!(learn(&mut hunger, Verdict::InVain));
        (0..2).for_each(|_| _ = learn(&mut hunger, Verdict::Lost(600, 10)));
        assert!(goes(&mut hunger, page, 0.5));
        hunger.doubt.get_mut(&THERE).unwrap()[ALL] = Doubt {
            times: 2,
            since: 1.0,
        };
        assert!(!goes(&mut hunger, page, 1.5) && goes(&mut hunger, page, 1.7));
    }

    #[test]
    fn who_waits_for_what_another_asked_for_waits_too() {
        let mut hunger = Hunger::default();
        hunger.come(1.0, 2, COST);
        hunger.waits_too(8, 5, 1.001);
        hunger.waits_too(9, 500, 1.001);
        hunger.came(Run::new(0, 16, 1), 7, 1.0, 1.002);
        assert!(
            (hunger.all - (0.003 + 2.0 * BESIDE)).abs() < 1e-9,
            "{}",
            hunger.all
        );
        assert_eq!(hunger.waiting.len(), 2);
        // It asks for another page: it waits for the first no longer.
        hunger.asks(9, THERE, None);
        hunger.came(Run::new(500, 1, 1), 7, 1.002, 1.003);
        assert_eq!(hunger.waiting.len(), 2);
    }

    #[test]
    fn processors_go_when_there_is_no_room_and_learn_no_doubt_from_it() {
        let mut hunger = Hunger::default();
        hunger.come(1.0, 2, COST);
        assert!(!hunger.go(1.0, AWAY, (THERE, 0), 2, COST, EACH, false));
        assert!(hunger.go(1.0, AWAY, (THERE, 0), 2, COST, EACH, true));
        assert!(hunger.learn(1.0, Verdict::InVain));
        assert!(hunger.doubt[&THERE].iter().all(|doubt| doubt.times == 0));
    }

    #[test]
    fn a_stay_is_judged_by_what_it_lost_and_the_next_one_by_what_they_waited_lately() {
        let mut hunger = Hunger::default();
        hunger.come(1.0, 4, COST);
        let verdict = |hunger: &mut Hunger, crossings: f64, processors: usize, cut: bool| {
            hunger.processors = processors as f64;
            hunger.verdict(1.0 + crossings * COST, cut)
        };
        assert_eq!(verdict(&mut hunger, 0.5, 1, false), Verdict::InVain);
        assert_eq!(verdict(&mut hunger, 0.5, 1, true), Verdict::Nothing);
        // Nothing runs on the way there and back.
        assert_eq!(verdict(&mut hunger, 2.0, 1, true), Verdict::Lost(500, 0));
        assert_eq!(verdict(&mut hunger, 6.0, 2, true), Verdict::Lost(500, 0));
        // A stay is as good as it was at its best: what came after that is no fault of the way there.
        hunger.waited(7, 1.0 + 10.0 * COST, 1.0 + 20.0 * COST);
        assert_eq!(verdict(&mut hunger, 20.0, 1, true), Verdict::Lost(167, 0));
        // Most of the time at first, and then seldom.
        hunger.come(1.0, 1, COST);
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
                Verdict::Lost(all, waited) => {
                    assert!((f64::from(all) / 1e3 - lost).abs() < 0.01, "{all}");
                    assert!(
                        (f64::from(waited) / 1e2 - (lost * (to + 2.0) - 2.0) / to).abs() < 0.02
                    );
                }
                other => panic!("{other:?}"),
            }
            assert!((hunger.share - share).abs() < 0.05, "{}", hunger.share);
        }
        // When something works through the memory there for each of them, that has only begun.
        for thread in [7, 8] {
            hunger.asks(thread, THERE, works(thread as u32));
        }
        assert!(hunger.go(1.0 + 90.0 * COST, AWAY, (THERE, 0), 2, COST, EACH, false));
        hunger.over = 0.0;
        verdict(&mut hunger, 90.0, 2, false);
        assert_eq!(hunger.share, 2.0);
        assert!(!hunger.learn(1.0, Verdict::Lost(1400, 0)));
        assert!(hunger.learn(1.0, Verdict::Lost(1600, 0)));
        for verdict in [
            Verdict::InVain,
            Verdict::WorthIt,
            Verdict::Nothing,
            Verdict::Lost(0, 0),
            Verdict::Lost(1700, 85),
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
        sides[at].come(now, 2, COST);
        while now < 60.0 {
            now += 1e-4;
            spent[at] += 1e-4;
            let here = &mut sides[at];
            here.asks(7, places[1 - at], None);
            here.waited(7, now - shares[at] * 1e-4 + BESIDE, now);
            let goes = here.go(now, places[at], (places[1 - at], 0), 2, COST, EACH, false);
            if goes || (at == 1 && now - here.came > 20.0 * COST) {
                let verdict = here.verdict(now, !goes);
                (at, now) = (1 - at, now + COST);
                sides[at].learn(now, verdict);
                sides[at].come(now, 2, COST);
            }
        }
        spent[1] / (spent[0] + spent[1])
    }

    #[test]
    fn many_that_wait_a_little_stay() {
        // Four that each wait for so much of the time, a tenth of a millisecond for each page.
        let goes = |share: f64| {
            let mut hunger = Hunger::default();
            hunger.come(1.0, 4, COST);
            (1..100_000).any(|ask| {
                let now = 1.0 + f64::from(ask) * 1e-4;
                (0..4).for_each(|thread| hunger.waited(thread, now - share * 1e-4 + BESIDE, now));
                hunger.go(now, AWAY, (THERE, 0), 4, COST, EACH, false)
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
