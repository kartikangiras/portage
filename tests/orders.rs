//! Walks through every order in which things can happen to a page of a machine that lives on several servers, and checks at
//! each step that the machine reads what it wrote last, and that it never gets stuck.
//!
//!   rustc -O --edition 2024 orders.rs -o .built/orders
//!   .built/orders                                        one server that lends
//!   .built/orders --lenders 2 --writes 2 --losses 1      two of them: some minutes, and 6 GiB of memory
//!   .built/orders --writes 5 --losses 4                  more of what makes it longer
//!
//! What is here is what source/worker/vmm/src/vm/portage does, for one page, cut into the pieces between which something
//! else may happen: the machine writes, a page is asked for, comes, and is noted down, pages change places while the machine
//! runs, the processors leave and arrive, and a server dies at any moment, whatever is on its way then. The functions have
//! the names of those that they stand for. The page comes along with its neighbours too, so it is asked for at any time.
//!
//! A walk that finds nothing is worth something only if it can find something. So it is done again for each of the
//! mistakes in MISTAKES, with that mistake in it: each has to be found, and the shortest way to it is printed.

use std::hash::{Hash, Hasher};

/// What a page holds, by the number of the write: 0 for what it was before any.
type Held = u8;
/// The most servers that lend.
const LENDERS: usize = 2;
const DISK: usize = LENDERS;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Whose {
    Home,
    /// A server's that lends, or the disk's.
    Of(usize),
}

/// Whether a page is at a second place, too, and what it was when both had the same.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Both {
    Not,
    Was(Held),
    /// It is what it was: the host tells of the first write into it.
    Sealed,
}

/// Where the processors are.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum At {
    Home,
    /// They are being stopped at home, to go there, and the devices, too.
    Stopping(usize),
    /// All stand still.
    Still(usize),
    /// They are on their way there, with what changed, and whether the page is kept here no longer.
    Going(usize, Option<Held>, bool),
    There(usize),
    LeavingThere(usize),
    /// On their way back, with what changed. Before them comes what that server's own page is now, if it was written into.
    Back(usize, Option<Held>, Option<Held>, bool),
}

/// What the home says to a server that lends, one after another.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Said {
    Ask,
    /// I have it too, from my disk.
    Took,
    /// The page is yours from now on.
    Have(Held),
    /// It is mine again.
    Back,
    /// I had it too, and have it no longer: it is this now, or what you have.
    Gone(Option<Held>),
}

/// What the other answers.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Answer {
    Page(Held),
    Done,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Wire<T>([Option<T>; 5]);

impl<T: Copy> Wire<T> {
    fn first(&self) -> Option<T> {
        self.0[0]
    }

    fn take(&mut self) {
        self.0.rotate_left(1);
        self.0[4] = None;
    }

    fn say(&mut self, what: T) {
        let free = self.0.iter_mut().find(|one| one.is_none());
        *free.expect("a longer wire") = Some(what);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Home {
    /// What lies in its memory: whatever is there can be read by the machine, whatever is noted down.
    memory: Option<Held>,
    whose: Whose,
    both: [Both; LENDERS + 1],
    /// Whom the page was asked of, and what lies in memory already but is not noted down yet, and of whom.
    coming: Option<usize>,
    copied: Option<(usize, Held)>,
    /// Whoever writes into it waits.
    shut: bool,
    /// A device waits for it, and does not stand still before it has it.
    device: bool,
    /// The disk does not have it as it is here.
    stale: bool,
    disk: Held,
    /// What came ahead of the processors, for the disk.
    ahead: Option<Held>,
    tends: Tends,
    /// What was read from the disk to be given to a server, and whether anything was kept since.
    filling: Option<(Held, bool)>,
}

/// How far the thread is that has pages change places while the machine runs, with whom, and with what.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Tends {
    Not,
    Exchange(u8, usize, Held),
    Adopt(usize),
    Return(u8, usize, Held, bool),
    FillHere(usize, Held),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Lender {
    /// Its program runs, and the home counts on it; and whether it is found to answer no more.
    alive: bool,
    known: bool,
    over: bool,
    memory: Option<Held>,
    own: bool,
    both: Both,
    coming: bool,
    copied: Option<Held>,
    /// The machine wrote into it since the processors came.
    wrote: bool,
    /// The processors left, and the page is to go with what else went back, but is still in memory.
    forgets: bool,
    said: Wire<Said>,
    answers: Wire<Answer>,
    /// What it asked the home for, and what the home gave.
    asks: bool,
    given: Option<Held>,
}

const NEW: Lender = Lender {
    alive: true,
    known: true,
    over: false,
    memory: None,
    own: false,
    both: Both::Not,
    coming: false,
    copied: None,
    wrote: false,
    forgets: false,
    said: Wire([None; 5]),
    answers: Wire([None; 5]),
    asks: false,
    given: None,
};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct State {
    at: At,
    /// What the machine wrote last, and what that was as the processors last left home.
    now: Held,
    left: Held,
    writes: u8,
    losses: u8,
    home: Home,
    lends: [Lender; LENDERS],
}

/// What can be done wrong, each a line or two of the real thing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mistake {
    AskedAsItGoes,
    NotShut,
    ReadBeforeShut,
    NotGiven,
    NotKept,
    WasWhatItIs,
    TookUnsaid,
    ReturnsUnsaid,
    ReturnsUnkept,
    ReturnsUnheard,
    StaysInMemory,
    LeavesTooSoon,
    LinesLeftBehind,
    SealIgnored,
    OtherSealIgnored,
    KeptTooSoon,
    TakenTooSoon,
    OwnNotSent,
    NotSetBack,
    ForgottenWithIt,
    NotGivenUp,
    FilledWithOld,
    GivenAsItGoes,
}

use Mistake::*;

const MISTAKES: [(Mistake, &str); 23] = [
    (AskedAsItGoes, "a page is asked for again before it is out of memory"),
    (NotShut, "a page is given away while it can still be written into"),
    (ReadBeforeShut, "a page is read to be given away before it is shut"),
    (NotGiven, "a page changes places, and the other server is not told"),
    (NotKept, "a page that is given away is not kept on the disk"),
    (WasWhatItIs, "a page that came is compared with what it is by now, not with what came"),
    (TookUnsaid, "a page comes from the disk, and the server that it belongs to is not told"),
    (ReturnsUnsaid, "a page goes back, and what the machine wrote into it here is not said"),
    (ReturnsUnkept, "a page goes back changed, and the disk is not told"),
    (ReturnsUnheard, "a page goes back to a server that turns out to be gone, and is thought to be on the disk"),
    (StaysInMemory, "a page went, and stays in memory"),
    (LeavesTooSoon, "the processors leave while pages are still on their way"),
    (LinesLeftBehind, "the processors leave, and what changed of a page stays behind"),
    (SealIgnored, "a sealed page is written into, and nobody notes that"),
    (OtherSealIgnored, "a page that changed on one server stays sealed towards another"),
    (KeptTooSoon, "the disk takes what comes ahead of the processors before they are there"),
    (TakenTooSoon, "what comes with the processors is taken in before all of it is there"),
    (OwnNotSent, "what was written into a server's own memory is not sent home"),
    (NotSetBack, "a server is lost, and the machine goes on as if it had come back from it"),
    (ForgottenWithIt, "a server is lost, and what was here of its memory is not the disk's"),
    (NotGivenUp, "a server that is lost is not given up before the devices stand still, and one waits for its page"),
    (FilledWithOld, "a server that is back is given what the disk had a moment ago"),
    (GivenAsItGoes, "a server is given a page that it is still taking out of its memory"),
];

type Wrong = &'static str;

/// Every state that can come next, and what happened.
struct Next<'a> {
    from: &'a State,
    mistake: Option<Mistake>,
    lenders: usize,
    most: (u8, u8),
    next: Vec<(State, &'static str)>,
}

impl Next<'_> {
    fn is(&self, mistake: Mistake) -> bool {
        self.mistake == Some(mistake)
    }

    fn can(&mut self, what: &'static str, act: impl FnOnce(&mut State)) {
        let mut state = *self.from;
        act(&mut state);
        state.home.device &= state.home.memory.is_none();
        self.next.push((state, what));
    }

    fn all(&mut self) -> Result<(), Wrong> {
        self.machine()?;
        self.serve()?;
        self.takes();
        self.tends()?;
        self.leaves()?;
        self.arrives()?;
        for lender in 0..self.lenders {
            self.gives(lender)?;
            self.away(lender)?;
            self.fills(lender);
            self.dies(lender);
        }
        Ok(())
    }

    /// The machine reads what lies in the memory where it runs, whatever is noted down, and may write into it.
    fn machine(&mut self) -> Result<(), Wrong> {
        let State { at, now, writes, home, lends, .. } = *self.from;
        let memory = match at {
            At::Home => home.memory,
            At::There(at) if lends[at].alive => lends[at].memory,
            _ => return Ok(()),
        };
        let Some(held) = memory else {
            return Ok(());
        };
        if held != now {
            return Err("the machine reads what is not what it wrote last");
        }
        if writes == self.most.0 || (at == At::Home && home.shut) {
            return Ok(());
        }
        let sealed = !self.is(SealIgnored);
        self.can("the machine writes", |state| {
            state.writes += 1;
            state.now = state.writes;
            let unseal = |both: &mut Both| {
                if sealed && *both == Both::Sealed {
                    *both = Both::Was(held);
                }
            };
            match at {
                At::There(at) => {
                    let there = &mut state.lends[at];
                    unseal(&mut there.both);
                    (there.memory, there.wrote) = (Some(state.now), true);
                }
                _ => {
                    state.home.both.iter_mut().for_each(unseal);
                    state.home.memory = Some(state.now);
                }
            }
        });
        Ok(())
    }

    /// Whether the home has the page, as far as it knows.
    fn here(&self) -> bool {
        let home = &self.from.home;
        home.whose == Whose::Home || home.both.iter().any(|both| *both != Both::Not)
    }

    /// At home something waits for the page, or for one beside it.
    fn serve(&mut self) -> Result<(), Wrong> {
        let State { at, home, .. } = *self.from;
        let waits = home.copied.is_some() || home.coming.is_some() || matches!(home.tends, Tends::FillHere(..));
        let runs = matches!(at, At::Home | At::Stopping(_));
        if runs && !home.device && home.memory.is_none() {
            self.can("a device needs the page", |state| state.home.device = true);
        }
        if !(runs || matches!(at, At::Still(_))) || waits {
            return Ok(());
        }
        if self.here() {
            let idle = home.tends == Tends::Not;
            return match home.memory {
                None if idle && at == At::Home => Err("the page is noted down as here, and is not: the machine waits forever"),
                _ => Ok(()),
            };
        }
        if home.shut && !self.is(AskedAsItGoes) {
            return Ok(());
        }
        self.bring();
        Ok(())
    }

    /// Has the page come here from wherever it is.
    fn bring(&mut self) {
        match self.from.home.whose {
            Whose::Home => {}
            Whose::Of(DISK) => self.can("the home reads the page from its disk", |state| {
                let home = &mut state.home;
                home.memory.get_or_insert(home.disk);
                home.copied = Some((DISK, home.disk));
            }),
            Whose::Of(of) => {
                self.can("the home asks for the page", |state| {
                    state.home.coming = Some(of);
                    state.lends[of].said.say(Said::Ask);
                });
                // It is told so, and nobody waits until it heard that: here not more than two such words are on their way.
                let there = &self.from.lends[of];
                let on_the_way = there.said.0.iter().flatten().count() + there.answers.0.iter().flatten().count();
                let untold = self.is(TookUnsaid);
                if on_the_way < 2 && !there.over {
                    self.can("the home reads the page from its disk, and tells the lender", |state| {
                        let home = &mut state.home;
                        home.memory.get_or_insert(home.disk);
                        home.copied = Some((of, home.disk));
                        if !untold {
                            state.lends[of].said.say(Said::Took);
                        }
                    });
                }
            }
        }
    }

    /// What was asked for comes: first it is in memory, and only then noted down.
    fn takes(&mut self) {
        let was_now = self.is(WasWhatItIs);
        let note = |both: &mut Both, came: Held, memory: Option<Held>| {
            if *both == Both::Not {
                *both = Both::Was(if was_now { memory.unwrap_or(came) } else { came });
            }
        };
        if let Some((of, held)) = self.from.home.copied {
            self.can("the home notes down that the page came", |state| {
                let home = &mut state.home;
                note(&mut home.both[of], held, home.memory);
                (home.copied, home.coming, home.stale) = (None, None, false);
            });
        }
        for of in 0..self.lenders {
            let there = &self.from.lends[of];
            match there.answers.first() {
                Some(Answer::Page(held)) if self.from.home.copied.is_none() => {
                    self.can("the page comes home", |state| {
                        state.home.memory.get_or_insert(held);
                        state.home.copied = Some((of, held));
                        state.lends[of].answers.take();
                    });
                }
                Some(Answer::Done) => self.can("the home hears that it was heard", |state| state.lends[of].answers.take()),
                _ => {}
            }
            if !there.alive {
                continue;
            }
            if let Some(held) = there.copied {
                self.can("the lender notes down that the page came", |state| {
                    let there = &mut state.lends[of];
                    note(&mut there.both, held, there.memory);
                    (there.copied, there.coming) = (None, false);
                });
            } else if let Some(held) = there.given {
                self.can("the page comes to the lender", |state| {
                    let there = &mut state.lends[of];
                    there.memory.get_or_insert(held);
                    (there.copied, there.given) = (Some(held), None);
                });
            }
        }
    }

    /// Pages change places while the machine runs at home, one step after another.
    fn tends(&mut self) -> Result<(), Wrong> {
        let State { at, home, .. } = *self.from;
        let Home { memory, whose, .. } = home;
        let there = |held: Option<Held>| held.ok_or("the monitor reads a page that is not in its memory");
        let [not_shut, unshut, not_given] = [NotShut, ReadBeforeShut, NotGiven].map(|one| self.is(one));
        let [not_kept, unsaid, unkept, unheard, stays] =
            [NotKept, ReturnsUnsaid, ReturnsUnkept, ReturnsUnheard, StaysInMemory].map(|one| self.is(one));
        // Whoever is told something may be gone. That shows at once or later: if at once, all stays as it is.
        if let Tends::Exchange(0, to, _) | Tends::Return(1, to, ..) = home.tends
            && to != DISK
            && !self.from.lends[to].alive
        {
            self.can("the lender cannot be told, for it is gone: the page stays", |state| {
                (state.home.shut, state.home.tends) = (false, Tends::Not);
                state.home.stale &= !unheard;
            });
        }
        match home.tends {
            Tends::Not if at == At::Home && !home.shut && home.copied.is_none() => {
                let with = (0..=DISK).filter(|with| home.both[*with] != Both::Not);
                let with: Vec<usize> = with.collect();
                if whose == Whose::Home && with.is_empty() {
                    let held = there(memory)?;
                    let places = (0..self.lenders).filter(|to| self.from.lends[*to].known);
                    for to in places.chain([DISK]).collect::<Vec<_>>() {
                        self.can("nothing used the page for long: it is shut, to go", |state| {
                            state.home.shut = !not_shut && !unshut;
                            state.home.tends = Tends::Exchange(0, to, held);
                        });
                    }
                }
                if let (Whose::Of(of), [with]) = (whose, &with[..]) && of == *with {
                    self.can("the page was needed again soon: it is the home's own now", |state| {
                        (state.home.whose, state.home.both[of], state.home.stale) = (Whose::Home, Both::Not, false);
                        state.home.tends = if of == DISK { Tends::Not } else { Tends::Adopt(of) };
                    });
                    if let Both::Was(was) = home.both[of] {
                        let held = there(memory)?;
                        self.can("too many are here: the page is shut, to go back", |state| {
                            state.home.shut = true;
                            state.home.tends = Tends::Return(0, of, held, held != was);
                        });
                    }
                }
            }
            Tends::Exchange(step, to, held) => self.can(
                ["the lender is told that it is its own", "it is kept on the disk", "it is noted down as gone",
                    "it is taken out of memory", "whoever waited for it goes on"][usize::from(step)],
                |state| {
                    let home = &mut state.home;
                    home.tends = Tends::Exchange(step + 1, to, held);
                    match step {
                        0 => {
                            home.shut = !not_shut;
                            if to != DISK && !not_given {
                                state.lends[to].said.say(Said::Have(held));
                            }
                        }
                        1 if not_kept && to != DISK => {}
                        1 => home.keep(held),
                        2 => (home.whose, home.stale) = (Whose::Of(to), false),
                        3 if stays => {}
                        3 => home.memory = None,
                        _ => (home.shut, home.tends) = (false, Tends::Not),
                    }
                },
            ),
            Tends::Adopt(of) => self.can("the lender is told that it is not its own any more", |state| {
                state.home.tends = Tends::Not;
                state.lends[of].said.say(Said::Back);
            }),
            Tends::Return(step, to, held, changed) => self.can(
                ["it is kept on the disk if it has to be", "the lender is told what it is now", "it is noted down as gone",
                    "it is taken out of memory", "whoever waited for it goes on"][usize::from(step)],
                |state| {
                    let home = &mut state.home;
                    home.tends = Tends::Return(step + 1, to, held, changed);
                    match step {
                        0 if (changed || home.stale) && !unkept && !unheard => home.keep(held),
                        0 => home.stale |= changed,
                        1 if to == DISK => {}
                        1 => {
                            let changed = (changed && !unsaid).then_some(held);
                            state.lends[to].said.say(Said::Gone(changed));
                        }
                        // As it was done at first: kept once that server was told.
                        2 if unheard && home.stale => {
                            home.keep(held);
                            home.both[to] = Both::Not;
                        }
                        2 => (home.both[to], home.stale) = (Both::Not, false),
                        3 => home.memory = None,
                        _ => (home.shut, home.tends) = (false, Tends::Not),
                    }
                },
            ),
            // The machine may have written into it since it was read: that goes along as the processors next leave.
            Tends::FillHere(to, held) => self.can("the home notes down that it is the lender's", |state| {
                let home = &mut state.home;
                home.tends = Tends::Not;
                (home.both[DISK], home.whose, home.stale) = (Both::Not, Whose::Of(to), true);
                home.both[to] = Both::Was(held);
            }),
            Tends::Not => {}
        }
        Ok(())
    }

    /// The processors stand still at home, and go once nothing is on its way.
    fn leaves(&mut self) -> Result<(), Wrong> {
        let State { at, now, home, .. } = *self.from;
        if at == At::Home && home.tends == Tends::Not {
            for to in (0..self.lenders).filter(|to| self.from.lends[*to].known).collect::<Vec<_>>() {
                self.can("the processors stop, to go to a lender", |state| state.at = At::Stopping(to));
            }
        }
        // Not while pages change places.
        if let At::Stopping(to) = at && !home.device && home.tends == Tends::Not {
            let there = self.from.lends[to].known;
            self.can("they and the devices stand still", |state| state.at = if there { At::Still(to) } else { At::Home });
        }
        // What is here of the disk's memory is looked through at home, and goes back to it.
        let (tidies, to) = match at {
            At::Still(to) => (false, to),
            At::Home if home.tends == Tends::Not && home.both[DISK] != Both::Not => (true, DISK),
            _ => return Ok(()),
        };
        let owed = |lender: &Lender| lender.said.first().is_some() || lender.answers.first().is_some();
        let owed = self.from.lends.iter().any(owed) || home.coming.is_some();
        if home.copied.is_some() || (owed && !tidies && !self.is(LeavesTooSoon)) {
            return Ok(());
        }
        let mut changed = None;
        if let Both::Was(was) = home.both[to] {
            let held = home.memory.ok_or("the monitor compares a page that is not in its memory")?;
            changed = (held != was).then_some(held);
        }
        let alone = (0..=DISK).all(|with| with == to || home.both[with] == Both::Not);
        let guest = home.whose == Whose::Of(to) && home.both[to] != Both::Not && alone;
        let said = changed.filter(|_| !self.is(LinesLeftBehind));
        let stays = self.is(StaysInMemory);
        for goes in [false, true] {
            if goes && !guest {
                continue;
            }
            self.can(if goes { "they leave, and the page goes back" } else { "they leave" }, |state| {
                let home = &mut state.home;
                if let Some(held) = changed {
                    (home.both[to], home.stale) = (Both::Was(held), true);
                }
                if goes {
                    if let (true, Some(held)) = (home.stale, home.memory) {
                        home.keep(held);
                    }
                    (home.both[to], home.stale) = (Both::Not, false);
                    home.memory = home.memory.filter(|_| stays);
                }
                state.left = now;
                state.at = if tidies { At::Home } else { At::Going(to, said, goes) };
            });
        }
        Ok(())
    }

    /// The processors come to a lender, or home from it.
    fn arrives(&mut self) -> Result<(), Wrong> {
        match self.from.at {
            At::Going(to, changed, dropped) if self.from.lends[to].alive && !self.from.lends[to].forgets => {
                let there = &self.from.lends[to];
                if (changed.is_some() || dropped) && there.both == Both::Not {
                    return Err("what comes to the lender is not at both");
                }
                self.can("the processors arrive at the lender", |state| {
                    let there = &mut state.lends[to];
                    there.wrote = false;
                    if let Some(held) = changed {
                        there.memory = Some(held);
                        there.both = if there.both == Both::Sealed { Both::Sealed } else { Both::Was(held) };
                    }
                    if dropped {
                        there.both = Both::Not;
                    }
                    state.at = At::There(to);
                });
            }
            At::Back(of, Some(own), changed, dropped) => {
                let too_soon = self.is(KeptTooSoon);
                self.can("what the lender's own page is now comes ahead of the processors", |state| {
                    state.home.ahead = Some(own);
                    if too_soon {
                        state.home.keep(own);
                    }
                    state.at = At::Back(of, None, changed, dropped);
                });
            }
            At::Back(of, None, changed, dropped) => {
                let home = &self.from.home;
                if (changed.is_some() || dropped) && home.both[of] == Both::Not {
                    return Err("what comes home is not at both");
                }
                if self.is(TakenTooSoon) && let Some(held) = changed && home.memory != changed {
                    self.can("a part of what comes with them is taken in", |state| state.home.memory = Some(held));
                }
                let ignored = self.is(OtherSealIgnored);
                self.can("the processors arrive at home", |state| {
                    let home = &mut state.home;
                    if let Some(own) = home.ahead.take() {
                        home.keep(own);
                    }
                    if let (Some(held), Some(was)) = (changed, home.memory) {
                        for (with, both) in home.both.iter_mut().enumerate() {
                            match both {
                                Both::Sealed if with != of && !ignored => *both = Both::Was(was),
                                Both::Was(was) if with == of => *was = held,
                                _ => {}
                            }
                        }
                        (home.memory, home.stale) = (Some(held), true);
                    }
                    if dropped {
                        home.both[of] = Both::Not;
                    }
                    (state.at, state.left) = (At::Home, state.now);
                });
            }
            _ => {}
        }
        // Nobody touches the memory that they left: what did not change for long is sealed.
        let away = match self.from.at {
            At::Going(with, ..) | At::There(with) | At::LeavingThere(with) => with,
            _ => return Ok(()),
        };
        if let (Both::Was(was), held) = (self.from.home.both[away], self.from.home.memory) && held == Some(was) {
            self.can("the home seals the page", |state| state.home.both[away] = Both::Sealed);
        }
        Ok(())
    }

    /// What a lender does with what it hears, and what the home does with what that asks.
    fn gives(&mut self, of: usize) -> Result<(), Wrong> {
        let there = &self.from.lends[of];
        // What it is given for its own waits until it took out of memory what the processors left behind there.
        let waits = |said: &Said| there.forgets && matches!(said, Said::Have(_)) && !self.is(GivenAsItGoes);
        if there.alive && let Some(said) = there.said.first().filter(|said| !waits(said)) {
            let wrong = match said {
                Said::Ask | Said::Took => {
                    (there.memory.is_none() || !there.own).then_some("the lender is asked for what it does not have")
                }
                Said::Have(_) => (there.own || there.both != Both::Not).then_some("the lender is given what it has"),
                Said::Back => (!there.own).then_some("what is taken back is not the lender's"),
                Said::Gone(_) => (!there.own || there.both == Both::Not).then_some("what goes back was not away"),
            };
            if let Some(wrong) = wrong {
                return Err(wrong);
            }
            self.can("the lender hears that, and answers", |state| {
                let there = &mut state.lends[of];
                there.said.take();
                let answer = match (said, there.memory) {
                    (Said::Ask | Said::Took, Some(held)) => {
                        if there.both == Both::Not {
                            there.both = Both::Was(held);
                        }
                        if said == Said::Ask { Answer::Page(held) } else { Answer::Done }
                    }
                    (Said::Have(held), _) => {
                        (there.memory, there.own) = (Some(held), true);
                        Answer::Done
                    }
                    (Said::Back, _) => {
                        (there.memory, there.own, there.both) = (None, false, Both::Not);
                        Answer::Done
                    }
                    (Said::Gone(held), was) => {
                        (there.memory, there.both) = (held.or(was), Both::Not);
                        Answer::Done
                    }
                    (Said::Ask | Said::Took, None) => unreachable!("said above"),
                };
                there.answers.say(answer);
            });
        }
        if !there.asks || !matches!(self.from.at, At::There(at) | At::LeavingThere(at) if at == of) {
            return Ok(());
        }
        let home = &self.from.home;
        if home.copied.is_some() || home.coming.is_some() {
            return Ok(());
        }
        if !self.here() {
            if home.whose == Whose::Of(of) {
                return Err("the lender asks for a page of its own");
            }
            self.bring();
            return Ok(());
        }
        let held = home.memory.ok_or("the home gives a page that is not in its memory")?;
        self.can("the home gives the page", |state| {
            if state.home.both[of] == Both::Not {
                state.home.both[of] = Both::Was(held);
            }
            (state.lends[of].asks, state.lends[of].given) = (false, Some(held));
        });
        Ok(())
    }

    /// The processors are at a lender: they need the page, and leave again.
    fn away(&mut self, of: usize) -> Result<(), Wrong> {
        let there = self.from.lends[of];
        let here = there.own || there.both != Both::Not;
        let waits = there.coming || there.copied.is_some();
        match self.from.at {
            At::There(at) if at == of && there.alive => {
                if here && there.memory.is_none() {
                    return Err("the page is noted down as at the lender, and is not: the machine waits forever");
                }
                if !here && !waits {
                    self.can("the lender asks for the page", |state| {
                        (state.lends[of].coming, state.lends[of].asks) = (true, true);
                    });
                }
                self.can("the processors stop, to go home", |state| state.at = At::LeavingThere(of));
            }
            At::LeavingThere(at) if at == of && there.alive && (!waits || self.is(LeavesTooSoon)) => {
                let own = there.own && there.wrote && there.both == Both::Not && !self.is(OwnNotSent);
                let own = there.memory.filter(|_| own);
                let mut changed = None;
                if let Both::Was(was) = there.both {
                    let held = there.memory.ok_or("the lender compares a page that is not in its memory")?;
                    changed = (held != was).then_some(held);
                }
                let said = changed.filter(|_| !self.is(LinesLeftBehind));
                for goes in [false, true] {
                    if goes && (there.own || there.both == Both::Not) {
                        continue;
                    }
                    self.can(if goes { "they leave the lender, and the page goes back" } else { "they leave the lender" }, |state| {
                        let there = &mut state.lends[of];
                        if let Some(held) = changed {
                            there.both = Both::Was(held);
                        }
                        if goes {
                            (there.both, there.forgets) = (Both::Not, true);
                        }
                        state.at = At::Back(of, own, said, goes);
                    });
                }
            }
            _ => {}
        }
        if there.forgets {
            let stays = self.is(StaysInMemory);
            self.can("the lender takes the page out of memory", |state| {
                let there = &mut state.lends[of];
                there.memory = there.memory.filter(|_| stays);
                there.forgets = false;
            });
        }
        let left = !matches!(self.from.at, At::There(at) | At::LeavingThere(at) if at == of);
        if let Both::Was(was) = there.both && left && there.alive && there.memory == Some(was) {
            self.can("the lender seals the page", |state| state.lends[of].both = Both::Sealed);
        }
        Ok(())
    }

    /// A lender that is there anew gets what the disk has.
    fn fills(&mut self, to: usize) {
        let State { at, home, lends, .. } = *self.from;
        let there = lends[to];
        let of_disk = home.whose == Whose::Of(DISK) && home.copied.is_none() && there.known;
        let is_there = matches!(at, At::Going(at, ..) | At::There(at) | At::LeavingThere(at) | At::Back(at, ..) if at == to);
        let free = home.tends == Tends::Not && !matches!(at, At::Still(_)) && !is_there;
        // The home waits until it is answered, and that is after all that was said before.
        let hears = there.alive && there.said.first().is_none() && there.answers.first().is_none();
        let hears = hears && (!there.forgets || self.is(GivenAsItGoes));
        if of_disk && !self.here() && home.filling.is_none() {
            self.can("the home reads the page from its disk, for a lender", |state| {
                state.home.filling = Some((state.home.disk, false));
            });
        }
        if let Some((held, kept)) = home.filling {
            let old = kept && !self.is(FilledWithOld);
            if of_disk && !self.here() && !old && free && hears {
                self.can("the lender is given it for its own", |state| {
                    (state.lends[to].memory, state.lends[to].own) = (Some(held), true);
                    (state.home.whose, state.home.filling) = (Whose::Of(to), None);
                });
            }
            self.can("it is not given to a lender now", |state| state.home.filling = None);
        }
        let only = (0..LENDERS).all(|with| home.both[with] == Both::Not) && home.both[DISK] != Both::Not;
        if let Some(held) = home.memory && of_disk && only && free && hears {
            self.can("a lender is given the disk's page as it is here", |state| {
                let there = &mut state.lends[to];
                (there.memory, there.own, there.both) = (Some(held), true, Both::Was(held));
                state.home.tends = Tends::FillHere(to, held);
            });
        }
    }

    /// A lender dies, the home finds out, and another one comes in its place.
    fn dies(&mut self, of: usize) {
        let State { at, home, losses, .. } = *self.from;
        let there = self.from.lends[of];
        if there.alive && losses < self.most.1 {
            self.can("THE LENDER DIES", |state| {
                state.losses += 1;
                // What it said last may still come, and what it had is gone.
                let there = &mut state.lends[of];
                *there = Lender { alive: false, answers: there.answers, said: there.said, ..NEW };
            });
        }
        if !there.known {
            self.can("a lender comes, with nothing", |state| state.lends[of] = NEW);
            return;
        }
        let noting = home.copied.is_some_and(|(from, _)| from == of);
        if there.alive || noting {
            return;
        }
        let owes = there.said.first().is_some() || there.answers.first().is_some() || home.coming == Some(of);
        if owes {
            self.can("nothing more comes from the dead lender", |state| {
                state.lends[of] = Lender { alive: false, over: true, ..NEW };
                state.home.coming = state.home.coming.filter(|from| *from != of);
            });
            return;
        }
        let waits = matches!(at, At::Stopping(_)) && self.is(NotGivenUp);
        if home.tends != Tends::Not || matches!(at, At::Still(_)) || waits || home.copied.is_some() {
            return;
        }
        let (stays, forgotten) = (self.is(NotSetBack), self.is(ForgottenWithIt));
        self.can("the home goes on without the dead lender", |state| {
            let home = &mut state.home;
            let both = std::mem::replace(&mut home.both[of], Both::Not);
            if home.whose == Whose::Of(of) {
                home.whose = Whose::Of(DISK);
                if home.both[DISK] == Both::Not && !forgotten {
                    home.both[DISK] = both;
                }
            }
            state.lends[of] = Lender { alive: false, known: false, ..NEW };
            let was_there =
                matches!(at, At::Going(at, ..) | At::There(at) | At::LeavingThere(at) | At::Back(at, ..) if at == of);
            if was_there {
                home.ahead = None;
                state.at = At::Home;
                if !stays {
                    state.now = state.left;
                }
            }
        });
    }
}

impl Home {
    fn keep(&mut self, held: Held) {
        self.disk = held;
        self.stale = false;
        if let Some((_, kept)) = &mut self.filling {
            *kept = true;
        }
    }
}

#[derive(Default)]
struct Fast(u64);

impl Hasher for Fast {
    fn finish(&self) -> u64 {
        self.0 ^ self.0 >> 32
    }

    fn write(&mut self, bytes: &[u8]) {
        bytes.iter().for_each(|byte| self.write_u64(u64::from(*byte)));
    }

    fn write_u8(&mut self, byte: u8) {
        self.write_u64(u64::from(byte));
    }

    fn write_usize(&mut self, word: usize) {
        self.write_u64(word as u64);
    }

    fn write_isize(&mut self, word: isize) {
        self.write_u64(word as u64);
    }

    fn write_u64(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

/// The states that were seen so far, each once, and by what they are where they lie among these.
struct Seen {
    states: Vec<State>,
    places: Vec<u32>,
}

const FREE: u32 = u32::MAX;

impl Seen {
    /// The number of `state`, and whether it is a new one.
    fn number(&mut self, state: State) -> (u32, bool) {
        if self.states.len() * 2 >= self.places.len() {
            self.places = vec![FREE; (self.places.len() * 2).max(1024)];
            for number in 0..self.states.len() {
                let place = self.place(&self.states[number]);
                self.places[place] = number as u32;
            }
        }
        let place = self.place(&state);
        if self.places[place] != FREE {
            return (self.places[place], false);
        }
        self.places[place] = self.states.len() as u32;
        self.states.push(state);
        (self.places[place], true)
    }

    /// Where `state` lies, or is to lie.
    fn place(&self, state: &State) -> usize {
        let mut hash = Fast::default();
        state.hash(&mut hash);
        let last = self.places.len() - 1;
        let mut place = hash.finish() as usize & last;
        while self.places[place] != FREE && self.states[self.places[place] as usize] != *state {
            place = (place + 1) & last;
        }
        place
    }
}

struct Walk {
    states: usize,
    steps: usize,
    /// What went wrong, and how it came to that.
    wrong: Option<(Wrong, Vec<&'static str>)>,
}

fn walk(mistake: Option<Mistake>, lenders: usize, most: (u8, u8)) -> Walk {
    let start = |whose, home, there: Option<Held>| {
        let mut lends = [Lender { alive: false, known: false, ..NEW }; LENDERS];
        lends[..lenders].fill(NEW);
        (lends[0].memory, lends[0].own) = (there, there.is_some());
        State {
            at: At::Home,
            now: 0,
            left: 0,
            writes: 0,
            losses: 0,
            home: Home {
                memory: home,
                whose,
                both: [Both::Not; LENDERS + 1],
                coming: None,
                copied: None,
                shut: false,
                device: false,
                stale: false,
                disk: 0,
                ahead: None,
                tends: Tends::Not,
                filling: None,
            },
            lends,
        }
    };
    let mut seen = Seen { states: Vec::new(), places: Vec::new() };
    // From where each came first, and how.
    let mut came: Vec<(u32, &'static str)> = Vec::new();
    for first in [start(Whose::Home, Some(0), None), start(Whose::Of(0), None, Some(0))] {
        seen.number(first);
        came.push((u32::MAX, "the page is the home's, or the lender's"));
    }
    let way = |came: &[(u32, &'static str)], mut at: u32| {
        let mut way = Vec::new();
        while at != u32::MAX {
            way.push(came[at as usize].1);
            at = came[at as usize].0;
        }
        way.reverse();
        way
    };
    let (mut at, mut steps) = (0, 0);
    // Which states follow on which, to go back along afterwards.
    let mut follows: Vec<(u32, u32)> = Vec::new();
    while at < seen.states.len() {
        let from = seen.states[at];
        let mut next = Next { from: &from, mistake, lenders, most, next: Vec::new() };
        if let Err(wrong) = next.all() {
            let wrong = Some((wrong, way(&came, at as u32)));
            return Walk { states: seen.states.len(), steps, wrong };
        }
        steps += next.next.len();
        for (state, what) in next.next {
            let (number, new) = seen.number(state);
            if new {
                came.push((at as u32, what));
            }
            follows.push((number, at as u32));
        }
        at += 1;
    }
    Walk { states: seen.states.len(), steps, wrong: stuck(&seen.states, &mut follows).map(|at| {
        ("from here on the machine never reads the page again", way(&came, at))
    }) }
}

/// A state from which no way leads to one in which the machine runs and has the page, if there is one.
fn stuck(states: &[State], follows: &mut [(u32, u32)]) -> Option<u32> {
    follows.sort_unstable();
    let mut good = vec![false; states.len()];
    let has = |state: &State| match state.at {
        At::Home => state.home.memory.is_some(),
        _ => false,
    };
    let mut next: Vec<u32> = (0..states.len() as u32).filter(|at| has(&states[*at as usize])).collect();
    next.iter().for_each(|at| good[*at as usize] = true);
    while let Some(at) = next.pop() {
        let first = follows.partition_point(|(to, _)| *to < at);
        for (_, from) in follows[first..].iter().take_while(|(to, _)| *to == at) {
            if !std::mem::replace(&mut good[*from as usize], true) {
                next.push(*from);
            }
        }
    }
    good.iter().position(|good| !good).map(|at| at as u32)
}

fn main() {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let asked = |what: &str, usual: u8| {
        let at = words.iter().position(|word| word == what);
        at.and_then(|at| words.get(at + 1)?.parse().ok()).unwrap_or(usual)
    };
    let lenders = usize::from(asked("--lenders", 1)).clamp(1, LENDERS);
    let most = (asked("--writes", 3), asked("--losses", 2));
    println!("A page of a machine on {} servers: at most {} writes, and {} times a lender dies.\n", lenders + 1, most.0, most.1);
    let right = walk(None, lenders, most);
    println!("  every order of what can happen: {} states, {} steps", right.states, right.steps);
    if let Some((wrong, way)) = right.wrong {
        println!("  WRONG: {wrong}");
        way.iter().for_each(|step| println!("    {step}"));
        std::process::exit(1);
    }
    println!("  the machine always reads what it wrote last, and never gets stuck\n");
    let mut missed = 0;
    for (mistake, what) in MISTAKES {
        // One that is about a third server needs one.
        let lenders = if mistake == OtherSealIgnored { 2 } else { lenders };
        let found = walk(Some(mistake), lenders, most);
        match found.wrong {
            Some((wrong, way)) => {
                println!("  mistake: {what}\n    found after {} states: {wrong}", found.states);
                if words.iter().any(|word| word == "--ways") {
                    way.iter().for_each(|step| println!("      {step}"));
                }
            }
            None => {
                missed += 1;
                println!("  mistake: {what}\n    NOT FOUND in {} states", found.states);
            }
        }
    }
    println!("\n  {} of {} mistakes found", MISTAKES.len() - missed, MISTAKES.len());
    std::process::exit(i32::from(missed > 0));
}
