//! One machine on two servers.
//!
//! The machine has the memory of both. Its processors run on one server at a time, all of them, and cross together to
//! where the memory they work on is; the few pages both servers need lie on both, and go along when they changed
//! ([`pages`]). Its devices stay on the server it was started on, its home, and touch its memory only while its
//! processors are there: they are stopped as the processors leave and go on as they come back, each as a pause and a
//! resume do it. What the machine asks of a device from the other server takes its processors home, and so does what
//! comes in for it from outside.
//!
//! To the machine a crossing is an instruction that took long. Neither its kernel nor its programs know of it.

pub mod carried;
pub mod hunger;
pub mod lend;
pub mod link;
pub mod pages;
pub mod served;

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::Context;
use kvm_ioctls::{Kvm, VmFd};
use tokio::sync::mpsc::UnboundedSender;
use vm_memory::GuestMemoryMmap;
use vmm_sys_util::eventfd::{EFD_NONBLOCK, EventFd};

pub use super::bus::lock;
use super::serial;
use super::vcpu::{Buses, Paused, Processors, Threads};
use super::{Ending, pci};
use crate::assets::Mapping;
use crate::fitting::{Fittings, Wide as Ordered};
use crate::proof::Key;
use carried::{Carrier, Time};
use hunger::{Hunger, Verdict};
use link::{In, Link, Out, now};
use pages::{Choice, Fault, PAGE, Pages, Run, Who};

/// What a server keeps of its memory for what else runs on it when a machine takes the rest: this much, or a part of
/// all it has.
const KEPT: u64 = 128 << 20;
const KEPT_PART: u64 = 32;

/// The server that lends to a machine of this one's, and what each of the two holds of it at most, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Asked {
    at: SocketAddr,
    key: Key,
    home: u64,
    away: u64,
}

/// What another server lends to this one, and how much of its own this one gives to a machine at most, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Offer {
    at: SocketAddr,
    key: Key,
    lent: u64,
    own: u64,
}

/// Has a machine that is larger than what this server has left live on another one too, when that one lends to this:
/// as the machine's order says, or `VIRTAX_BORROW`, which names the address it lends at and how much, in MiB, such as
/// `10.0.0.2:7404,16000`, and may say after that how much of its own this server gives to one machine at most. Its
/// memory is plain then, whatever the worker gives it.
pub fn borrows(memory: u64, fittings: &mut Fittings) -> anyhow::Result<()> {
    let offer = match (fittings.wide, std::env::var("VIRTAX_BORROW").ok()) {
        (Some(ordered), _) if ordered.home.is_some() => {
            fittings.memory = None;
            return Ok(());
        }
        (Some(Ordered { at, key, away, .. }), _) => Some(Offer {
            at,
            key,
            lent: away,
            own: u64::MAX,
        }),
        (None, Some(said)) => Some(Offer::read(&said, Key::told()?)?),
        (None, None) => None,
    };
    fittings.wide = None;
    // A machine that was saved goes on where its memory was brought to.
    let Some(offer) = offer.filter(|_| fittings.state.is_none()) else {
        return Ok(());
    };
    let here = left(&std::fs::read_to_string("/proc/meminfo")?, memory);
    let here = here.context("this server does not say how much memory it has left")?;
    if let Some(home) = offer.home(memory, here)? {
        tracing::info!(
            at = %offer.at,
            memory_mib = memory >> 20,
            home_mib = home >> 20,
            away_mib = offer.lent >> 20,
            "the machine is larger than what this server has left, and will live on two"
        );
        fittings.memory = None;
        fittings.wide = Some(Ordered {
            at: offer.at,
            key: offer.key,
            home: Some(home),
            away: offer.lent,
        });
    }
    Ok(())
}

impl Offer {
    fn read(said: &str, key: Key) -> anyhow::Result<Self> {
        let mut words = said.split(',');
        let mib = |word: &str| Some(word.parse::<u64>().ok()? << 20);
        (|| {
            let (at, lent) = (words.next()?.parse().ok()?, mib(words.next()?)?);
            let own = words.next().map_or(Some(u64::MAX), mib)?;
            words
                .next()
                .is_none()
                .then_some(Self { at, key, lent, own })
        })()
        .with_context(|| format!("VIRTAX_BORROW is ADDRESS:PORT,MIB[,MIB], not {said:?}"))
    }

    /// What this server, which has `left`, holds of a machine of `memory` bytes; nothing when it holds all of it alone.
    fn home(&self, memory: u64, left: u64) -> anyhow::Result<Option<u64>> {
        let here = left.min(self.own);
        if memory <= here {
            return Ok(None);
        }
        anyhow::ensure!(
            memory <= here + self.lent,
            "the machine has {} MiB, and this server has {} left and borrows {}",
            memory >> 20,
            here >> 20,
            self.lent >> 20
        );
        Ok(Some(here))
    }
}

/// What a server with `total` bytes of memory needs beside its part of a machine of `memory` bytes.
pub fn kept(total: u64, memory: u64) -> u64 {
    KEPT.max(total / KEPT_PART) + pages::beside(memory)
}

/// How much of a machine of `memory` bytes a server can hold, in whole chunks, as its /proc/meminfo has it.
fn left(meminfo: &str, memory: u64) -> Option<u64> {
    let field = |name: &str| -> Option<u64> {
        let line = meminfo.lines().find_map(|line| line.strip_prefix(name))?;
        let kib: u64 = line.split_whitespace().next()?.parse().ok()?;
        Some(kib << 10)
    };
    let kept = kept(field("MemTotal:")?, memory);
    let left = field("MemAvailable:")?.saturating_sub(kept);
    Some(left / pages::CHUNK as u64 * pages::CHUNK as u64)
}

/// What comes in for the machine waits until its processors have been away this many crossings.
const CALLED_AFTER: f64 = 1.0;
/// How long a crossing is taken to be before any was timed, in seconds.
const FIRST_COST: f64 = 0.005;
/// How long a processor on its way out may wait for a page before it is brought after all.
const STUCK: f64 = 0.005;

/// What the machine asked of a device while its processors were away from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Touch {
    pub ports: bool,
    pub address: u64,
    pub data: Vec<u8>,
}

/// Why the processors leave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    /// They need this page, and more beside it.
    Page(u32),
    /// The machine asked something of a device.
    Device,
    /// Something came in for the machine.
    Called,
    /// More of the other server's memory is here than there is room for: it goes back as they leave.
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Where {
    /// The processors run here, and so may what serves the machine here.
    Here,
    /// They are being stopped.
    Leaving,
    /// They are on the other server: nothing here touches the machine's memory.
    There,
    /// They are being set here, which touches the machine's memory too, and do not run yet.
    Arriving,
    Ended,
}

struct State {
    place: Where,
    since: f64,
    asked: Option<Why>,
    /// How many want the processors to stay.
    held: u32,
    /// How long a crossing takes, as the last ones did.
    cost: f64,
    /// The page the processors last left for.
    went_for: Option<u32>,
    /// How often the processors came here, and the last of those stays they were called from.
    came: u64,
    called: u64,
    /// Whether a device was stopped, as the processors left it, before it did all they had asked of it.
    undone: bool,
}

impl State {
    fn new(place: Where) -> Self {
        Self {
            place,
            since: now(),
            asked: None,
            held: 0,
            cost: FIRST_COST,
            went_for: None,
            came: 0,
            called: 0,
            undone: false,
        }
    }
}

#[derive(Default)]
struct Counts {
    left: AtomicU64,
    came: AtomicU64,
    brought: AtomicU64,
    given: AtomicU64,
    sent: AtomicU64,
    called: AtomicU64,
    touched: AtomicU64,
    crossing_us: AtomicU64,
    /// Bytes of the machine's memory that went with its processors or were brought to them, either way.
    moved: AtomicU64,
}

/// What of the machine is on one server beside its memory and its processors.
trait Place: Send + Sync {
    /// Stops what serves the machine here, once its processors stand still; whether it left something undone that they
    /// had asked of it.
    fn still(&self) -> anyhow::Result<bool>;
    /// What the machine asked here that is for the other server.
    fn touches(&self) -> Vec<Touch>;
    /// Lets what serves the machine here go on, its processors here but not running yet, and does what they asked of
    /// it; `go` sets them going, at once when they asked nothing.
    fn again(&self, touches: Vec<Touch>, go: &dyn Fn());
}

/// One server's part of the machine.
struct Side {
    me: Who,
    pages: Arc<Pages>,
    vm: Arc<VmFd>,
    carrier: Carrier,
    processors: Arc<Processors>,
    threads: Arc<Threads>,
    link: Link,
    /// The lending server's clock less the home's, in seconds, as the bits of an f64: at home as the clocks were last
    /// compared, and there as the processors brought it along.
    ahead: AtomicU64,
    /// The machine's time as its processors last left its home.
    left_at: Mutex<Option<Time>>,
    place: Box<dyn Place>,
    state: Mutex<State>,
    changed: Condvar,
    /// Held while the processors leave, until what went with them is gone from here, and while they arrive.
    crossing: Mutex<()>,
    /// Held while a page is seen to: none is taken or brought once the processors are away.
    serving: Mutex<()>,
    hunger: Mutex<Hunger>,
    counts: Counts,
    endings: UnboundedSender<Ending>,
    /// Where each crossing is written down, when that is asked for.
    trace: Option<Mutex<std::fs::File>>,
}

/// The file `VIRTAX_WIDE_TRACE` names, for what each crossing was for and what it took.
fn trace() -> Option<Mutex<std::fs::File>> {
    let path = std::env::var_os("VIRTAX_WIDE_TRACE")?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path);
    file.ok().map(Mutex::new)
}

impl Side {
    fn wait<'a>(&self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.changed
            .wait(state)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn ended(&self) -> bool {
        lock(&self.state).place == Where::Ended
    }

    fn ahead(&self) -> f64 {
        f64::from_bits(self.ahead.load(Ordering::Relaxed))
    }

    /// The machine cannot go on: said once, unless it was ending anyway.
    fn fail(&self, error: &anyhow::Error) {
        let was = {
            let mut state = lock(&self.state);
            std::mem::replace(&mut state.place, Where::Ended)
        };
        self.changed.notify_all();
        if was != Where::Ended {
            tracing::error!(
                error = format!("{error:#}"),
                "a machine on two servers cannot go on"
            );
            let _ = self.endings.send(Ending::Crash(format!(
                "the machine lives on two servers, and they lost each other: {error:#}"
            )));
        }
    }

    fn ask_to_go(&self, why: Why) {
        let mut state = lock(&self.state);
        if state.place == Where::Here && (state.asked.is_none() || why == Why::Device) {
            state.asked = Some(why);
            self.changed.notify_all();
        }
    }

    /// Something here waits for a page.
    fn serve(&self, fault: Fault, stuck: &mut VecDeque<(Fault, f64)>) -> anyhow::Result<()> {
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
                Where::Leaving | Where::Arriving => false,
                // A processor that waited was called out of its wait as it left, and asks again when it is back.
                Where::There | Where::Ended => return Ok(()),
            };
            (may_go, state.cost)
        };
        match self.pages.choose(fault.page, fault.thread, processor) {
            Choice::Wake => self.pages.wake(fault.page, 1),
            Choice::Take => self.pages.take(fault.page, false)?,
            Choice::Bring { run, new, much } => {
                let began = now();
                if may_go && !new {
                    let mut hunger = lock(&self.hunger);
                    hunger.asks(fault.thread, much);
                    if hunger.go(began, self.processors.vcpus().len(), cost) || self.pages.full() {
                        let page = fault.page;
                        stuck.push_back((fault, began));
                        self.ask_to_go(Why::Page(page));
                        return Ok(());
                    }
                }
                self.bring(run, new, processor)?;
                if processor {
                    lock(&self.hunger).waited(began, now());
                }
                // Devices bring what they write into without a processor that waits for it, and so does memory that
                // was nobody's yet.
                if self.pages.full() {
                    self.ask_to_go(Why::Full);
                }
            }
        }
        Ok(())
    }

    /// Brings what a processor on its way out still waits for: it waits in a way that no signal ends.
    fn unstick(&self, stuck: &mut VecDeque<(Fault, f64)>) -> anyhow::Result<()> {
        while let Some((_, since)) = stuck.front() {
            let _serving = lock(&self.serving);
            let (place, cost) = {
                let state = lock(&self.state);
                (state.place, state.cost)
            };
            if matches!(place, Where::There | Where::Ended) {
                stuck.clear();
                return Ok(());
            }
            if now() - since < STUCK.max(cost / 2.0) {
                return Ok(());
            }
            let Some((fault, _)) = stuck.pop_front() else {
                return Ok(());
            };
            match self.pages.choose(fault.page, fault.thread, false) {
                Choice::Wake => self.pages.wake(fault.page, 1),
                Choice::Take => self.pages.take(fault.page, false)?,
                Choice::Bring { run, new, .. } => self.bring(run, new, true)?,
            }
        }
        Ok(())
    }

    /// Has the pages of `run`, the other server's, here too, for a processor or a device that waits for the first;
    /// `new` when their chunk belonged to nobody.
    fn bring(&self, run: Run, new: bool, processor: bool) -> anyhow::Result<()> {
        let mut request = [0; 16];
        let words = [
            u32::from(new),
            run.first,
            run.count,
            run.step.cast_unsigned(),
        ];
        for (into, word) in request.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            *into = word.to_le_bytes();
        }
        let mut contents = vec![0; run.count as usize * PAGE];
        let began = now();
        {
            let mut ask = lock(&self.link.ask);
            ask.write_all(&request)
                .and_then(|()| ask.read_exact(&mut contents))
                .context("the other server gives no pages")?;
        }
        if let Some(trace) = &self.trace {
            let _ = writeln!(
                lock(trace),
                "{began:.4} bring {:?} page={:x} count={} step={} new={new} processor={processor} ms={:.2}",
                self.me,
                run.first,
                run.count,
                run.step,
                (now() - began) * 1e3
            );
        }
        if new {
            self.pages.leave_to_other(run.first);
        }
        self.pages
            .put(run, &contents, processor)
            .with_context(|| format!("cannot put the pages {run:?} here"))?;
        self.counts
            .brought
            .fetch_add(u64::from(run.count), Ordering::Relaxed);
        self.counts
            .moved
            .fetch_add(contents.len() as u64, Ordering::Relaxed);
        Ok(())
    }

    /// Gives the other server the pages it asks for, until it asks no more.
    fn gives(&self) -> anyhow::Result<()> {
        let mut request = [0; 16];
        let mut contents = Vec::new();
        loop {
            (&self.link.give)
                .read_exact(&mut request)
                .context("the other server is gone")?;
            let mut words = In(&request);
            let new = words.word()? != 0;
            let run = Run {
                first: words.word()?,
                count: words.word()?,
                step: words.word()?.cast_signed(),
            };
            anyhow::ensure!(
                (1..=pages::MOST).contains(&run.count),
                "the other server asks for {} pages at once",
                run.count
            );
            if new {
                self.pages.take(run.first, true)?;
            }
            self.pages.give(run, &mut contents)?;
            (&self.link.give).write_all(&contents)?;
            self.counts
                .given
                .fetch_add(u64::from(run.count), Ordering::Relaxed);
        }
    }

    /// Has the processors leave each time something asks for it, until the machine ends.
    fn leaves(&self) -> anyhow::Result<()> {
        loop {
            let why = {
                let mut state = lock(&self.state);
                loop {
                    match (state.place, state.asked) {
                        (Where::Ended, _) => return Ok(()),
                        (Where::Here, Some(Why::Called)) => {
                            let wait = state.since + state.cost * CALLED_AFTER - now();
                            if wait <= 0.0 {
                                break Why::Called;
                            }
                            state = self
                                .changed
                                .wait_timeout(state, Duration::from_secs_f64(wait))
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .0;
                        }
                        (Where::Here, Some(why)) if state.held == 0 => break why,
                        _ => state = self.wait(state),
                    }
                }
            };
            self.leave(why)?;
        }
    }

    fn leave(&self, why: Why) -> anyhow::Result<()> {
        let _crossing = lock(&self.crossing);
        let began = now();
        let since = lock(&self.state).since;
        let verdict = {
            let mut state = lock(&self.state);
            if state.place != Where::Here || state.held != 0 {
                return Ok(());
            }
            state.place = Where::Leaving;
            state.asked = None;
            state.went_for = match why {
                Why::Page(page) => Some(page),
                Why::Device | Why::Called | Why::Full => None,
            };
            let processors = self.processors.vcpus().len();
            let cut = state.went_for.is_none();
            lock(&self.hunger).verdict(began, processors, state.cost, cut)
        };
        if self.processors.pause() == Paused::Ended {
            // The machine switched itself off, or a processor of it failed: whoever holds it is told already.
            lock(&self.state).place = Where::Ended;
            self.changed.notify_all();
            return Ok(());
        }
        let stopped = now();
        let undone = self.place.still()?;
        let stilled = now();
        let mut carried = Vec::with_capacity(self.processors.vcpus().len() << 13);
        let time = {
            let first = self
                .processors
                .vcpus()
                .first()
                .context("the machine has no processor")?;
            self.carrier
                .take_chips(&self.vm, &lock(first), &mut carried)?
        };
        for (id, vcpu) in self.processors.vcpus().iter().enumerate() {
            self.carrier
                .take(&lock(vcpu), &mut carried)
                .with_context(|| format!("cannot take the state of processor {id}"))?;
        }
        let taken = now();
        if self.me == Who::Home {
            *lock(&self.left_at) = Some(time);
        }
        // From here on nothing on this server touches the machine's memory, and no page of it is brought any more.
        self.counts.left.fetch_add(1, Ordering::Relaxed);
        {
            let mut state = lock(&self.state);
            state.place = Where::There;
            state.undone = undone;
        }
        self.changed.notify_all();
        drop(lock(&self.serving));
        let changes = self.pages.leave();
        let touches = self.place.touches();
        let changed = &changes.changed;
        let moved = changed.contents.len() as u64;
        let mut message = Out(Vec::with_capacity(carried.len() + (1 << 16)));
        message
            .word(verdict.said())
            .time(self.ahead())
            .time(began)
            .time(time.read())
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
        message.bytes(&carried).long(moved);
        link::send(&self.link.cross, &message, &changed.contents)
            .context("the processors cannot cross")?;
        let sent = now();
        self.pages.forget(&changes.dropped);
        if let Some(trace) = &self.trace {
            let (home, away, _, both) = self.pages.counts();
            let _ = writeln!(
                lock(trace),
                "{began:.4} leave {:?} {why:x?} stay_ms={:.1} stop_ms={:.1} still_ms={:.1} take_ms={:.1} send_ms={:.1} forget_ms={:.1} took={} changed={} dropped={} both={both} home={home} away={away}",
                self.me,
                (began - since) * 1e3,
                (stopped - began) * 1e3,
                (stilled - stopped) * 1e3,
                (taken - stilled) * 1e3,
                (sent - taken) * 1e3,
                (now() - sent) * 1e3,
                changes.took.len(),
                changed.pages.len(),
                changes.dropped.len(),
            );
        }
        self.counts
            .sent
            .fetch_add(message.0.len() as u64 + moved, Ordering::Relaxed);
        self.counts.moved.fetch_add(moved, Ordering::Relaxed);
        self.pages.seal();
        Ok(())
    }

    /// Takes the processors in each time they come, until the other server is gone.
    fn arrives(&self) -> anyhow::Result<()> {
        let mut message = Vec::new();
        loop {
            let message = link::receive(&self.link.cross, &mut message)
                .context("the other server is gone")?;
            self.arrive(message)?;
        }
    }

    fn arrive(&self, message: &[u8]) -> anyhow::Result<()> {
        let _crossing = lock(&self.crossing);
        let read_at = now();
        let mut read = In(message);
        let verdict = Verdict::heard(read.word()?);
        // Both ways by the same comparison of the two clocks, so that what is wrong with it cancels.
        let compared = read.time()?;
        let ahead = match self.me {
            Who::Home => compared,
            Who::Away => {
                self.ahead.store(compared.to_bits(), Ordering::Relaxed);
                -compared
            }
        };
        let began = read.time()? - ahead;
        let clock_read = read.time()? - ahead;
        let took = read.words()?;
        let changed = read.words()?;
        let dropped = read.words()?;
        let touches = (0..read.word()?)
            .map(|_| {
                Ok(Touch {
                    ports: read.word()? != 0,
                    address: read.long()?,
                    data: read.bytes()?.to_vec(),
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let lines = changed
            .iter()
            .map(|_| read.long())
            .collect::<anyhow::Result<Vec<_>>>()?;
        let mut carried = read.bytes()?;
        let contents = read.bytes()?;
        self.pages
            .arrive(&took, &changed, &lines, contents, &dropped)?;
        let paged = now();
        {
            let mut state = lock(&self.state);
            if state.place == Where::Ended {
                return Ok(());
            }
            state.place = Where::Arriving;
        }
        let kept = lock(&self.left_at).take();
        let offset = self
            .carrier
            .set_chips(&self.vm, &mut carried, clock_read, kept)?;
        for (id, vcpu) in self.processors.vcpus().iter().enumerate() {
            self.carrier
                .set(&lock(vcpu), &mut carried, offset)
                .with_context(|| format!("cannot set the state of processor {id}"))?;
        }
        let (went_for, cost) = {
            let mut state = lock(&self.state);
            if state.place == Where::Ended {
                return Ok(());
            }
            state.place = Where::Here;
            state.since = now();
            state.came += 1;
            // A call may be quicker than the processors it is for.
            state.asked = (state.called == state.came).then_some(Why::Called);
            let cost = (state.since - began).clamp(1e-5, 10.0);
            state.cost = match self.counts.came.load(Ordering::Relaxed) {
                0 => cost,
                _ => state.cost * 0.9 + cost * 0.1,
            };
            self.counts
                .crossing_us
                .fetch_add((cost * 1e6) as u64, Ordering::Relaxed);
            (state.went_for.take(), state.cost)
        };
        {
            let mut hunger = lock(&self.hunger);
            if let Some(page) = went_for
                && hunger.learn(verdict)
            {
                self.pages.in_vain(page);
            }
            hunger.come(now(), cost);
        }
        self.counts.came.fetch_add(1, Ordering::Relaxed);
        let set = now();
        let touched = touches.len();
        self.place.again(touches, &|| self.processors.resume());
        self.changed.notify_all();
        if let Some(trace) = &self.trace {
            let _ = writeln!(
                lock(trace),
                "{read_at:.4} arrive {:?} way_ms={:.1} pages_ms={:.1} set_ms={:.1} again_ms={:.1} touches={touched} changed={}",
                self.me,
                (read_at - clock_read) * 1e3,
                (paged - read_at) * 1e3,
                (set - paged) * 1e3,
                (now() - set) * 1e3,
                changed.len(),
            );
        }
        Ok(())
    }

    /// Has the machine's processors come here and stay while `act` runs.
    fn while_here<T>(&self, act: impl FnOnce() -> T) -> T {
        {
            let mut state = lock(&self.state);
            state.held += 1;
            while !matches!(state.place, Where::Here | Where::Ended) {
                if state.place == Where::There {
                    drop(state);
                    self.call();
                    state = lock(&self.state);
                    if state.place != Where::There {
                        continue;
                    }
                }
                state = self
                    .changed
                    .wait_timeout(state, Duration::from_millis(100))
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .0;
            }
        }
        let done = act();
        lock(&self.state).held -= 1;
        self.changed.notify_all();
        done
    }

    /// Calls the processors here, from the other server.
    fn call(&self) {
        self.counts.called.fetch_add(1, Ordering::Relaxed);
        let stay = self.counts.left.load(Ordering::Relaxed);
        let mut word = [COME; 9];
        word[1..].copy_from_slice(&stay.to_le_bytes());
        let _ = lock(&self.link.call).write_all(&word);
    }

    /// Waits until the machine has ended.
    fn until_ended(&self) {
        let mut state = lock(&self.state);
        while state.place != Where::Ended {
            state = self.wait(state);
        }
    }
}

/// This server's part of the machine, once it has one: what the machine's threads reach it by never keeps it.
type Lying = OnceLock<Weak<Side>>;

/// The machine's memory watched, from before anything is written into it; on two servers once it is spread.
pub struct Laid {
    asked: Option<Asked>,
    /// What the machine is shown beside its memory, and where: the same on both servers.
    shown: Option<(u64, Arc<Mapping>)>,
    pages: Arc<Pages>,
    side: Arc<Lying>,
    threads: Arc<Threads>,
    stop: EventFd,
    watch: JoinHandle<()>,
}

/// Lays the memory of a machine that starts out for two servers.
pub fn lay(guest: &GuestMemoryMmap, ordered: Ordered) -> anyhow::Result<Laid> {
    let Ordered {
        at,
        key,
        home,
        away,
    } = ordered;
    let home = home.context("nobody said how much of the machine is here")?;
    let asked = Asked {
        at,
        key,
        home,
        away,
    };
    lay_as(Who::Home, guest, home, away, Some(asked))
}

fn lay_as(
    me: Who,
    guest: &GuestMemoryMmap,
    home: u64,
    away: u64,
    asked: Option<Asked>,
) -> anyhow::Result<Laid> {
    let pages = Arc::new(Pages::new(me, guest, home, away)?);
    let side = Arc::new(OnceLock::new());
    let stop = EventFd::new(EFD_NONBLOCK)?;
    let watch = {
        let (pages, side, stop) = (pages.clone(), side.clone(), stop.try_clone()?);
        std::thread::Builder::new()
            .name("virtax-wide-memory".into())
            .spawn(move || watches(&pages, &side, &stop))?
    };
    Ok(Laid {
        asked,
        shown: None,
        pages,
        side,
        threads: Arc::default(),
        stop,
        watch,
    })
}

/// Answers whatever waits for a page of the machine's memory that is not here.
fn watches(pages: &Pages, side: &Lying, stop: &EventFd) {
    let Some(faults) = pages.faults() else {
        return;
    };
    let mut waiting = Vec::new();
    let mut stuck = VecDeque::new();
    loop {
        let mut polled = [faults.as_raw_fd(), stop.as_raw_fd()].map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        let patience = if stuck.is_empty() { -1 } else { 1 };
        // SAFETY: polled is a valid array of two pollfd that outlives the call.
        unsafe { libc::poll(polled.as_mut_ptr(), 2, patience) };
        if polled[1].revents != 0 {
            return;
        }
        if polled[0].revents != 0 {
            pages.waiting(&faults, &mut waiting);
        }
        let side = side.get().and_then(Weak::upgrade);
        for fault in waiting.drain(..) {
            let served = match &side {
                Some(side) => side.serve(fault, &mut stuck),
                None => match pages.choose(fault.page, fault.thread, false) {
                    Choice::Take => pages.take(fault.page, false).map_err(Into::into),
                    _ => {
                        pages.wake(fault.page, 1);
                        Ok(())
                    }
                },
            };
            if let (Err(error), Some(side)) = (served, &side) {
                side.fail(&error);
            }
        }
        if let Some(side) = &side
            && let Err(error) = side.unstick(&mut stuck)
        {
            side.fail(&error);
        }
    }
}

/// The devices' server: the one the machine was started on.
struct Home {
    root: Arc<Mutex<pci::Root>>,
    buses: Arc<Buses>,
    serial: Arc<Mutex<serial::Port>>,
}

impl Place for Home {
    fn still(&self) -> anyhow::Result<bool> {
        let mut root = lock(&self.root);
        root.quiesce()?;
        Ok(root.waits())
    }

    fn touches(&self) -> Vec<Touch> {
        Vec::new()
    }

    fn again(&self, touches: Vec<Touch>, go: &dyn Fn()) {
        let none = touches.is_empty();
        {
            let mut root = lock(&self.root);
            // What the processors ask of a device from now on waits for the root, until all of its devices go again.
            if none {
                go();
            }
            root.again();
        }
        for touch in touches {
            let bus = match touch.ports {
                true => &self.buses.ports,
                false => &self.buses.memory,
            };
            bus.write(touch.address, &touch.data);
        }
        lock(&self.root).nudge();
        lock(&self.serial).nudge();
        if !none {
            go();
        }
    }
}

/// What a machine on two servers needs of the one it is started on.
pub struct Machine {
    pub vm: Arc<VmFd>,
    pub processors: Arc<Processors>,
    pub root: Arc<Mutex<pci::Root>>,
    pub buses: Arc<Buses>,
    pub serial: Arc<Mutex<serial::Port>>,
    pub endings: UnboundedSender<Ending>,
    pub size: u64,
}

/// A machine on two servers, as the vmm of its home holds it.
pub struct Wide {
    side: Arc<Side>,
    stop: EventFd,
    cut: Box<dyn Fn() + Send + Sync>,
    running: Vec<JoinHandle<()>>,
    pages: Arc<Pages>,
}

fn spawn(
    name: &str,
    side: &Arc<Side>,
    act: impl FnOnce(&Side) -> anyhow::Result<()> + Send + 'static,
) -> std::io::Result<JoinHandle<()>> {
    let side = side.clone();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            if let Err(error) = act(&side) {
                side.fail(&error);
            }
        })
}

/// What the machine asks of its devices from the server it lends from.
const READ: u8 = 0;
const WRITE: u8 = 1;
const END: u8 = 2;
/// What its home says to that server.
const COME: u8 = 1;
const CLOCK: u8 = 2;
const DONE: u8 = 0;
/// How far two servers' clocks may drift apart in a second: as fast as Linux lets one be corrected.
const DRIFT: f64 = 5e-4;

impl Laid {
    pub fn threads(&self) -> Arc<Threads> {
        self.threads.clone()
    }

    /// The machine is shown `mapping` at `at`, which it only reads.
    pub fn shows(&mut self, at: u64, mapping: Arc<Mapping>) {
        self.shown = Some((at, mapping));
    }

    /// Spreads the machine, its processors made and standing still here, over the server that was asked.
    pub fn spread(self, kvm: &Kvm, machine: Machine) -> anyhow::Result<Wide> {
        let asked = self
            .asked
            .context("nobody asked for a machine on two servers")?;
        let vcpus = machine.processors.vcpus();
        let first = vcpus.first().context("the machine has no processor")?;
        let mine = carried::msrs(kvm, &lock(first), None)?;
        let mut hello = Out::default();
        hello
            .word(link::SPOKEN)
            .long(machine.size)
            .long(asked.home)
            .long(asked.away)
            .words(&mine)
            .word(vcpus.len() as u32);
        for vcpu in vcpus {
            hello.bytes(&carried::shown(&lock(vcpu))?);
        }
        let shown = self.shown.as_ref();
        hello
            .long(shown.map_or(0, |(at, _)| *at))
            .long(shown.map_or(0, |(_, mapping)| mapping.bytes()));
        let (link, answer) = Link::ask(asked.at, asked.key, &hello)?;
        if let Some((_, mapping)) = shown {
            let sent = mapping.send(&link.cross);
            sent.context("cannot show the machine's assets on the other server")?;
        }
        let theirs = In(&answer).words()?;
        if theirs != mine {
            tracing::warn!(
                here = mine.len(),
                there = theirs.len(),
                "the lending server's KVM takes fewer of the machine's MSRs: the rest stay as they start"
            );
        }
        let (ahead, answered) = link::ahead(&link.cross, true)?;
        let carrier = Carrier::new(theirs, &lock(first))?;
        let wakers = lock(&machine.root).wakers()?;
        let (serial, buses, endings) = (
            machine.serial.clone(),
            machine.buses.clone(),
            machine.endings.clone(),
        );
        let place = Home {
            root: machine.root,
            buses: machine.buses,
            serial: machine.serial,
        };
        let cut = link.cutter()?;
        let side = Arc::new(Side {
            me: Who::Home,
            pages: self.pages.clone(),
            vm: machine.vm,
            carrier,
            processors: machine.processors,
            threads: self.threads,
            link,
            ahead: AtomicU64::new(ahead.to_bits()),
            left_at: Mutex::default(),
            place: Box::new(place),
            state: Mutex::new(State::new(Where::Here)),
            changed: Condvar::new(),
            crossing: Mutex::new(()),
            serving: Mutex::new(()),
            hunger: Mutex::default(),
            counts: Counts::default(),
            trace: trace(),
            endings: machine.endings,
        });
        let _ = self.side.set(Arc::downgrade(&side));
        tracing::info!(
            at = %asked.at,
            answers_us = (answered * 1e6) as u64,
            memory_mib = machine.size >> 20,
            home_mib = asked.home >> 20,
            away_mib = asked.away >> 20,
            seals = self.pages.seals(),
            "the machine is spread over two servers"
        );
        let touch = lock(&side.link.touch).try_clone()?;
        let running = vec![
            self.watch,
            spawn("virtax-wide-leave", &side, Side::leaves)?,
            spawn("virtax-wide-arrive", &side, Side::arrives)?,
            spawn("virtax-wide-give", &side, Side::gives)?,
            spawn("virtax-wide-touch", &side, move |side| {
                answers_touches(side, &touch, &buses, &serial, &endings)
            })?,
            spawn("virtax-wide-call", &side, move |side| {
                calls(side, &wakers);
                Ok(())
            })?,
            spawn("virtax-wide-clock", &side, move |side| {
                clocks(side, (now(), ahead, answered / 2.0))
            })?,
            spawn("virtax-wide-say", &side, |side| {
                says(side);
                Ok(())
            })?,
        ];
        Ok(Wide {
            side,
            stop: self.stop,
            cut: Box::new(cut),
            running,
            pages: self.pages,
        })
    }
}

/// Answers what the machine reads of its devices while its processors are away, and takes what touches none of its
/// memory and raises no interrupt: what it writes to a serial port it polls.
fn answers_touches(
    side: &Side,
    mut touch: &std::net::TcpStream,
    buses: &Buses,
    serial: &Mutex<serial::Port>,
    endings: &UnboundedSender<Ending>,
) -> anyhow::Result<()> {
    let mut head = [0; 16];
    loop {
        touch
            .read_exact(&mut head)
            .context("the other server is gone")?;
        let (what, ports) = (head[0], head[1] != 0);
        let length = usize::from(u16::from_le_bytes([head[2], head[3]]));
        let address = u64::from_le_bytes(head[8..16].try_into()?);
        let bus = match ports {
            true => &buses.ports,
            false => &buses.memory,
        };
        let mut data = vec![0; length];
        side.counts.touched.fetch_add(1, Ordering::Relaxed);
        match what {
            READ => {
                bus.read(address, &mut data);
                touch.write_all(&data)?;
            }
            WRITE => {
                touch.read_exact(&mut data)?;
                let quiet = lock(serial).quiet();
                if quiet {
                    bus.write(address, &data);
                }
                touch.write_all(&[u8::from(quiet)])?;
            }
            END => {
                touch.read_exact(&mut data)?;
                let ending = match address {
                    0 => Ending::PowerOff,
                    1 => Ending::Reset,
                    _ => Ending::Crash(String::from_utf8_lossy(&data).into_owned()),
                };
                let _ = endings.send(ending);
            }
            other => anyhow::bail!("the other server asks for something unknown ({other})"),
        }
    }
}

/// Calls the processors home while they are away and something comes in for the machine: a packet on a tap of its, or
/// a word on its vsock.
fn calls(side: &Side, wakers: &[OwnedFd]) {
    let mut polled: Vec<_> = wakers
        .iter()
        .map(|waker| libc::pollfd {
            fd: waker.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    loop {
        let undone = {
            let mut state = lock(&side.state);
            loop {
                match state.place {
                    Where::Ended => return,
                    Where::There => break std::mem::take(&mut state.undone),
                    _ => state = side.wait(state),
                }
            }
        };
        // SAFETY: polled is a valid array of its length that outlives the call.
        let ready = unsafe {
            let patience = if undone { 0 } else { 2 };
            libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, patience)
        };
        if !undone && ready <= 0 || lock(&side.state).place != Where::There {
            continue;
        }
        side.call();
        let mut state = lock(&side.state);
        while state.place == Where::There {
            state = side.wait(state);
        }
    }
}

/// Waits a second; whether the machine still lives then.
fn lives(side: &Side) -> bool {
    let state = lock(&side.state);
    let (state, _) = side
        .changed
        .wait_timeout_while(state, Duration::from_secs(1), |state| {
            state.place != Where::Ended
        })
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state.place != Where::Ended
}

/// Compares the two servers' clocks every second, for as long as the machine lives: they drift apart. `first` is when
/// they were compared as it started, how far ahead the other was, and how unsure that is.
fn clocks(side: &Side, first: (f64, f64, f64)) -> anyhow::Result<()> {
    let mut answers = lock(&side.link.call).try_clone()?;
    let mut seen = VecDeque::from([first]);
    while lives(side) {
        let asked = {
            let mut call = lock(&side.link.call);
            let asked = now();
            call.write_all(&[CLOCK; 9])
                .context("the other server is gone")?;
            asked
        };
        let mut theirs = [0; 8];
        answers
            .read_exact(&mut theirs)
            .context("the other server is gone")?;
        let back = now();
        let half = (back - asked) / 2.0;
        seen.push_back((back, f64::from_le_bytes(theirs) - asked - half, half));
        if seen.len() > 16 {
            seen.pop_front();
        }
        // The quicker the answer the surer it is, and the older the less.
        let unsure = |&(when, _, half): &(f64, f64, f64)| half + (back - when) * DRIFT;
        if let Some((_, ahead, _)) = seen
            .iter()
            .min_by(|one, other| unsure(one).total_cmp(&unsure(other)))
        {
            side.ahead.store(ahead.to_bits(), Ordering::Relaxed);
        }
    }
    Ok(())
}

/// Says once a second how the machine lies on its two servers, while that changes.
fn says(side: &Side) {
    let into = std::env::var_os("VIRTAX_WIDE_SAID").map(std::path::PathBuf::from);
    let began = now();
    let mut last = 0;
    while lives(side) {
        last = say(side, began, last, into.as_deref());
    }
    say(side, began, 0, into.as_deref());
}

fn say(side: &Side, began: f64, last: u64, into: Option<&std::path::Path>) -> u64 {
    let (home, away, all, both) = side.pages.counts();
    let count = |count: &AtomicU64| count.load(Ordering::Relaxed);
    let counts = &side.counts;
    let came = count(&counts.came);
    let crossings = count(&counts.left) + came;
    let at_home = lock(&side.state).place != Where::There;
    let line = format!(
        "{{\"s\":{:.1},\"at\":\"{}\",\"crossings\":{crossings},\"home_mib\":{},\"away_mib\":{},\"machine_mib\":{},\"pages_on_both\":{both},\"sealed\":{},\"brought\":{},\"given\":{},\"sent_kib\":{},\"called\":{},\"touched\":{},\"crossing_ms\":{:.2}}}",
        now() - began,
        if at_home { "home" } else { "away" },
        home * 2,
        away * 2,
        all * 2,
        side.pages.sealed(),
        count(&counts.brought),
        count(&counts.given),
        count(&counts.sent) >> 10,
        count(&counts.called),
        count(&counts.touched),
        count(&counts.crossing_us) as f64 / 1e3 / (came.max(1) as f64),
    );
    if let Some(path) = into
        && let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        let _ = writeln!(file, "{line}");
    }
    if crossings != last {
        tracing::info!(wide = %line, "a machine on two servers");
    }
    crossings
}

impl Wide {
    /// Has the machine's processors at home while `act` runs, such as what raises an interrupt.
    pub fn at_home<T>(&self, act: impl FnOnce() -> T) -> T {
        self.side.while_here(act)
    }

    /// Has the machine's processors come home and stay until [`Wide::release`].
    pub fn hold(&self) {
        self.side.while_here(|| lock(&self.side.state).held += 1);
        // Processors that came just now are set going before this returns, and not after they are paused.
        drop(lock(&self.side.crossing));
    }

    /// Lets them go again.
    pub fn release(&self) {
        let mut state = lock(&self.side.state);
        state.held = state.held.saturating_sub(1);
        drop(state);
        self.side.changed.notify_all();
    }
}

impl Drop for Wide {
    fn drop(&mut self) {
        lock(&self.side.state).place = Where::Ended;
        self.side.changed.notify_all();
        if self.side.me == Who::Home {
            let _ = lock(&self.side.link.call).write_all(&[DONE; 9]);
        }
        (self.cut)();
        let _ = self.stop.write(1);
        for running in self.running.drain(..) {
            let _ = running.join();
        }
        // What still waits for a page of the other server's goes on, so that its thread can end.
        self.pages.let_go();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    #[test]
    fn only_a_machine_larger_than_what_is_left_borrows() {
        let read = |said: &str| Offer::read(said, Key::default());
        let offer = read("10.0.0.2:7404,4096").unwrap();
        let home = |gib: u64| offer.home(gib * GIB, 3 * GIB);
        assert_eq!(home(3).unwrap(), None);
        assert_eq!(home(6).unwrap(), Some(3 * GIB));
        assert_eq!(home(7).unwrap(), Some(3 * GIB));
        let refused = home(8).unwrap_err().to_string();
        assert!(refused.contains("8192 MiB"), "{refused}");
        let capped = |own: &str, gib: u64| {
            let offer = read(&format!("10.0.0.2:7404,4096,{own}")).unwrap();
            offer
                .home(gib * GIB, 3 * GIB)
                .unwrap()
                .map(|home| home / GIB)
        };
        assert_eq!(capped("2048", 2), None);
        assert_eq!(capped("2048", 3), Some(2), "no more than it may give");
        assert_eq!(capped("9216", 4), Some(3), "no more than it has");
        for unread in ["10.0.0.2,4096", "10.0.0.2:7404", "10.0.0.2:7404,1,2,3"] {
            assert!(read(unread).is_err());
        }
    }

    #[test]
    fn a_server_keeps_memory_for_itself_and_more_of_it_for_a_larger_machine() {
        let says = |total: u64, available: u64, memory: u64| {
            let meminfo =
                format!("MemTotal: {total} kB\nMemFree: 1 kB\nMemAvailable: {available} kB\n");
            left(&meminfo, memory)
        };
        let whole = |bytes: u64| bytes / pages::CHUNK as u64 * pages::CHUNK as u64;
        let own = pages::beside(6 * GIB);
        assert_eq!(
            says(8 << 20, 7 << 20, 6 * GIB),
            Some(whole(7 * GIB - GIB / 4 - own))
        );
        assert_eq!(
            says(2 << 20, 1 << 20, 6 * GIB),
            Some(whole(GIB - KEPT - own))
        );
        assert_eq!(says(2 << 20, 1024, 6 * GIB), Some(0));
        assert_eq!(left("MemTotal: 1 kB\n", GIB), None);
        // Measured beside a server's part: 200 MiB for a machine of 1500 MiB, 410 for one of 6000, and 660 for one of
        // 34304 that kept few of the other server's pages.
        let mib = |memory: u64| pages::beside(memory << 20) >> 20;
        assert!((200..280).contains(&mib(1500)), "{}", mib(1500));
        assert!((410..480).contains(&mib(6000)), "{}", mib(6000));
        assert!((660..1024).contains(&mib(34304)), "{}", mib(34304));
    }
}
