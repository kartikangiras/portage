//! The machine's home: the server it was started on, which has its devices and knows of all the others.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::Context;
use kvm_ioctls::{Kvm, VmFd};
use tokio::sync::mpsc::UnboundedSender;
use vmm_sys_util::eventfd::EventFd;

use super::carried::{self, Carrier};
use super::link::{self, In, Link, Out, now};
use super::pages::{HOME, LENDS, PAGE, Pages, Place};
use super::side::{
    self, Beside, CLOCK, Counts, DONE, Line, Side, State, Touch, Trouble, Where, attend, spawn,
};
use super::{Laid, lock};
use crate::assets::Mapping;
use crate::fitting::Lends;
use crate::proof::Key;
use crate::vm::vcpu::{Buses, Processors};
use crate::vm::{Ending, pci, serial};

/// How often a server that lends is asked what time it is, and how long it may take to say unless [`super::patience`] says
/// otherwise: one that does not is gone. That it is not, and only slow, costs what it had, which comes from the disk then;
/// it is asked again as any other.
const ASKS: f64 = 0.5;
const ANSWERS: Duration = Duration::from_millis(1500);
/// How often a server that was lost is asked whether it lends again, in seconds, and how often what lies on the disk is
/// looked through for what one could have.
const SEEKS: f64 = 1.0;
/// How long the servers that lend may take to be there when a machine is to grow onto them, in seconds.
const GROWS: f64 = 15.0;
/// How far two servers' clocks may drift apart in a second: as fast as Linux lets one be corrected.
const DRIFT: f64 = 5e-4;

/// What a machine on several servers needs of the one it is started on.
pub struct Machine {
    pub vm: Arc<VmFd>,
    pub processors: Arc<Processors>,
    pub root: Arc<Mutex<pci::Root>>,
    pub buses: Arc<Buses>,
    pub serial: Arc<Mutex<serial::Port>>,
    pub endings: UnboundedSender<Ending>,
    /// How large it starts, and how much it may grow by, in bytes.
    pub size: u64,
    pub more: u64,
}

/// The machine's devices.
struct Devices {
    root: Arc<Mutex<pci::Root>>,
    buses: Arc<Buses>,
    serial: Arc<Mutex<serial::Port>>,
    endings: UnboundedSender<Ending>,
}

impl Beside for Arc<Devices> {
    fn still(&self) -> anyhow::Result<bool> {
        let mut root = lock(&self.root);
        root.quiesce()?;
        lock(&self.serial).hold();
        Ok(root.waits())
    }

    fn touches(&self) -> Vec<Touch> {
        Vec::new()
    }

    fn wrote(&self, _pages: &Pages) -> anyhow::Result<Vec<u32>> {
        Ok(Vec::new())
    }

    fn heard(&self) -> anyhow::Result<()> {
        Ok(())
    }

    fn undo(&self) -> anyhow::Result<()> {
        lock(&self.serial).undo()
    }

    fn again(&self, touches: Vec<Touch>, go: &dyn Fn()) {
        lock(&self.serial).release();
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

/// What the servers that lend are told of the machine, as it needs them and when one of them comes back.
struct Hello {
    size: u64,
    more: u64,
    key: Key,
    lends: Vec<Lends>,
    /// The MSRs that this server's KVM reads and takes, and how fast the machine's processors count.
    mine: Vec<u32>,
    hertz: f64,
    /// What each processor shows of itself.
    cpus: Vec<Vec<u8>>,
    /// What the machine is shown beside its memory, and where.
    shown: Option<(u64, Arc<Mapping>)>,
    /// Whether the disk here has what the others hold, and how much a server may have that it does not, in bytes.
    kept: bool,
    behind: u64,
    /// Whether the machine was told not to halt, as it must not on some servers.
    never_halts: bool,
}

impl Hello {
    fn place(at: usize) -> Place {
        LENDS + at as Place
    }

    /// Has the `at`th server lend to the machine: the line to it, once it is ready.
    fn ask(&self, at: usize, patience: Duration) -> anyhow::Result<Arc<Line>> {
        let (place, lends) = (Self::place(at), &self.lends[at]);
        let mut hello = Out::default();
        hello
            .word(link::SPOKEN)
            .long(self.size)
            .long(self.more)
            .word(u32::from(place))
            .word(self.lends.len() as u32)
            .long(lends.memory)
            .word(u32::from(self.kept))
            .long(self.behind)
            .word(u32::from(self.never_halts))
            .words(&self.mine)
            .word(self.cpus.len() as u32);
        for cpu in &self.cpus {
            hello.bytes(cpu);
        }
        let shown = self.shown.as_ref();
        hello
            .long(shown.map_or(0, |(at, _)| *at))
            .long(shown.map_or(0, |(_, mapping)| mapping.bytes()));
        let (link, answer) = Link::ask(lends.at, self.key, &hello, patience)?;
        if let Some((_, mapping)) = shown {
            let sent = mapping.send(&link.cross);
            sent.context("cannot show the machine's assets on the other server")?;
        }
        let theirs = In(&answer).words()?;
        if theirs != self.mine {
            tracing::warn!(
                here = self.mine.len(),
                there = theirs.len(),
                "the lending server's KVM takes fewer of the machine's MSRs: the rest stay as they start"
            );
        }
        let (ahead, answered) = link::ahead(&link.cross, true)?;
        tracing::info!(
            at = %lends.at,
            place,
            answers_us = (answered * 1e6) as u64,
            away_mib = lends.memory >> 20,
            kept = self.kept,
            "a server lends to the machine"
        );
        Line::new(place, link, Carrier::of(theirs, self.hertz), ahead)
    }
}

/// What the machine's home knows of it beside what every server does.
pub struct Home {
    hello: Hello,
    devices: Arc<Devices>,
    /// How much of the machine is here at most.
    room: u64,
    /// How large the machine is now, and whether it takes the servers that lend.
    size: AtomicU64,
    wanted: AtomicBool,
    /// Why the last one that was asked and does not lend does not.
    refused: Mutex<Option<String>>,
}

/// A machine that may live on several servers, as the vmm of each of them holds it.
pub struct Wide {
    pub side: Arc<Side>,
    pub home: Option<Arc<Home>>,
    pub stop: EventFd,
    pub watch: Option<JoinHandle<()>>,
}

impl Laid {
    /// Has the machine, its processors made and standing still here, live on the servers that were asked, if it is too
    /// large for this one.
    pub fn spread(self, kvm: &Kvm, machine: Machine) -> anyhow::Result<Wide> {
        let vcpus = machine.processors.vcpus();
        let (mine, hertz) = {
            let first = vcpus.first().context("the machine has no processor")?;
            let first = lock(first);
            (carried::msrs(kvm, &first, None)?, carried::hertz(&first)?)
        };
        let cpus = vcpus.iter().map(|vcpu| carried::shown(&lock(vcpu)));
        let hello = Hello {
            size: machine.size,
            more: machine.more,
            key: self.key,
            lends: self.lends,
            mine,
            hertz,
            cpus: cpus.collect::<anyhow::Result<_>>()?,
            shown: self.shown,
            kept: self.keeper.is_some(),
            behind: super::behind(machine.size + machine.more),
            never_halts: carried::halts_stay_behind(),
        };
        let wanted = machine.size > self.home;
        let asked = if wanted { hello.lends.len() } else { 0 };
        let lines = (0..asked).map(|at| hello.ask(at, link::PATIENCE));
        let lines = lines.collect::<anyhow::Result<Vec<_>>>()?;
        for (line, lends) in lines.iter().zip(&hello.lends) {
            self.pages.opened(line.with, lends.memory)?;
        }
        let wakers = lock(&machine.root).wakers()?;
        let devices = Arc::new(Devices {
            root: machine.root,
            buses: machine.buses,
            serial: machine.serial,
            endings: machine.endings.clone(),
        });
        let side = Arc::new(Side {
            me: HOME,
            pages: self.pages,
            vm: machine.vm,
            processors: machine.processors,
            threads: self.threads,
            lines: Mutex::new(lines.clone()),
            keeper: self.keeper,
            left_at: Mutex::default(),
            beside: Box::new(devices.clone()),
            state: Mutex::new(State::new(Where::Here)),
            changed: Condvar::new(),
            crossing: Mutex::new(()),
            serving: Mutex::new(()),
            hunger: Mutex::default(),
            took: Mutex::default(),
            needed: Mutex::default(),
            needs: Condvar::new(),
            ahead: Mutex::default(),
            aheads: Condvar::new(),
            counts: Counts::default(),
            trace: side::trace(),
            endings: machine.endings,
            running: Mutex::default(),
        });
        let _ = self.side.set(Arc::downgrade(&side));
        let home = Arc::new(Home {
            hello,
            devices,
            room: self.home,
            size: AtomicU64::new(machine.size),
            wanted: AtomicBool::new(wanted),
            refused: Mutex::default(),
        });
        // From here on whatever goes wrong ends the machine's threads, too.
        let wide = Wide {
            side: side.clone(),
            home: Some(home.clone()),
            stop: self.stop,
            watch: Some(self.watch),
        };
        for line in &lines {
            attends(&side, line, &home.devices)?;
        }
        spawn("portage-leave", &side, |side| side.leaves())?;
        spawn("portage-tend", &side, |side| side.tends())?;
        spawn("portage-ahead", &side, |side| side.goes_ahead())?;
        spawn("portage-call", &side, move |side| {
            calls(side, &wakers);
            Ok(())
        })?;
        {
            let home = home.clone();
            spawn("portage-say", &side, move |side| {
                says(side, &home);
                Ok(())
            })?;
        }
        spawn("portage-seek", &side, move |side| seeks(side, &home))?;
        tracing::info!(
            servers = lines.len() + 1,
            mib = machine.size >> 20,
            most_mib = (machine.size + machine.more) >> 20,
            home_mib = self.home >> 20,
            kept = side.keeper.is_some(),
            seals = side.pages.seals(),
            "a machine that can live on several servers"
        );
        Ok(wide)
    }
}

/// Has what comes over `line` attended to, for as long as its server is there.
fn attends(side: &Arc<Side>, line: &Arc<Line>, devices: &Arc<Devices>) -> anyhow::Result<()> {
    attend("portage-arrive", side, line, Side::arrives)?;
    attend("portage-give", side, line, Side::gives)?;
    attend("portage-take", side, line, Side::takes)?;
    attend("portage-clock", side, line, clocks)?;
    let devices = devices.clone();
    attend("portage-touch", side, line, move |side, line| {
        touches(side, line, &devices)
    })?;
    Ok(())
}

/// Asks the servers that the machine takes and that are not there whether they lend, again or for the first time, and gives
/// those that do what lies on the disk.
fn seeks(side: &Arc<Side>, home: &Home) -> anyhow::Result<()> {
    let hello = &home.hello;
    while side.lives(SEEKS) {
        if !home.wanted.load(Ordering::Relaxed) {
            continue;
        }
        for at in 0..hello.lends.len() {
            if side.line(Hello::place(at)).is_some() || side.ended() {
                continue;
            }
            match hello.ask(at, link::AGAIN) {
                Ok(line) => {
                    let _crossing = lock(&side.crossing);
                    let _serving = lock(&side.serving);
                    side.pages.opened(line.with, hello.lends[at].memory)?;
                    lock(&side.lines).push(line.clone());
                    attends(side, &line, &home.devices)?;
                }
                Err(error) => {
                    let error = format!("{error:#}");
                    tracing::debug!(at = %hello.lends[at].at, error, "a server does not lend yet");
                    *lock(&home.refused) = Some(error);
                }
            }
        }
        let lines = lock(&side.lines).clone();
        for line in &lines {
            if let Err(trouble) = fills(side, line) {
                side.bear(trouble)?;
            }
        }
    }
    Ok(())
}

/// Gives the server of `line` what of the disk's memory it has room for.
fn fills(side: &Side, line: &Arc<Line>) -> Result<(), Trouble> {
    if side.pages.counts().disk == 0 {
        return Ok(());
    }
    let (began, before) = (now(), side.counts.filled.load(Ordering::Relaxed));
    let mut after = 0;
    while let Some(on) = side.fill(line, after)? {
        // The processors are there: later.
        if on == after && !side.lives(0.01) {
            return Ok(());
        }
        after = on;
    }
    while side.fill_here(line)? {}
    let filled = side.counts.filled.load(Ordering::Relaxed) - before;
    if filled > 0 {
        tracing::info!(
            server = line.with,
            mib = filled >> 8,
            seconds = now() - began,
            "a server has what lay on the disk of the machine"
        );
    }
    Ok(())
}

/// What the machine asks of its devices from a server that lends.
pub const READ: u8 = 0;
pub const WRITE: u8 = 1;
pub const END: u8 = 2;

/// Answers what the machine reads of its devices while its processors are away, and takes what touches none of its
/// memory and raises no interrupt: what it writes to a serial port it polls.
fn touches(side: &Side, line: &Arc<Line>, devices: &Devices) -> Result<(), Trouble> {
    let touch = lock(&line.link.touch).try_clone()?;
    loop {
        if let Err(error) = answers(side, &touch, devices) {
            return Err(line.lost(error));
        }
    }
}

fn answers(side: &Side, mut touch: &std::net::TcpStream, devices: &Devices) -> anyhow::Result<()> {
    let mut head = [0; 16];
    touch
        .read_exact(&mut head)
        .context("the other server is gone")?;
    let (what, ports) = (head[0], head[1] != 0);
    let length = usize::from(u16::from_le_bytes([head[2], head[3]]));
    let address = u64::from_le_bytes(head[8..16].try_into()?);
    let bus = match ports {
        true => &devices.buses.ports,
        false => &devices.buses.memory,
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
            let quiet = lock(&devices.serial).quiet();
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
                // It is that server's KVM that failed: here the machine may well go on.
                _ => anyhow::bail!(
                    "the machine crashed there: {}",
                    String::from_utf8_lossy(&data)
                ),
            };
            let _ = devices.endings.send(ending);
        }
        other => anyhow::bail!("the other server asks for something unknown ({other})"),
    }
    Ok(())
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
    let away = |side: &Side| matches!(lock(&side.state).place, Where::There(_));
    loop {
        let undone = {
            let mut state = lock(&side.state);
            loop {
                match state.place {
                    Where::Ended => return,
                    Where::There(_) => break std::mem::take(&mut state.undone),
                    _ => state = side.wait(state),
                }
            }
        };
        // SAFETY: polled is a valid array of its length that outlives the call.
        let ready = unsafe {
            let patience = if undone { 0 } else { 2 };
            libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, patience)
        };
        if !undone && ready <= 0 || !away(side) {
            continue;
        }
        side.call();
        let mut state = lock(&side.state);
        while matches!(state.place, Where::There(_)) {
            state = side.wait(state);
        }
    }
}

/// Compares the two servers' clocks for as long as both are there: they drift apart. It shows, too, that the other one is.
fn clocks(side: &Side, line: &Arc<Line>) -> Result<(), Trouble> {
    let mut answers = lock(&line.link.call).try_clone()?;
    answers.set_read_timeout(Some(super::patience().unwrap_or(ANSWERS)))?;
    let mut seen = VecDeque::from([(now(), line.ahead(), 1e-3)]);
    while side.lives(ASKS) {
        let lost = |error: std::io::Error| {
            line.lost(anyhow::Error::from(error).context("the other server does not answer"))
        };
        let asked = {
            let mut call = lock(&line.link.call);
            let asked = now();
            call.write_all(&[CLOCK; 9]).map_err(lost)?;
            asked
        };
        let mut theirs = [0; 8];
        answers.read_exact(&mut theirs).map_err(lost)?;
        let back = now();
        let half = (back - asked) / 2.0;
        seen.push_back((back, f64::from_le_bytes(theirs) - asked - half, half));
        if seen.len() > 32 {
            seen.pop_front();
        }
        // The quicker the answer the surer it is, and the older the less.
        let unsure = |&(when, _, half): &(f64, f64, f64)| half + (back - when) * DRIFT;
        if let Some((_, ahead, _)) = seen
            .iter()
            .min_by(|one, other| unsure(one).total_cmp(&unsure(other)))
        {
            line.ahead.store(ahead.to_bits(), Ordering::Relaxed);
        }
    }
    Ok(())
}

/// Says once a second how the machine lies on its servers: into the file that `VIRTAX_PORTAGE_SAID` names, and to the log
/// while that changes. `VIRTAX_PORTAGE_MAP` has the file say of so many equal parts of the memory whose each is, too, and
/// that more often.
fn says(side: &Side, home: &Home) {
    let into = std::env::var_os("VIRTAX_PORTAGE_SAID").map(std::path::PathBuf::from);
    let parts = std::env::var("VIRTAX_PORTAGE_MAP").ok();
    let parts = parts.and_then(|parts| parts.parse().ok()).unwrap_or(0);
    let often = if parts > 0 { 0.2 } else { 1.0 };
    let began = now();
    let mut last = Said {
        at: began,
        ..Said::default()
    };
    let mut lives = true;
    while lives {
        lives = side.lives(often);
        last = say(
            side,
            home,
            began,
            &last,
            into.as_deref().map(|path| (path, parts)),
        );
    }
}

/// What was said last.
#[derive(Default)]
struct Said {
    at: f64,
    /// How long the processors had been at home until then.
    stayed: f64,
    changed: u64,
}

fn say(
    side: &Side,
    home: &Home,
    began: f64,
    last: &Said,
    into: Option<(&std::path::Path, usize)>,
) -> Said {
    let pages = side.pages.counts();
    let count = |count: &AtomicU64| count.load(Ordering::Relaxed);
    let counts = &side.counts;
    let came = count(&counts.came);
    let (lost, back) = (count(&counts.lost), count(&counts.back));
    let crossings = count(&counts.left) + came;
    let at = now();
    let (place, stayed) = {
        let state = lock(&side.state);
        let before = count(&counts.stayed_us) as f64 / 1e6;
        match state.place {
            Where::There(place) => (place, before),
            _ => (HOME, before + at - state.since),
        }
    };
    let here = ((stayed - last.stayed) / (at - last.at).max(1e-9)).clamp(0.0, 1.0);
    let mib = |pages: u32| pages >> 8;
    let lent = pages.lent.iter().map(|(with, held)| {
        let there = side.line(*with).is_some();
        format!(
            "{{\"server\":{with},\"mib\":{},\"there\":{there}}}",
            mib(*held)
        )
    });
    let lent = lent.collect::<Vec<_>>().join(",");
    let away: u32 = pages.lent.iter().map(|(_, held)| held).sum();
    let line = format!(
        "{{\"s\":{:.1},\"at\":\"{}\",\"server\":{place},\"of_the_time_home\":{here:.2},\"crossings\":{crossings},\"home_mib\":{},\"away_mib\":{},\"disk_mib\":{},\"machine_mib\":{},\"most_mib\":{},\"lent\":[{lent}],\"pages_on_both\":{},\"sealed\":{},\"brought\":{},\"given\":{},\"sent_kib\":{},\"called\":{},\"touched\":{},\"crossing_ms\":{:.2},\"kept_mib\":{},\"lost\":{lost},\"back\":{back},\"filled_mib\":{},\"came_home\":{},\"settled\":{},\"from_disk\":{},\"ahead\":{}",
        at - began,
        if place == HOME { "home" } else { "away" },
        mib(pages.home),
        mib(away),
        mib(pages.disk),
        home.size.load(Ordering::Relaxed) >> 20,
        mib(pages.all),
        pages.both,
        pages.sealed,
        count(&counts.brought),
        count(&counts.given),
        count(&counts.sent) >> 10,
        count(&counts.called),
        count(&counts.touched),
        count(&counts.crossing_us) as f64 / 1e3 / (came.max(1) as f64),
        side.keeper
            .as_ref()
            .map_or(0, |keeper| keeper.written() >> 8),
        count(&counts.filled) >> 8,
        count(&counts.home),
        count(&counts.settled),
        count(&counts.read),
        count(&counts.ahead),
    );
    if let Some((path, parts)) = into
        && let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        let map = match parts {
            0 => String::new(),
            parts => format!(",\"map\":\"{}\"", side.pages.map(parts)),
        };
        let _ = writeln!(file, "{line}{map}}}");
    }
    let changed = crossings + lost + count(&counts.filled) + u64::from(pages.disk);
    if changed != last.changed {
        tracing::info!(wide = %format!("{line}}}"), "a machine on several servers");
    }
    Said {
        at,
        stayed,
        changed,
    }
}

impl Wide {
    /// Has the machine's processors at home while `act` runs, such as what raises an interrupt.
    pub fn at_home<T>(&self, act: impl FnOnce() -> T) -> T {
        self.side.while_here(act)
    }

    /// Has the machine's processors come home and stay until [`Wide::release`].
    pub fn hold(&self) {
        self.side.while_here(|| self.side.hold(true));
        // Processors that came just now are set going before this returns, and not after they are paused.
        drop(lock(&self.side.crossing));
    }

    /// Lets them go again.
    pub fn release(&self) {
        self.side.hold(false);
    }

    /// How many bytes of the machine lie here, and how many elsewhere.
    pub fn lies(&self) -> (u64, u64) {
        let pages = self.side.pages.counts();
        let lent: u32 = pages.lent.iter().map(|(_, held)| held).sum();
        let bytes = |pages: u32| u64::from(pages) * PAGE as u64;
        (bytes(pages.home), bytes(pages.disk + lent))
    }

    /// Has room for the machine to have `size` bytes from now on, which has `now` of them: here, or on the servers that
    /// lend, which are asked now if they were not before.
    pub fn grow(&self, now: u64, size: u64) -> anyhow::Result<()> {
        let (side, home) = (&self.side, self.home.as_ref());
        let home = home.context("this server only lends to the machine")?;
        let (here, elsewhere) = self.lies();
        anyhow::ensure!(
            size >= now || elsewhere == 0,
            "a machine that lives on several servers does not shrink"
        );
        let most = home.hello.size + home.hello.more;
        let several = home.hello.lends.len() > 1;
        let room = super::holds(here, taken(), most, several, home.room)?;
        side.pages.has_room(room);
        if size > room {
            lock(&home.refused).take();
            home.wanted.store(true, Ordering::Relaxed);
            let until = link::now() + GROWS;
            while side.pages.room() < size && link::now() < until && side.lives(0.05) {}
        }
        let room = side.pages.room();
        if size > room {
            let why = lock(&home.refused).take();
            anyhow::bail!(
                "the machine is to have {} MiB, and its servers have room for {}{}",
                size >> 20,
                room >> 20,
                why.map_or_else(String::new, |why| format!(": {why}"))
            );
        }
        home.size.store(size, Ordering::Relaxed);
        Ok(())
    }
}

/// How much memory this vmm has for itself, in bytes.
fn taken() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("RssAnon:"));
    let kib = line.and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok());
    kib.unwrap_or(0) << 10
}

impl Drop for Wide {
    fn drop(&mut self) {
        let side = &self.side;
        side.end();
        for line in lock(&side.lines).iter() {
            if side.me == HOME {
                let _ = lock(&line.link.call).write_all(&[DONE; 9]);
            }
            line.cut();
        }
        let _ = self.stop.write(1);
        if let Some(watch) = self.watch.take() {
            let _ = watch.join();
        }
        // What still waits for a page of another server's goes on, so that its thread can end: one of those here may be among it.
        side.pages.let_go();
        loop {
            // One of them may just have started another.
            let running = std::mem::take(&mut *lock(&side.running));
            if running.is_empty() {
                break;
            }
            for running in running {
                let _ = running.join();
            }
            for line in lock(&side.lines).iter() {
                line.cut();
            }
        }
    }
}

/// The address of a server that lends and how much, as `ADDRESS:PORT,MIB`.
pub fn lends(said: &str) -> Option<Lends> {
    let (at, mib) = said.split_once(',')?;
    Some(Lends {
        at: at.parse::<SocketAddr>().ok()?,
        memory: mib.parse::<u64>().ok()?.checked_mul(1 << 20)?,
    })
}
