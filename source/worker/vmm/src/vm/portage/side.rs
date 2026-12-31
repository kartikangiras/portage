//! One server's part of a machine that lives on several: its processors, which are here or away, and the pages they need.
//!
//! The machine's home has a line to each server that lends, and each of those has one to the home. What goes wrong on a line
//! is no worse than the server at its other end being gone. For one that lends that is the end of the machine there. The home
//! goes on without it, if it keeps what the others have ([`super::keeper`]): when the processors were there, they go on from
//! where they left the home, as if they had never been away. Nobody else saw them there, for the machine's devices stood
//! still until they came back.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::Context;
use kvm_ioctls::VmFd;
use tokio::sync::mpsc::UnboundedSender;

use super::carried::{Carrier, Time};
use super::hunger::{Hunger, Verdict};
use super::keeper::{Contents, Keeper, PIECE, Piece};
use super::link::{self, Asked, Came, In, Link, Out, now};
use super::lock;
use super::pages::{
    AT_ONCE, BACK_AT_ONCE, Changes, Choice, DISK, Fault, HOME, Hand, Heard, MOST, PAGE, Pages,
    Place, Run,
};
use crate::vm::Ending;
use crate::vm::vcpu::{Paused, Processors, Threads};

/// What comes in for the machine waits until its processors have been away this many crossings.
const CALLED_AFTER: f64 = 1.0;
/// How long a crossing is taken to be before any was timed, in seconds.
const FIRST_COST: f64 = 0.005;
/// How long a processor on its way out may wait for a page before it is brought after all.
const STUCK: f64 = 0.005;
/// How many of the disk's pages a server that lends is given at once.
const FILLS: usize = 128;
/// So many pages in a row were brought for somebody who goes through memory: it is not worth keeping them.
const THROUGH: u32 = 16;
/// How long it takes to bring one page of many before any were timed, in seconds; and how many are brought at once for
/// somebody that works on a stretch of memory in any order.
const EACH: f64 = 8e-6;
const SOME: u32 = 16;
/// How long pages that were needed wait for others, to be seen to together.
const GATHERS: Duration = Duration::from_millis(10);
/// How many pages wait at most for a server that had better have them and has no room.
const WAIT: usize = 64 << 10;
/// Guests go back while the processors run once there are so many times as many as are kept.
const MANY: f64 = 1.25;
/// Of a page's server and the home's disk the slower one is asked too, after so many asks for each time that it is slower.
const TRIES: f64 = 64.0;
/// How many runs of pages are known that were brought here for the processors: they are asked for again as soon as the
/// processors come the next time, all at once, and not one after another as each is missed.
const AHEAD: usize = 512;

/// What the machine asked of a device while its processors were away from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Touch {
    pub ports: bool,
    pub address: u64,
    pub data: Vec<u8>,
}

/// Why the processors leave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// They need this page, and more beside it.
    Page(u32),
    /// The machine asked something of a device.
    Device,
    /// Something came in for the machine.
    Called,
    /// More of that place's memory is here than there is room for: it goes back as they leave.
    Full(Place),
    /// They were on a server that lends for long enough, or wrote enough there: what they did is not to be lost with it.
    Due,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Where {
    /// The processors run here, and so may what serves the machine here.
    Here,
    /// They are being stopped.
    Leaving,
    /// They are on that server: nothing here touches the machine's memory.
    There(Place),
    /// They stand still here, or soon do, and go on here: they are being set here, which touches the machine's memory too,
    /// or some of the pages here go back.
    Still,
    Ended,
}

pub struct State {
    pub place: Where,
    pub since: f64,
    asked: Option<Why>,
    /// How many want the processors to stay.
    held: u32,
    /// How long a crossing takes, as the last ones did.
    cost: f64,
    /// The page the processors last left for, and the server that they last came from.
    went_for: Option<u32>,
    from: Option<Place>,
    /// How often the processors came here, and the last of those stays they were called from.
    came: u64,
    called: u64,
    /// Whether a device was stopped, as the processors left it, before it did all they had asked of it.
    pub undone: bool,
}

impl State {
    pub fn new(place: Where) -> Self {
        Self {
            place,
            since: now(),
            asked: None,
            held: 0,
            cost: FIRST_COST,
            went_for: None,
            from: None,
            came: 0,
            called: 0,
            undone: false,
        }
    }
}

#[derive(Default)]
pub struct Counts {
    pub left: AtomicU64,
    pub came: AtomicU64,
    pub brought: AtomicU64,
    pub given: AtomicU64,
    pub sent: AtomicU64,
    pub called: AtomicU64,
    pub touched: AtomicU64,
    pub crossing_us: AtomicU64,
    /// Bytes of the machine's memory that went with its processors or were brought to them, either way.
    pub moved: AtomicU64,
    /// How many servers were lost, how often the processors went back to where they had left for one of them, and how
    /// many pages of the disk's a server has again.
    pub lost: AtomicU64,
    pub back: AtomicU64,
    pub filled: AtomicU64,
    /// How many pages came home for good, and how many went to a server that lends because it needed them again and again.
    pub home: AtomicU64,
    pub settled: AtomicU64,
    /// How many came from the disk, though the server that has them is there.
    pub read: AtomicU64,
    /// How many were asked for as the processors came, before they were missed.
    pub ahead: AtomicU64,
    /// How long the processors were here, all their stays that are over.
    pub stayed_us: AtomicU64,
}

/// Which of [`Side::took`] `run` counts for.
fn size(run: Run) -> usize {
    run.count().max(1).next_power_of_two().trailing_zeros() as usize
}

/// Whether `run` is brought for somebody who goes through memory.
fn through(run: Run) -> bool {
    run.step == 1 && run.length() >= THROUGH
}

fn count(counter: &AtomicU64, more: u64) {
    counter.fetch_add(more, Ordering::Relaxed);
}

/// What of the machine is on one server beside its memory and its processors.
pub trait Beside: Send + Sync {
    /// Stops what serves the machine here, once its processors stand still; whether it left something undone that they
    /// had asked of it.
    fn still(&self) -> anyhow::Result<bool>;
    /// What the machine asked here that is for its home.
    fn touches(&self) -> Vec<Touch>;
    /// The pages that the processors wrote into here since they came, on a server whose pages its home keeps too.
    fn wrote(&self, pages: &Pages) -> anyhow::Result<Vec<u32>>;
    /// Nothing is written that was not heard of, from here on.
    fn heard(&self) -> anyhow::Result<()>;
    /// What was done here for the processors since they left did not happen.
    fn undo(&self) -> anyhow::Result<()>;
    /// Lets what serves the machine here go on, its processors here but not running yet, and does what they asked of
    /// it; `go` sets them going, at once when they asked nothing.
    fn again(&self, touches: Vec<Touch>, go: &dyn Fn());
}

/// How long it takes until pages are here from the server that has them, and from this one's disk, in seconds; and how
/// often the quicker one of the two is asked until the other is again.
#[derive(Clone, Copy, Default)]
pub struct Took {
    server: f64,
    disk: f64,
    asks: f64,
}

impl Took {
    /// Whether the disk is asked now, for which so many `others` wait then.
    fn disk(&mut self, others: usize) -> bool {
        if self.server == 0.0 || self.disk == 0.0 {
            return self.server > 0.0;
        }
        let sooner = self.disk * (1 + others) as f64 <= self.server;
        self.asks -= 1.0;
        if self.asks > 0.0 {
            return sooner;
        }
        let (more, less) = (self.server.max(self.disk), self.server.min(self.disk));
        self.asks = TRIES * more / less;
        !sooner
    }

    /// It took so many `seconds`. One time that took very long says little.
    fn learn(was: &mut f64, seconds: f64) {
        *was = match *was {
            0.0 => seconds,
            _ => *was + (seconds.min(*was * 4.0) - *was) / 8.0,
        };
    }
}

/// Pages that another server was asked for.
#[derive(Clone, Copy)]
struct Asking {
    run: Run,
    /// When, and the thread of the processor that waits for the first of them, if one does.
    began: f64,
    thread: Option<i32>,
}

/// What the other server of a line still owes this one: an answer to everything that it was asked, one after another.
#[derive(Default)]
struct Owed {
    /// None for pages that it was given.
    answers: VecDeque<Option<Asking>>,
    /// How many answers came so far, and whether there will be no more.
    came: u64,
    over: bool,
}

/// What this server has of another one.
pub struct Line {
    pub with: Place,
    pub link: Link,
    /// Where what [`Link::ask`] asks is answered.
    answers: TcpStream,
    owed: Mutex<Owed>,
    came: Condvar,
    carrier: Carrier,
    /// The lending server's clock less the home's, in seconds, as the bits of an f64: at home as the clocks were last
    /// compared, and there as the processors brought it along.
    pub ahead: AtomicU64,
    /// How often the processors went there.
    went: AtomicU64,
    /// What their stay here after they last came from there says of the way here.
    verdict: Mutex<Option<Verdict>>,
    cut: Box<dyn Fn() + Send + Sync>,
    gone: AtomicBool,
}

impl Line {
    pub fn new(with: Place, link: Link, carrier: Carrier, ahead: f64) -> anyhow::Result<Arc<Self>> {
        link.settle()?;
        let answers = lock(&link.ask).try_clone()?;
        Ok(Arc::new(Self {
            with,
            answers,
            owed: Mutex::default(),
            came: Condvar::new(),
            cut: Box::new(link.cutter()?),
            link,
            carrier,
            ahead: AtomicU64::new(ahead.to_bits()),
            went: AtomicU64::new(0),
            verdict: Mutex::default(),
            gone: AtomicBool::new(false),
        }))
    }

    pub fn ahead(&self) -> f64 {
        f64::from_bits(self.ahead.load(Ordering::Relaxed))
    }

    /// Ends every wait on the other server.
    pub fn cut(&self) {
        (self.cut)();
    }

    /// The other server is not what it should be: `error` says how that shows.
    pub fn lost(self: &Arc<Self>, error: impl Into<anyhow::Error>) -> Trouble {
        Trouble::Lost(self.clone(), error.into())
    }

    /// Asks the other server for something, as `say` does: which of its answers will be the one to that.
    fn asks(
        self: &Arc<Self>,
        asking: Option<Asking>,
        say: impl FnOnce(&TcpStream) -> std::io::Result<()>,
    ) -> Result<u64, Trouble> {
        let with = lock(&self.link.ask);
        let answer = {
            let mut owed = lock(&self.owed);
            if owed.over {
                return Err(self.lost(anyhow::anyhow!("the other server answers no more")));
            }
            owed.answers.push_back(asking);
            owed.came + owed.answers.len() as u64
        };
        say(&with)
            .context("the other server cannot be asked")
            .map_err(|error| self.lost(error))?;
        Ok(answer)
    }

    /// Waits as long as `waits` says so of what the other server owes; false when it answers no more.
    fn until(&self, waits: impl Fn(&Owed) -> bool) -> bool {
        let owed = lock(&self.owed);
        let waits = |owed: &mut Owed| !owed.over && waits(owed);
        let owed = self.came.wait_while(owed, waits);
        !owed.unwrap_or_else(PoisonError::into_inner).over
    }

    /// Waits for the `answer`th answer.
    fn answered(self: &Arc<Self>, answer: u64) -> Result<(), Trouble> {
        match self.until(|owed| owed.came < answer) {
            true => Ok(()),
            false => Err(self.lost(anyhow::anyhow!("the other server answers no more"))),
        }
    }
}

/// What keeps this server from going on as it did.
pub enum Trouble {
    /// The server at the other end of a line is gone, or as good as that.
    Lost(Arc<Line>, anyhow::Error),
    /// The machine cannot go on here.
    Dead(anyhow::Error),
}

impl From<anyhow::Error> for Trouble {
    fn from(error: anyhow::Error) -> Self {
        Self::Dead(error)
    }
}

impl From<std::io::Error> for Trouble {
    fn from(error: std::io::Error) -> Self {
        Self::Dead(error.into())
    }
}

/// What the machine's processors needed at its home just now of other places', not for the first time, and how long ago
/// before; what each server that lends had better have of the home's, for it asked for it again and again; and whether there
/// is more of other places' here than is kept.
#[derive(Default)]
pub struct Needed {
    pages: Vec<(Place, Run, Duration)>,
    wished: Vec<(Place, Vec<u32>)>,
    many: bool,
}

/// What the processors needed here of other servers, the oldest first: they tend to need it each time that they are here.
#[derive(Default)]
pub struct Ahead {
    runs: VecDeque<Run>,
    known: HashSet<u32>,
    /// The processors came since it was last asked for.
    came: bool,
}

/// One server's part of the machine.
pub struct Side {
    pub me: Place,
    pub pages: Arc<Pages>,
    pub vm: Arc<VmFd>,
    pub processors: Arc<Processors>,
    pub threads: Arc<Threads>,
    /// The servers there are now: to one that lends, the machine's home alone.
    pub lines: Mutex<Vec<Arc<Line>>>,
    /// What the others have, on the home's disk.
    pub keeper: Option<Keeper>,
    /// The machine's time as its processors last left its home.
    pub left_at: Mutex<Option<Time>>,
    pub beside: Box<dyn Beside>,
    pub state: Mutex<State>,
    pub changed: Condvar,
    /// Held while the machine's memory changes hands: from when the processors that leave stand still until what goes with
    /// them is gone from here, while they arrive, and while pages change places or a server is given up.
    pub crossing: Mutex<()>,
    /// Held while a page is seen to: none is taken or brought once the processors are away.
    pub serving: Mutex<()>,
    pub hunger: Mutex<Hunger>,
    /// How soon runs of pages come: of one, of two, of up to four and so on.
    pub took: Mutex<[Took; 8]>,
    /// At home, what of other places' its processors need there.
    pub needed: Mutex<Needed>,
    pub needs: Condvar,
    /// What is asked for as soon as the processors come.
    pub ahead: Mutex<Ahead>,
    pub aheads: Condvar,
    pub counts: Counts,
    pub endings: UnboundedSender<Ending>,
    /// Where each crossing is written down, when that is asked for.
    pub trace: Option<Mutex<std::fs::File>>,
    /// What runs for the machine here until it ends.
    pub running: Mutex<Vec<JoinHandle<()>>>,
}

/// The file `VIRTAX_PORTAGE_TRACE` names, for what each crossing was for and what it took.
pub fn trace() -> Option<Mutex<std::fs::File>> {
    let path = std::env::var_os("VIRTAX_PORTAGE_TRACE")?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path);
    file.ok().map(Mutex::new)
}

impl Side {
    pub fn wait<'a>(&self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        let state = self.changed.wait(state);
        state.unwrap_or_else(PoisonError::into_inner)
    }

    fn wait_for<'a>(&self, state: MutexGuard<'a, State>, seconds: f64) -> MutexGuard<'a, State> {
        let patience = Duration::from_secs_f64(seconds);
        let state = self.changed.wait_timeout(state, patience);
        state.unwrap_or_else(PoisonError::into_inner).0
    }

    pub fn ended(&self) -> bool {
        lock(&self.state).place == Where::Ended
    }

    /// Waits so many seconds; whether the machine still lives then.
    pub fn lives(&self, seconds: f64) -> bool {
        let state = lock(&self.state);
        let patience = Duration::from_secs_f64(seconds);
        let lives = |state: &mut State| state.place != Where::Ended;
        let state = self.changed.wait_timeout_while(state, patience, lives);
        state.unwrap_or_else(PoisonError::into_inner).0.place != Where::Ended
    }

    pub fn line(&self, with: Place) -> Option<Arc<Line>> {
        let lines = lock(&self.lines);
        lines.iter().find(|line| line.with == with).cloned()
    }

    fn name(&self) -> &'static str {
        if self.me == HOME { "Home" } else { "Away" }
    }

    fn note(&self, line: &std::fmt::Arguments<'_>) {
        if let Some(trace) = &self.trace {
            // In one piece: this program may be killed at any moment, and the next one goes on in the same file.
            let line = format!("{line}\n");
            let _ = lock(trace).write_all(line.as_bytes());
        }
    }

    /// The machine cannot go on: said once, unless it was ending anyway.
    pub fn fail(&self, error: &anyhow::Error) {
        let was = {
            let mut state = lock(&self.state);
            std::mem::replace(&mut state.place, Where::Ended)
        };
        self.is_over();
        if was != Where::Ended {
            tracing::error!(
                error = format!("{error:#}"),
                "a machine on several servers cannot go on"
            );
            let _ = self.endings.send(Ending::Crash(format!(
                "the machine lives on several servers, and cannot go on: {error:#}"
            )));
        }
    }

    pub fn ask_to_go(&self, why: Why) {
        let mut state = lock(&self.state);
        if state.place == Where::Here && (state.asked.is_none() || why == Why::Device) {
            state.asked = Some(why);
            self.changed.notify_all();
        }
    }

    /// Goes on in spite of `trouble`, if that can be.
    pub fn bear(&self, trouble: Trouble) -> anyhow::Result<()> {
        match trouble {
            Trouble::Lost(line, error) => self.lose(&line, &error),
            Trouble::Dead(error) => Err(error),
        }
    }

    /// Goes on without the server of `line`: what it had is on this server's disk. Back once that is so.
    pub fn lose(&self, line: &Arc<Line>, error: &anyhow::Error) -> anyhow::Result<()> {
        // Whoever waits for that server waits no longer, and makes room for this. Nothing of its is put here any more.
        line.cut();
        line.until(|_| true);
        let began = now();
        let crossing = lock(&self.crossing);
        let serving = lock(&self.serving);
        if line.gone.swap(true, Ordering::SeqCst) || self.ended() {
            return Ok(());
        }
        match self.keeper.as_ref().map(Keeper::broken) {
            Some(None) => {}
            Some(Some(broken)) => anyhow::bail!(
                "a server that lends is gone ({error:#}), and this one's disk failed before ({broken})"
            ),
            None => anyhow::bail!("the other server is gone: {error:#}"),
        }
        self.pages.lost(line.with)?;
        lock(&self.lines).retain(|one| !Arc::ptr_eq(one, line));
        drop(serving);
        count(&self.counts.lost, 1);
        let there = lock(&self.state).place == Where::There(line.with);
        match there {
            true => self.back(crossing)?,
            false => drop(crossing),
        }
        tracing::warn!(
            server = line.with,
            error = format!("{error:#}"),
            there,
            took_ms = (now() - began) * 1e3,
            "a server that lent to a machine is gone: the machine goes on without it"
        );
        self.note(&format_args!(
            "{began:.4} lost {} there={there} took_ms={:.1}",
            line.with,
            (now() - began) * 1e3
        ));
        Ok(())
    }

    /// Has the processors go on here from where they left for a server that is lost. Their state is what it was then,
    /// and so is the memory here: nothing touched either.
    fn back(&self, crossing: MutexGuard<'_, ()>) -> anyhow::Result<()> {
        self.beside.undo()?;
        lock(&self.left_at).take();
        let cost = {
            let mut state = lock(&self.state);
            if state.place == Where::Ended {
                return Ok(());
            }
            state.place = Where::Here;
            state.since = now();
            (state.asked, state.went_for, state.from) = (None, None, None);
            state.cost
        };
        let processors = self.processors.vcpus().len();
        lock(&self.hunger).come(now(), processors, cost);
        count(&self.counts.back, 1);
        self.hold(true);
        drop(crossing);
        self.goes_on(Vec::new());
        Ok(())
    }

    /// Has the devices go on, now that the processors are `Here`, and these once `touches` are done, which they asked of the
    /// devices from where they were. The processors are held here until that is done, and nobody has the crossing's lock
    /// meanwhile: a device may need a page of a server that is gone, and that one cannot be given up as long as anybody has it.
    fn goes_on(&self, touches: Vec<Touch>) {
        self.beside.again(touches, &|| self.processors.resume());
        self.hold(false);
    }

    /// Something here waits for a page, and so many `others` for theirs.
    pub fn serve(
        &self,
        fault: Fault,
        others: usize,
        stuck: &mut VecDeque<(Fault, f64)>,
    ) -> Result<(), Trouble> {
        if fault.sealed {
            self.pages.unseal(fault.page);
            return Ok(());
        }
        let _serving = lock(&self.serving);
        let processor = self.threads.has(fault.thread);
        let (may_go, cost) = {
            let state = lock(&self.state);
            let may_go = match state.place {
                Where::Here if processor && state.asked.is_some() => {
                    stuck.push_back((fault, now()));
                    return Ok(());
                }
                Where::Here => state.held == 0 && processor,
                Where::Leaving if processor => {
                    stuck.push_back((fault, now()));
                    return Ok(());
                }
                Where::Leaving | Where::Still => false,
                // A processor that waited was called out of its wait as it left, and asks again when it is back.
                Where::There(_) | Where::Ended => return Ok(()),
            };
            (may_go, state.cost)
        };
        match self.pages.choose(fault.page, fault.thread, processor) {
            Choice::Mine => self.pages.make(fault.page)?,
            Choice::Wake => self.pages.wake(fault.page, 1),
            Choice::Coming if processor => {
                lock(&self.hunger).waits_too(fault.thread, fault.page, now());
            }
            Choice::Coming => {}
            Choice::Take => self.pages.take(fault.page, self.me)?,
            Choice::Bring {
                from,
                run,
                new,
                much,
            } => {
                let began = now();
                let goes = may_go && !new && from != DISK && {
                    let processors = self.processors.vcpus().len();
                    let (each, full) = (self.each(), self.pages.full() == Some(from));
                    let mut hunger = lock(&self.hunger);
                    hunger.asks(fault.thread, from, much);
                    hunger.go(
                        began,
                        self.me,
                        (from, fault.page),
                        processors,
                        cost,
                        each,
                        full,
                    )
                };
                if goes {
                    stuck.push_back((fault, began));
                    self.ask_to_go(Why::Page(fault.page));
                    return Ok(());
                }
                let thread = processor.then_some(fault.thread);
                self.bring(from, run, new, thread, others)?;
                if processor && !new && from != DISK {
                    self.missed(run);
                }
                self.is_full();
            }
        }
        Ok(())
    }

    /// The processors had to wait here for the pages of `run`.
    fn missed(&self, run: Run) {
        let mut ahead = lock(&self.ahead);
        if !ahead.known.insert(run.first) {
            return;
        }
        ahead.runs.push_back(run);
        if ahead.runs.len() > AHEAD
            && let Some(old) = ahead.runs.pop_front()
        {
            ahead.known.remove(&old.first);
        }
    }

    /// Asks for what the processors needed here the times before, each time that they have come, until the machine ends:
    /// what they do here they mostly do each time, and a page that is asked for when it is missed costs a wait each.
    pub fn goes_ahead(&self) -> anyhow::Result<()> {
        if std::env::var_os("VIRTAX_PORTAGE_NOT_AHEAD").is_some() {
            return Ok(());
        }
        loop {
            let runs: Vec<Run> = {
                let ahead = lock(&self.ahead);
                let waits = |ahead: &mut Ahead| !ahead.came && !self.ended();
                let ahead = self.aheads.wait_while(ahead, waits);
                let mut ahead = ahead.unwrap_or_else(PoisonError::into_inner);
                ahead.came = false;
                ahead.runs.iter().copied().collect()
            };
            if self.ended() {
                return Ok(());
            }
            for run in runs {
                match self.asks_ahead(run) {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(trouble) => self.bear(trouble)?,
                }
            }
        }
    }

    /// Asks for those pages of `run` that are another server's, as a page that is missed is; false when the processors
    /// are not here any more.
    fn asks_ahead(&self, run: Run) -> Result<bool, Trouble> {
        let _serving = lock(&self.serving);
        if lock(&self.state).place != Where::Here {
            return Ok(false);
        }
        for (from, run) in self.pages.away(run) {
            count(&self.counts.ahead, u64::from(run.count()));
            self.bring(from, run, false, None, 0)?;
        }
        Ok(true)
    }

    /// How long it takes to bring a page: one of as many as are brought at once, and one of some.
    fn each(&self) -> [f64; 2] {
        let took = lock(&self.took);
        [(MOST, EACH), (SOME, 4.0 * EACH)].map(|(pages, each)| {
            let took = took[size(Run::new(0, pages, 1))].server;
            if took > 0.0 {
                took / f64::from(pages)
            } else {
                each
            }
        })
    }

    /// Has the processors take what is too much here back to where it belongs. Devices bring what they write into
    /// without a processor that waits for it, and so does memory that was nobody's yet.
    fn is_full(&self) {
        if let Some(place) = self.pages.full() {
            self.ask_to_go(Why::Full(place));
        } else if self.me == HOME && self.pages.fuller(MANY).is_some() {
            lock(&self.needed).many = true;
            self.needs.notify_one();
        }
    }

    /// Brings what a processor on its way out still waits for: it waits in a way that no signal ends.
    pub fn unstick(&self, stuck: &mut VecDeque<(Fault, f64)>) -> Result<(), Trouble> {
        while let Some((fault, since)) = stuck.front().copied() {
            let _serving = lock(&self.serving);
            let (place, cost) = {
                let state = lock(&self.state);
                (state.place, state.cost)
            };
            if matches!(place, Where::There(_) | Where::Ended) {
                stuck.clear();
                return Ok(());
            }
            if now() - since < STUCK.max(cost / 2.0) {
                return Ok(());
            }
            match self.pages.choose(fault.page, fault.thread, false) {
                Choice::Mine => self.pages.make(fault.page)?,
                Choice::Wake => self.pages.wake(fault.page, 1),
                Choice::Coming => {}
                Choice::Take => self.pages.take(fault.page, self.me)?,
                Choice::Bring { from, run, new, .. } => {
                    self.bring(from, run, new, Some(fault.thread), 0)?;
                }
            }
            // Asked for again if the server that has it was lost just now.
            stuck.pop_front();
        }
        Ok(())
    }

    /// Has the pages of `run`, which are `from`'s, here too, for the processor of `thread`, for a device or for another
    /// server; `new` when their chunk belonged to nobody. The disk's are here once this is back, and so are another server's
    /// that the disk has sooner. Else they come as that server gives them, while others are asked for: this is the answer
    /// that they will come with. So many `others` wait here until this is back.
    fn bring(
        &self,
        from: Place,
        run: Run,
        new: bool,
        thread: Option<i32>,
        others: usize,
    ) -> Result<Option<(Arc<Line>, u64)>, Trouble> {
        let began = now();
        let asking = Asking { run, began, thread };
        if from == DISK {
            let keeper = self.keeper.as_ref().context("nothing is kept here")?;
            let contents = keeper.read(run)?;
            if new {
                self.pages.leave_to(run.first, DISK, self.me);
            }
            self.put(from, asking, &contents)?;
            return Ok(None);
        }
        let line = self
            .line(from)
            .context("the server of a page is not there")?;
        self.pages.asked(from, run, new);
        if !new && let Some(contents) = self.reads(run, others) {
            // That server has to know of it before the processors come there.
            let told = line.asks(None, |with| link::took(with, run));
            told.inspect_err(|_| self.pages.missed(run))?;
            self.put(from, asking, &contents)?;
            count(&self.counts.read, u64::from(run.count()));
            let ended = now();
            Took::learn(&mut lock(&self.took)[size(run)].disk, ended - began);
            if let Some(thread) = thread {
                lock(&self.hunger).came(run, thread, began, ended);
            }
            return Ok(None);
        }
        let answer = line.asks(Some(asking), |with| link::ask_for(with, run, new));
        // One that is on its way when a server goes away is told off as what comes from there ends.
        let answer = answer.inspect_err(|_| self.pages.missed(run))?;
        Ok(Some((line, answer)))
    }

    /// The pages of `run`, another server's, from this one's disk, if they are here sooner so: as long as the processors are
    /// not there, it has the same. So many `others` wait for it.
    fn reads(&self, run: Run, others: usize) -> Option<Contents> {
        let keeper = self.keeper.as_ref()?;
        let in_a_row = run.step == 1 && run.count() == run.length();
        if !in_a_row || !lock(&self.took)[size(run)].disk(others) {
            return None;
        }
        let contents = keeper.read(run);
        if contents.is_err() {
            // That server is there, and has them: the disk is not asked again soon.
            Took::learn(&mut lock(&self.took)[size(run)].disk, 1.0);
        }
        contents.ok()
    }

    /// Brings what another server waits for and `which` tells, a run and its place, whose chunk may be nobody's: back once
    /// there is no more of it. When a third server is lost over that, `which` tells anew.
    fn brings(&self, which: impl Fn() -> Option<(Place, Run, bool)>) -> anyhow::Result<()> {
        loop {
            let asked = {
                let _serving = lock(&self.serving);
                let Some((from, run, new)) = which() else {
                    return Ok(());
                };
                self.bring(from, run, new, None, 0)
            };
            let brought = asked.and_then(|asked| match asked {
                Some((line, answer)) => line.answered(answer),
                None => Ok(()),
            });
            if let Err(trouble) = brought {
                self.bear(trouble)?;
            }
        }
    }

    fn put(&self, from: Place, asking: Asking, contents: &[u8]) -> anyhow::Result<()> {
        let Asking { run, began, thread } = asking;
        let processor = thread.is_some();
        self.pages
            .put(from, run, contents, processor)
            .with_context(|| format!("cannot put the pages {run:?} here"))?;
        self.note(&format_args!(
            "{began:.4} bring {} from={from} page={:x} count={} step={} processor={processor} ms={:.2}",
            self.name(),
            run.first,
            run.count(),
            run.step,
            (now() - began) * 1e3
        ));
        count(&self.counts.brought, u64::from(run.count()));
        if self.me == HOME && processor {
            if through(run) {
                self.pages.gone_through(run);
            } else if let Some(ago) = self.pages.needed(run) {
                lock(&self.needed).pages.push((from, run, ago));
                self.needs.notify_one();
            }
        }
        Ok(())
    }

    /// Keeps at the machine's home what its processors use there, until the machine ends.
    pub fn tends(&self) -> anyhow::Result<()> {
        if !self.pages.exchanges() || std::env::var_os("VIRTAX_PORTAGE_STAYS").is_some() {
            return Ok(());
        }
        let mut hand = match Hand::new(&self.pages) {
            Ok(hand) => hand,
            Err(error) => {
                tracing::warn!(%error, "this host does not say what a machine uses: it stays where it is");
                return Ok(());
            }
        };
        // What servers that lend had better have, and have no room for.
        let mut waits: HashMap<Place, Vec<u32>> = HashMap::new();
        while let Some(needed) = self.needed() {
            let Needed {
                mut pages,
                wished,
                many,
            } = needed;
            for (place, pages) in wished {
                for some in pages.chunks(AT_ONCE) {
                    if let Err(trouble) = self.settles(place, some, &mut waits) {
                        self.bear(trouble)?;
                    }
                }
            }
            pages.retain(|(.., ago)| hand.better(*ago));
            pages.sort_unstable_by_key(|(of, ..)| *of);
            for its in pages.chunk_by(|one, next| one.0 == next.0) {
                let pages = its.iter().flat_map(|(_, run, _)| run.pages());
                for some in pages.collect::<Vec<_>>().chunks(AT_ONCE) {
                    if let Err(trouble) = self.exchange(its[0].0, some, &mut hand, &mut waits) {
                        self.bear(trouble)?;
                    }
                }
            }
            while many && let Some(place) = self.pages.fuller(1.0) {
                match self.returns(place) {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(trouble) => self.bear(trouble)?,
                }
            }
        }
        Ok(())
    }

    /// Waits for pages that were needed, some at once if they come soon after each other, or for too many that are here;
    /// none once the machine ended.
    fn needed(&self) -> Option<Needed> {
        let few = |needed: &mut Needed| {
            needed.pages.len() < AT_ONCE && needed.wished.is_empty() && !self.ended()
        };
        let none = |needed: &mut Needed| {
            let nothing = needed.pages.is_empty() && needed.wished.is_empty() && !needed.many;
            nothing && !self.ended()
        };
        let needed = self.needs.wait_while(lock(&self.needed), none);
        let needed = needed.unwrap_or_else(PoisonError::into_inner);
        let needed = self.needs.wait_timeout_while(needed, GATHERS, few);
        let mut needed = needed.unwrap_or_else(PoisonError::into_inner).0;
        let needed = std::mem::take(&mut *needed);
        (!self.ended()).then_some(needed)
    }

    /// The line to the server `place`, or none for the disk, when what lies there and here may change places now: the
    /// processors are here, and nothing wants them to stand still. The crossing's lock is held.
    fn may_move(&self, place: Place) -> Option<Option<Arc<Line>>> {
        let here = {
            let state = lock(&self.state);
            state.place == Where::Here && state.held == 0
        };
        let line = self.line(place);
        (here && (line.is_some() || place == DISK)).then_some(line)
    }

    /// Has `pages`, `place`'s that are here, be the home's own, and gives `place` as many for them where the home has no room
    /// left: those that it `waits` for, and else some that nothing used for long.
    fn exchange(
        &self,
        place: Place,
        pages: &[u32],
        hand: &mut Hand,
        waits: &mut HashMap<Place, Vec<u32>>,
    ) -> Result<(), Trouble> {
        let wants = pages.len().saturating_sub(self.pages.spare(HOME));
        let mut goes = Vec::new();
        while goes.len() < wants
            && let Some(some) = waits.get_mut(&place).filter(|some| !some.is_empty())
        {
            let next = some.len().saturating_sub(wants - goes.len());
            goes.extend(self.pages.wished(&some.split_off(next)));
        }
        goes.extend(hand.finds(&self.pages, wants - goes.len())?);
        if let Some(keeper) = &self.keeper {
            keeper.catches_up();
        }
        let _crossing = lock(&self.crossing);
        let Some(line) = self.may_move(place) else {
            return Ok(());
        };
        let mut comes = self.pages.guests(place, pages);
        goes.truncate(comes.len().saturating_sub(self.pages.spare(HOME)));
        goes.sort_unstable();
        goes.dedup();
        self.goes_for_good(place, line.as_ref(), &goes)?;
        comes.truncate(self.pages.spare(HOME));
        if comes.is_empty() {
            return Ok(());
        }
        self.pages.adopt(place, &comes);
        if let Some(line) = &line {
            line.asks(None, |with| link::take_back(with, &comes))?;
        }
        count(&self.counts.home, comes.len() as u64);
        Ok(())
    }

    /// Has `pages`, the home's own that the server `place` asked for again and again, be that server's. Those that it has no
    /// room for `wait` until something of its own comes here for them.
    fn settles(
        &self,
        place: Place,
        pages: &[u32],
        waits: &mut HashMap<Place, Vec<u32>>,
    ) -> Result<(), Trouble> {
        if let Some(keeper) = &self.keeper {
            keeper.catches_up();
        }
        let _crossing = lock(&self.crossing);
        let Some(line) = self.may_move(place) else {
            return Ok(());
        };
        let (goes, wait) = pages.split_at(pages.len().min(self.pages.spare(place)));
        self.goes_for_good(place, line.as_ref(), goes)?;
        count(&self.counts.settled, goes.len() as u64);
        let waits = waits.entry(place).or_default();
        waits.extend(wait);
        let over = waits.len().saturating_sub(WAIT);
        waits.drain(..over);
        Ok(())
    }

    /// Has `pages`, of the home's own and nowhere else, be the server `place`'s and be there alone, whose line is `line`
    /// unless it is the disk. The crossing's lock is held.
    fn goes_for_good(
        &self,
        place: Place,
        line: Option<&Arc<Line>>,
        pages: &[u32],
    ) -> Result<(), Trouble> {
        if pages.is_empty() {
            return Ok(());
        }
        let piece = self.pages.shut(pages)?;
        // Nobody makes one of them anew who looked before that.
        drop(lock(&self.serving));
        if let Some(line) = line {
            let given = line.asks(None, |with| link::give_away(with, &piece, false));
            given.inspect_err(|_| self.pages.stay(&piece.pages))?;
        }
        let goes = piece.pages.clone();
        if let Some(keeper) = &self.keeper {
            keeper.keep(vec![piece]);
        }
        self.pages.go(place, &goes);
        Ok(())
    }

    /// Has the processors, which were `Here`, stand still; false when the machine ended over that. The crossing's lock must
    /// not be held: a processor or a device may be waiting for a page of a server that is gone, and that server cannot be
    /// given up as long as anybody has the lock.
    fn stands_still(&self) -> bool {
        if self.processors.pause() == Paused::Whole {
            return !self.ended();
        }
        // The machine switched itself off, or a processor of it failed: whoever holds it is told already.
        lock(&self.state).place = Where::Ended;
        self.is_over();
        false
    }

    /// The processors are `place` from now on; false when the machine ended meanwhile.
    fn are(&self, place: Where) -> bool {
        let mut state = lock(&self.state);
        if state.place != Where::Ended {
            state.place = place;
        }
        state.place == place
    }

    /// Has some of the pages of `place`'s that are here be there alone again, when these are too many. False when they are
    /// not, or cannot go now.
    fn returns(&self, place: Place) -> Result<bool, Trouble> {
        if let Some(keeper) = &self.keeper {
            keeper.catches_up();
        }
        {
            let _crossing = lock(&self.crossing);
            if self.may_move(place).is_none() || self.pages.leaving(place, 1).is_empty() {
                return Ok(false);
            }
            self.are(Where::Still);
        }
        if !self.stands_still() {
            return Ok(false);
        }
        let _crossing = lock(&self.crossing);
        let line = self.line(place);
        // None of its pages is here any more if that server was lost meanwhile.
        let pages = self.pages.leaving(place, BACK_AT_ONCE);
        let shut = self.pages.shut_guests(&pages);
        if !self.are(Where::Here) {
            return Ok(false);
        }
        self.processors.resume();
        self.changed.notify_all();
        shut?;
        let [changed, same, unkept] = self.pages.changed_guests(place, &pages);
        // First the disk: that server may turn out to be gone, and then it is the disk that has them.
        if let Some(keeper) = &self.keeper {
            keeper.keep(vec![Piece::of(&unkept, &self.pages.pieces(&unkept))]);
        }
        if let Some(line) = &line {
            let changed = Piece::of(&changed, &self.pages.pieces(&changed));
            let told = line.asks(None, |with| link::give_back(with, &changed, &same));
            told.inspect_err(|_| self.pages.stay(&pages))?;
            count(&self.counts.moved, changed.contents.len() as u64);
        }
        self.pages.went_back(place, &pages);
        Ok(true)
    }

    /// Takes in what the server of `line` answers, until it is gone.
    pub fn takes(&self, line: &Arc<Line>) -> Result<(), Trouble> {
        let mut contents = Contents::new(MOST as usize);
        let trouble = loop {
            if let Err(trouble) = self.takes_one(line, &mut contents) {
                break trouble;
            }
        };
        let answers = {
            let mut owed = lock(&line.owed);
            owed.over = true;
            std::mem::take(&mut owed.answers)
        };
        line.came.notify_all();
        // Whoever waits for these asks again, once that server was given up.
        for asking in answers.into_iter().flatten() {
            self.pages.missed(asking.run);
        }
        Err(trouble)
    }

    fn takes_one(&self, line: &Arc<Line>, contents: &mut Contents) -> Result<(), Trouble> {
        let pages = link::answered(&line.answers, contents)
            .context("the other server gives no pages")
            .map_err(|error| line.lost(error))?;
        // It stays among what is owed until the pages are here.
        let asking = lock(&line.owed).answers.front().copied();
        match asking {
            Some(Some(asking)) if asking.run.count() as usize == pages => {
                self.put(line.with, asking, &contents[..pages * PAGE])?;
                count(&self.counts.moved, (pages * PAGE) as u64);
                let ended = now();
                Took::learn(
                    &mut lock(&self.took)[size(asking.run)].server,
                    ended - asking.began,
                );
                if let Some(thread) = asking.thread {
                    lock(&self.hunger).came(asking.run, thread, asking.began, ended);
                }
            }
            Some(None) if pages == 0 => {}
            _ => {
                let what = anyhow::anyhow!("the other server gives {pages} pages for others");
                return Err(line.lost(what));
            }
        }
        {
            let mut owed = lock(&line.owed);
            owed.answers.pop_front();
            owed.came += 1;
        }
        line.came.notify_all();
        self.is_full();
        Ok(())
    }

    /// Gives the other server of `line` the pages it asks for, until it asks no more.
    pub fn gives(&self, line: &Arc<Line>) -> Result<(), Trouble> {
        let mut contents = Vec::new();
        loop {
            let asked = link::asked(&line.link.give).map_err(|error| line.lost(error))?;
            match asked {
                Asked::Give { run, new } => {
                    if new {
                        self.found(line, run)?;
                    }
                    self.fetch(run)?;
                    self.pages
                        .give(line.with, run, &mut contents)
                        .map_err(|error| line.lost(error))?;
                    link::answer(&line.link.give, &contents).map_err(|error| line.lost(error))?;
                    count(&self.counts.given, u64::from(run.count()));
                    match through(run) {
                        _ if self.me != HOME => {}
                        true => self.pages.gone_through(run),
                        false => self.pages.asked_there(run),
                    }
                }
                Asked::Took { run } => {
                    self.pages
                        .give(line.with, run, &mut contents)
                        .map_err(|error| line.lost(error))?;
                    link::answer(&line.link.give, &[]).map_err(|error| line.lost(error))?;
                }
                Asked::Have { piece, both } => {
                    // The processors may have left here just now: what they left behind of these pages is gone only once
                    // that is over, and would take along what comes.
                    drop(lock(&self.crossing));
                    self.pages
                        .filled(line.with, &piece.pages, &piece.contents, both)
                        .map_err(|error| line.lost(error))?;
                    link::answer(&line.link.give, &[]).map_err(|error| line.lost(error))?;
                }
                Asked::Gone { changed, same } => {
                    self.pages
                        .back(line.with, &changed, &same)
                        .map_err(|error| line.lost(error))?;
                    link::answer(&line.link.give, &[]).map_err(|error| line.lost(error))?;
                }
                Asked::Back { pages } => {
                    self.pages
                        .returned(line.with, &pages)
                        .map_err(|error| line.lost(error))?;
                    link::answer(&line.link.give, &[]).map_err(|error| line.lost(error))?;
                }
            }
        }
    }

    /// Has the chunk of `run`, which the server of `line` asks for as nobody's, belong to somebody.
    fn found(&self, line: &Arc<Line>, run: Run) -> Result<(), Trouble> {
        // A server that lends is only asked when the home knows that it has the room.
        if self.me != HOME {
            return Ok(self.pages.take(run.first, HOME)?);
        }
        self.brings(|| match self.pages.taker(run.first, line.with)? {
            HOME => None,
            place => Some((place, run, true)),
        })?;
        Ok(self.pages.take(run.first, line.with)?)
    }

    /// Has what of `run` is at a third place here, for the server that asks for it.
    fn fetch(&self, run: Run) -> Result<(), Trouble> {
        if self.me != HOME {
            return Ok(());
        }
        self.brings(|| {
            let (place, part) = self.pages.missing(run)?;
            Some((place, part, false))
        })?;
        Ok(())
    }

    /// Gives the server of `line` the next pages of the disk's from `after` on for its own; where to go on from, if there
    /// may be more.
    pub fn fill(&self, line: &Arc<Line>, after: u32) -> Result<Option<u32>, Trouble> {
        let keeper = self.keeper.as_ref().context("nothing is kept here")?;
        let (pages, on) = self.pages.on_disk(line.with, after, FILLS);
        if pages.is_empty() {
            return Ok(None);
        }
        let kept = keeper.kept();
        let contents = keeper.read_all(&pages)?;
        let piece = Piece { pages, contents };
        let _crossing = lock(&self.crossing);
        let _serving = lock(&self.serving);
        // Processors that are there may be asking for one of them, and what came back to the disk meanwhile is newer.
        let there = lock(&self.state).place == Where::There(line.with);
        if there || keeper.kept() != kept || !self.pages.still_on_disk(&piece.pages) {
            return Ok(Some(after));
        }
        self.give_away(line, &piece, false)?;
        Ok(Some(on))
    }

    /// Gives it some of those that are here, too, as they are now: they stay, and are that server's. False when there
    /// are none, or it cannot have them now.
    pub fn fill_here(&self, line: &Arc<Line>) -> Result<bool, Trouble> {
        let _crossing = lock(&self.crossing);
        let _serving = lock(&self.serving);
        if lock(&self.state).place == Where::There(line.with) {
            return Ok(false);
        }
        let pages = self.pages.here_of_disk(line.with, FILLS);
        if pages.is_empty() {
            return Ok(false);
        }
        let piece = Piece::of(&pages, &self.pages.pieces(&pages));
        self.give_away(line, &piece, true)?;
        Ok(true)
    }

    fn give_away(&self, line: &Arc<Line>, piece: &Piece, both: bool) -> Result<(), Trouble> {
        let answer = line.asks(None, |with| link::give_away(with, piece, both))?;
        line.answered(answer)?;
        self.pages
            .moved(&piece.pages, &piece.contents, line.with, both);
        count(&self.counts.filled, piece.pages.len() as u64);
        Ok(())
    }

    /// Has the processors leave each time something asks for it, until the machine ends.
    pub fn leaves(&self) -> anyhow::Result<()> {
        loop {
            let why = {
                let mut state = lock(&self.state);
                loop {
                    match (state.place, state.asked) {
                        (Where::Ended, _) => return Ok(()),
                        (Where::Here, Some(Why::Called)) if state.held == 0 => {
                            let wait = state.since + state.cost * CALLED_AFTER - now();
                            if wait <= 0.0 {
                                break Why::Called;
                            }
                            state = self.wait_for(state, wait);
                        }
                        (Where::Here, Some(why)) if state.held == 0 => break why,
                        _ => state = self.wait(state),
                    }
                }
            };
            if let Err(trouble) = self.leave(why) {
                self.bear(trouble)?;
            }
        }
    }

    /// Where the processors go for `why`.
    fn goal(&self, why: Why) -> Place {
        match why {
            _ if self.me != HOME => HOME,
            Why::Page(page) => self.pages.whose(page),
            Why::Full(place) => place,
            Why::Device | Why::Called | Why::Due => HOME,
        }
    }

    fn leave(&self, why: Why) -> Result<(), Trouble> {
        let crossing = lock(&self.crossing);
        let began = now();
        let to = self.goal(why);
        let line = self.line(to);
        let since = {
            let mut state = lock(&self.state);
            if state.place != Where::Here || state.held != 0 {
                return Ok(());
            }
            state.asked = None;
            if line.is_none() && to != DISK {
                // The server they were to go to was lost: what waits for its memory is seen to here.
                return Ok(());
            }
            state.place = Where::Leaving;
            state.went_for = match why {
                Why::Page(page) => Some(page),
                Why::Device | Why::Called | Why::Full(_) | Why::Due => None,
            };
            if let Some(from) = state.from.filter(|_| line.is_some()) {
                let cut = state.went_for.is_none();
                let verdict = lock(&self.hunger).verdict(began, cut);
                if let Some(from) = self.line(from) {
                    *lock(&from.verdict) = Some(verdict);
                }
            }
            state.since
        };
        drop(crossing);
        if !self.stands_still() {
            return Ok(());
        }
        let stopped = now();
        let undone = self.beside.still()?;
        let stilled = now();
        let crossing = lock(&self.crossing);
        if line
            .as_ref()
            .is_some_and(|line| line.gone.load(Ordering::SeqCst))
        {
            self.stay(crossing);
            return Ok(());
        }
        let Some(line) = line else {
            self.tidy(crossing);
            self.note(&format_args!(
                "{began:.4} tidy stay_ms={:.1} stop_ms={:.1} still_ms={:.1} tidy_ms={:.1}",
                (began - since) * 1e3,
                (stopped - began) * 1e3,
                (stilled - stopped) * 1e3,
                (now() - stilled) * 1e3,
            ));
            return Ok(());
        };
        let mut carried = Vec::with_capacity(self.processors.vcpus().len() << 13);
        let time = {
            let first = self.processors.vcpus().first();
            let first = first.context("the machine has no processor")?;
            line.carrier
                .take_chips(&self.vm, &lock(first), &mut carried)?
        };
        for (id, vcpu) in self.processors.vcpus().iter().enumerate() {
            line.carrier
                .take(&lock(vcpu), &mut carried)
                .with_context(|| format!("cannot take the state of processor {id}"))?;
        }
        let taken = now();
        if self.me == HOME {
            *lock(&self.left_at) = Some(time);
        }
        // From here on nothing on this server touches the machine's memory, and no page of it is brought any more, once
        // those are here that were asked for.
        count(&self.counts.left, 1);
        count(&self.counts.stayed_us, ((began - since) * 1e6) as u64);
        count(&line.went, 1);
        lock(&self.state).undone = undone;
        if !self.are(Where::There(to)) {
            return Ok(());
        }
        self.changed.notify_all();
        drop(lock(&self.serving));
        let lines = lock(&self.lines).clone();
        for line in lines {
            line.until(|owed| !owed.answers.is_empty());
        }
        let changes = self.pages.leave(to);
        self.keeps(&changes);
        let sent = self.send(&line, &changes, &carried, (began, time.read()));
        let sent_at = now();
        // Gone or not, that server has these for its own now, or the disk.
        self.pages.forget(&changes.dropped);
        self.beside.heard()?;
        let (own, bytes) = sent.map_err(|error| line.lost(error))?;
        let both = self.pages.counts();
        let hunger = lock(&self.hunger).says();
        self.note(&format_args!(
            "{began:.4} leave {} {why:x?} to={to} {hunger} stay_ms={:.1} stop_ms={:.1} still_ms={:.1} take_ms={:.1} send_ms={:.1} forget_ms={:.1} took={} changed={} dropped={} own={own} both={} home={}",
            self.name(),
            (began - since) * 1e3,
            (stopped - began) * 1e3,
            (stilled - stopped) * 1e3,
            (taken - stilled) * 1e3,
            (sent_at - taken) * 1e3,
            (now() - sent_at) * 1e3,
            changes.took.len(),
            changes.changed.pages.len(),
            changes.dropped.len(),
            both.both,
            both.home,
        ));
        count(&self.counts.sent, bytes);
        count(
            &self.counts.moved,
            changes.changed.contents.len() as u64 + (own * PAGE) as u64,
        );
        self.pages.seal(to);
        Ok(())
    }

    /// Has the disk have what of the memory leaves here for good, as it is now.
    fn keeps(&self, changes: &Changes) {
        let Some(keeper) = &self.keeper else {
            return;
        };
        let mut pages = changes.unkept.clone();
        pages.sort_unstable();
        let pieces = pages.chunks(PIECE);
        let pieces = pieces.map(|part| Piece::of(part, &self.pages.pieces(part)));
        keeper.keep(pieces.collect());
    }

    /// Puts what is here of the disk's memory back, as far as it is too much, while the processors and the devices stand
    /// still; they go on then.
    fn tidy(&self, crossing: MutexGuard<'_, ()>) {
        {
            let _serving = lock(&self.serving);
            let changes = self.pages.leave(DISK);
            self.keeps(&changes);
            self.pages.forget(&changes.dropped);
            self.pages.seal(DISK);
        }
        self.stay(crossing);
    }

    /// Has the processors, which were leaving, stay here after all.
    fn stay(&self, crossing: MutexGuard<'_, ()>) {
        lock(&self.state).went_for = None;
        if self.are(Where::Here) {
            self.hold(true);
            drop(crossing);
            self.goes_on(Vec::new());
        }
    }

    /// Sends what goes with the processors: how many pages whole, and how many bytes in all.
    fn send(
        &self,
        line: &Line,
        changes: &Changes,
        carried: &[u8],
        (began, read): (f64, f64),
    ) -> anyhow::Result<(usize, u64)> {
        let own = self.beside.wrote(&self.pages)?;
        for part in own.chunks(PIECE) {
            link::send_pages(&line.link.cross, part, &self.pages.pieces(part))
                .context("what was written cannot cross")?;
        }
        let touches = self.beside.touches();
        let changed = &changes.changed;
        let mut message = Out(Vec::with_capacity(carried.len() + (1 << 16)));
        let verdict = lock(&line.verdict).take().unwrap_or(Verdict::Nothing);
        message
            .word(verdict.said())
            .time(line.ahead())
            .time(began)
            .time(read)
            .words(&changes.took)
            .words(&changed.pages)
            .words(&changes.dropped)
            .word(touches.len() as u32);
        for touch in &touches {
            message
                .word(u32::from(touch.ports))
                .long(touch.address)
                .bytes(&touch.data);
        }
        for lines in &changed.lines {
            message.long(*lines);
        }
        let moved = changed.contents.len() as u64;
        message.bytes(carried).long(moved);
        link::send(&line.link.cross, &message, &changed.contents)
            .context("the processors cannot cross")?;
        let bytes = message.0.len() as u64 + moved + (own.len() * PAGE) as u64;
        Ok((own.len(), bytes))
    }

    /// Takes the processors in each time they come from the server of `line`, until it is gone.
    pub fn arrives(&self, line: &Arc<Line>) -> Result<(), Trouble> {
        let mut message = Vec::new();
        let mut own = Vec::new();
        loop {
            let came = link::comes(&line.link.cross, &mut message)
                .context("the other server is gone")
                .map_err(|error| line.lost(error))?;
            match came {
                Came::Own(piece) if self.me == HOME => own.push(piece),
                Came::Own(_) => {
                    return Err(line.lost(anyhow::anyhow!("the home gives its pages away")));
                }
                Came::Processors(message) => {
                    self.arrive(line, message, std::mem::take(&mut own))?;
                }
            }
        }
    }

    fn arrive(&self, line: &Arc<Line>, message: &[u8], own: Vec<Piece>) -> Result<(), Trouble> {
        let crossing = lock(&self.crossing);
        // That server was given up meanwhile, and the processors went on here.
        if line.gone.load(Ordering::SeqCst) {
            return Ok(());
        }
        let read_at = now();
        let there = lock(&self.state).place;
        if there == Where::Ended {
            return Ok(());
        }
        if there != Where::There(line.with) {
            return Err(line.lost(anyhow::anyhow!("processors came that are not there")));
        }
        let heard = Arrived::read(message).map_err(|error| line.lost(error))?;
        // Both ways by the same comparison of the two clocks, so that what is wrong with it cancels.
        let ahead = match self.me {
            HOME => heard.compared,
            _ => {
                line.ahead
                    .store(heard.compared.to_bits(), Ordering::Relaxed);
                -heard.compared
            }
        };
        let (began, clock_read) = (heard.began - ahead, heard.read - ahead);
        let whole: Vec<u32> = own
            .iter()
            .flat_map(|piece| piece.pages.iter().copied())
            .collect();
        let came = Heard {
            took: &heard.took,
            pages: &heard.changed,
            lines: &heard.lines,
            contents: heard.contents,
            dropped: &heard.dropped,
            own: &whole,
        };
        self.pages
            .arrive(line.with, came)
            .map_err(|error| line.lost(error))?;
        // From here on what the processors did there counts, whatever becomes of that server.
        if let Some(keeper) = &self.keeper {
            keeper.keep(own);
        }
        let paged = now();
        {
            let mut state = lock(&self.state);
            if state.place == Where::Ended {
                return Ok(());
            }
            state.place = Where::Still;
        }
        // KVM reaches into the machine's memory as some of what follows is set, and waits if the page is not here. It may be
        // one of a server that is gone, and that one cannot be given up as long as anybody has the lock.
        drop(crossing);
        let kept = lock(&self.left_at).take();
        let mut carried = heard.carried;
        let offset = line
            .carrier
            .set_chips(&self.vm, &mut carried, clock_read, kept)?;
        for (id, vcpu) in self.processors.vcpus().iter().enumerate() {
            line.carrier
                .set(&lock(vcpu), &mut carried, offset)
                .with_context(|| format!("cannot set the state of processor {id}"))?;
        }
        let (went_for, cost) = {
            let mut state = lock(&self.state);
            if state.place == Where::Ended {
                return Ok(());
            }
            state.place = Where::Here;
            state.held += 1;
            state.since = now();
            state.came += 1;
            state.from = Some(line.with);
            // A call may be quicker than the processors it is for.
            state.asked = (state.called == state.came).then_some(Why::Called);
            let cost = (state.since - began).clamp(1e-5, 10.0);
            state.cost = match self.counts.came.load(Ordering::Relaxed) {
                0 => cost,
                _ => state.cost * 0.9 + cost * 0.1,
            };
            count(&self.counts.crossing_us, (cost * 1e6) as u64);
            (state.went_for.take(), state.cost)
        };
        self.changed.notify_all();
        {
            let processors = self.processors.vcpus().len();
            let (mut hunger, now) = (lock(&self.hunger), now());
            if let Some(page) = went_for
                && hunger.learn(now, heard.verdict)
            {
                self.pages.in_vain(page);
            }
            hunger.come(now, processors, cost);
        }
        count(&self.counts.came, 1);
        let hunger = format!("{:?} {}", heard.verdict, lock(&self.hunger).says());
        let set = now();
        let touched = heard.touches.len();
        self.goes_on(heard.touches);
        lock(&self.ahead).came = true;
        self.aheads.notify_one();
        self.note(&format_args!(
            "{read_at:.4} arrive {} from={} {hunger} way_ms={:.1} pages_ms={:.1} set_ms={:.1} again_ms={:.1} touches={touched} changed={} own={}",
            self.name(),
            line.with,
            (read_at - clock_read) * 1e3,
            (paged - read_at) * 1e3,
            (set - paged) * 1e3,
            (now() - set) * 1e3,
            heard.changed.len(),
            whole.len(),
        ));
        // Much of a third server's may have come through here while they were away, and that one was not asked since.
        self.is_full();
        if self.me == HOME && self.pages.exchanges() {
            let wished = self.pages.wished(&heard.dropped);
            if !wished.is_empty() {
                lock(&self.needed).wished.push((line.with, wished));
                self.needs.notify_one();
            }
        }
        Ok(())
    }

    /// Has the machine's processors come here and stay while `act` runs.
    pub fn while_here<T>(&self, act: impl FnOnce() -> T) -> T {
        {
            let mut state = lock(&self.state);
            state.held += 1;
            while !matches!(state.place, Where::Here | Where::Ended) {
                if matches!(state.place, Where::There(_)) {
                    drop(state);
                    self.call();
                    state = lock(&self.state);
                    if !matches!(state.place, Where::There(_)) {
                        continue;
                    }
                }
                state = self.wait_for(state, 0.1);
            }
        }
        let done = act();
        lock(&self.state).held -= 1;
        self.changed.notify_all();
        done
    }

    /// Holds the processors here from now on, or lets them go again.
    pub fn hold(&self, held: bool) {
        let mut state = lock(&self.state);
        state.held = match held {
            true => state.held + 1,
            false => state.held.saturating_sub(1),
        };
        drop(state);
        self.changed.notify_all();
    }

    /// Calls the processors here, from the server that they are on.
    pub fn call(&self) {
        let place = lock(&self.state).place;
        let Where::There(there) = place else {
            return;
        };
        let Some(line) = self.line(there) else {
            return;
        };
        count(&self.counts.called, 1);
        let mut word = [COME; 9];
        word[1..].copy_from_slice(&line.went.load(Ordering::Relaxed).to_le_bytes());
        let _ = lock(&line.link.call).write_all(&word);
    }

    /// The machine's home calls the processors from the `stay`th time they came here.
    pub fn called(&self, stay: u64) {
        let here = {
            let mut state = lock(&self.state);
            state.called = stay;
            state.came == stay && state.place == Where::Here
        };
        if here {
            self.ask_to_go(Why::Called);
        }
    }

    /// Waits until the machine has ended.
    pub fn until_ended(&self) {
        let mut state = lock(&self.state);
        while state.place != Where::Ended {
            state = self.wait(state);
        }
    }

    /// Has the machine end here.
    pub fn end(&self) {
        lock(&self.state).place = Where::Ended;
        self.is_over();
    }

    /// Whoever waits here for the machine to do something sees that it ended.
    fn is_over(&self) {
        self.changed.notify_all();
        drop(lock(&self.needed));
        self.needs.notify_all();
        drop(lock(&self.ahead));
        self.aheads.notify_all();
    }
}

/// What a home says to a server that lends to its machine.
pub const COME: u8 = 1;
pub const CLOCK: u8 = 2;
pub const DONE: u8 = 0;

/// What came with the processors.
struct Arrived<'a> {
    verdict: Verdict,
    compared: f64,
    began: f64,
    read: f64,
    took: Vec<u32>,
    changed: Vec<u32>,
    dropped: Vec<u32>,
    touches: Vec<Touch>,
    lines: Vec<u64>,
    carried: &'a [u8],
    contents: &'a [u8],
}

impl<'a> Arrived<'a> {
    fn read(message: &'a [u8]) -> anyhow::Result<Self> {
        let mut read = In(message);
        let verdict = Verdict::heard(read.word()?);
        let (compared, began, clock_read) = (read.time()?, read.time()?, read.time()?);
        let (took, changed, dropped) = (read.words()?, read.words()?, read.words()?);
        let touch = |read: &mut In<'a>| {
            Ok(Touch {
                ports: read.word()? != 0,
                address: read.long()?,
                data: read.bytes()?.to_vec(),
            })
        };
        let touches = (0..read.word()?).map(|_| touch(&mut read));
        let touches = touches.collect::<anyhow::Result<_>>()?;
        let lines = changed.iter().map(|_| read.long());
        Ok(Self {
            verdict,
            compared,
            began,
            read: clock_read,
            touches,
            lines: lines.collect::<anyhow::Result<_>>()?,
            carried: read.bytes()?,
            contents: read.bytes()?,
            took,
            changed,
            dropped,
        })
    }
}

/// Runs `act` for the machine on a thread of its own, until it ends.
pub fn spawn(
    name: &str,
    side: &Arc<Side>,
    act: impl FnOnce(&Arc<Side>) -> anyhow::Result<()> + Send + 'static,
) -> std::io::Result<()> {
    let running = {
        let side = side.clone();
        let thread = std::thread::Builder::new().name(name.into());
        thread.spawn(move || {
            if let Err(error) = act(&side) {
                side.fail(&error);
            }
        })?
    };
    let mut runs = lock(&side.running);
    // One that has ended keeps its stack until nobody holds it any more.
    runs.retain(|one| !one.is_finished());
    runs.push(running);
    Ok(())
}

/// Runs `act` on a thread of its own for as long as the server of `line` is there.
pub fn attend(
    name: &str,
    side: &Arc<Side>,
    line: &Arc<Line>,
    act: impl FnOnce(&Side, &Arc<Line>) -> Result<(), Trouble> + Send + 'static,
) -> std::io::Result<()> {
    let line = line.clone();
    spawn(name, side, move |side| match act(side, &line) {
        Ok(()) => Ok(()),
        Err(trouble) => side.bear(trouble),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sooner_of_two_is_asked_and_the_other_now_and_then() {
        let mut took = Took::default();
        // Nothing is known of either: first the server is asked, then the disk.
        assert!(!took.disk(0));
        Took::learn(&mut took.server, 300e-6);
        assert!(took.disk(0));
        Took::learn(&mut took.disk, 60e-6);
        let asked = |took: &mut Took, others: usize| {
            let asks = (0..6400).filter(|_| took.disk(others));
            asks.count()
        };
        assert_eq!(asked(&mut took, 0), 6400 - 20);
        // It has one answer at a time: the server is sooner for the last of many.
        assert_eq!(asked(&mut took, 5), 20);
        // That it took long once says little, and that it always does is learned.
        Took::learn(&mut took.disk, 1.0);
        assert!(asked(&mut took, 0) > 6300);
        for _ in 0..20 {
            Took::learn(&mut took.disk, 0.01);
        }
        assert!(asked(&mut took, 0) < 10);
    }

    #[test]
    fn runs_count_for_those_of_their_size() {
        let sizes = [1, 2, 3, 4, 5, 16, 17, MOST].map(|count| size(Run::new(0, count, 1)));
        assert_eq!(sizes, [0, 1, 2, 2, 3, 4, 5, 7]);
    }
}
