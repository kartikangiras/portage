//! The server that lends its memory and its processors to a machine of another's.
//!
//! It has the machine's memory laid out as its home does, the same processors, and none of its devices: what the
//! machine asks of one goes home, and most of it takes the processors along. What the machine writes into this server's
//! own memory goes home as the processors do, for the home's disk, so that this server can be lost at any time. KVM notes
//! what that is, and they go home for it before it is too much, or after some time.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::Duration;

use anyhow::Context;
use kvm_bindings::{
    KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2, KVM_DIRTY_LOG_MANUAL_PROTECT_ENABLE, kvm_enable_cap,
};
use kvm_ioctls::{Kvm, VcpuFd, VmFd};

use vm_memory::{GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};

use super::carried::{self, Carrier};
use super::home::{END, READ, WRITE};
use super::link::{self, In, Link, Out, now};
use super::pages::{DISK, HOME, LENDS, PAGE, Pages, Place};
use super::side::{
    self, Beside, CLOCK, COME, Counts, Line, Side, State, Touch, Trouble, Where, Why, attend, spawn,
};
use super::{Laid, Lying, Wide, lay_as, left, lock};
use crate::assets::Mapping;
use crate::proof::Key;
use crate::vm::bus::{Bus, Device, shared};
use crate::vm::vcpu::{Buses, Gate, Processors, Wanted};
use crate::vm::{Ending, arch, memory};

/// How long the processors stay here at most before what they wrote goes home, in seconds, when the home keeps it; and
/// how often it is looked how much that is, at most and at least.
const STAYS: f64 = 2.0;
const LOOKS: (f64, f64) = (0.003, 0.02);
/// How long the machine's home may say nothing before it is taken for gone.
const SILENCE: Duration = Duration::from_secs(5);

/// Whether a machine lives here now, and whether it is the last that this program lends to.
static LIVES: AtomicBool = AtomicBool::new(false);
static LAST: AtomicBool = AtomicBool::new(false);

/// Told that another program will lend in its place (SIGUSR1), this one ends: at once when no machine lives here, and
/// else once that machine has.
extern "C" fn replaced(_signal: libc::c_int) {
    LAST.store(true, Ordering::SeqCst);
    if !LIVES.load(Ordering::SeqCst) {
        // SAFETY: _exit is one of the calls that a signal's handler may make.
        unsafe { libc::_exit(0) };
    }
}

/// Lends to one machine after another, each at most `most` bytes, what a server that knows `key` asks for at `at`.
pub fn lend(at: SocketAddr, most: u64, key: Key) -> anyhow::Result<()> {
    super::gives_memory_back();
    let listener = TcpListener::bind(at).with_context(|| format!("cannot listen at {at}"))?;
    // SAFETY: the handler touches nothing but two atomics.
    unsafe { libc::signal(libc::SIGUSR1, replaced as *const () as libc::sighandler_t) };
    super::share_what_is_free();
    tracing::info!(%at, most_mib = most >> 20, "this server lends its memory and its processors");
    while !LAST.load(Ordering::SeqCst) {
        let cross = link::accept(&listener, key)?;
        LIVES.store(true, Ordering::SeqCst);
        match one(cross, &listener, most, key) {
            Ok(()) => tracing::info!("the machine this server lent to has ended"),
            Err(error) => {
                tracing::error!(error = format!("{error:#}"), "cannot lend to a machine");
            }
        }
        LIVES.store(false, Ordering::SeqCst);
    }
    Ok(())
}

/// What KVM notes of the machine's writes into its memory here.
struct Log {
    vm: Arc<VmFd>,
    /// How large each slot is, in bytes.
    slots: Vec<usize>,
    /// What was written as it was last looked at, and is not cleared yet, but for what the home has, too: that is compared
    /// whenever the processors leave, and never noted anew, for a note costs the machine a fault. How many pages that is.
    written: Mutex<Vec<Vec<u64>>>,
    shared: AtomicU64,
}

/// The kernel's ioctl that forgets writes which were heard of (KVM_CLEAR_DIRTY_LOG), and what it takes.
const CLEAR: libc::c_ulong = 0xc018_aec0;

#[repr(C)]
struct Clear {
    slot: u32,
    pages: u32,
    first: u64,
    written: *const u64,
}

impl Log {
    /// Has KVM say what is written into the slots of `guest`, which are given to it after that, and note it anew only
    /// when it is told so: nothing gets lost between the two.
    fn of(vm: &Arc<VmFd>, guest: &GuestMemoryMmap) -> anyhow::Result<Self> {
        let mut cap = kvm_enable_cap {
            cap: KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2,
            ..Default::default()
        };
        cap.args[0] = u64::from(KVM_DIRTY_LOG_MANUAL_PROTECT_ENABLE);
        vm.enable_cap(&cap)
            .context("this host's KVM does not say what is written")?;
        let slots = guest.iter().map(|region| region.len() as usize);
        Ok(Self {
            vm: vm.clone(),
            slots: slots.collect(),
            written: Mutex::default(),
            shared: AtomicU64::default(),
        })
    }

    fn look(&self) -> anyhow::Result<Vec<Vec<u64>>> {
        let slots = self.slots.iter().enumerate();
        let looks = slots.map(|(slot, size)| self.vm.get_dirty_log(slot as u32, *size));
        let looks = looks.collect::<Result<_, _>>();
        looks.context("KVM does not say what was written")
    }

    /// How many pages were written since that was last cleared.
    fn pages(&self) -> anyhow::Result<u64> {
        let looked = self.look()?;
        let words = looked.iter().flatten();
        let written: u64 = words.map(|word| u64::from(word.count_ones())).sum();
        Ok(written.saturating_sub(self.shared.load(Ordering::SeqCst)))
    }

    fn clear(&self) -> anyhow::Result<()> {
        let written = std::mem::take(&mut *lock(&self.written));
        for (slot, written) in written.iter().enumerate() {
            if written.iter().all(|word| *word == 0) {
                continue;
            }
            let clear = Clear {
                slot: slot as u32,
                pages: u32::try_from(self.slots[slot] / PAGE)?,
                first: 0,
                written: written.as_ptr(),
            };
            // SAFETY: the structure is what the ioctl takes, and the bitmap it points to has a bit for each page.
            if unsafe { libc::ioctl(self.vm.as_raw_fd(), CLEAR, &raw const clear) } != 0 {
                return Err(std::io::Error::last_os_error()).context("KVM forgets no writes");
            }
        }
        Ok(())
    }
}

struct Built {
    kvm: Kvm,
    vm: Arc<VmFd>,
    /// Kept mapped for as long as the machine's processors may run on it.
    guest: GuestMemoryMmap,
    laid: Laid,
    vcpus: Vec<VcpuFd>,
    msrs: Vec<u32>,
    /// Where the machine is shown something beside its memory, and how many bytes.
    shown: (u64, u64),
    place: Place,
    /// What is written here, when the home's disk is to have it, and how much of that it may lack, in bytes.
    log: Option<Log>,
    behind: u64,
}

/// The most that a machine is shown beside its memory.
const SHOWN: u64 = 2 << 30;

/// The machine as its home says it is: its memory, its processors and its interrupt controllers.
fn build(hello: &[u8], most: u64) -> anyhow::Result<Built> {
    let mut read = In(hello);
    let spoken = read.word()?;
    anyhow::ensure!(
        spoken == link::SPOKEN,
        "this server's vmm speaks {}, and the machine's {spoken}",
        link::SPOKEN
    );
    let (start, more) = (read.long()?, read.long()?);
    let size = start.checked_add(more);
    let size = size.context("the machine is larger than any")?;
    let place = Place::try_from(read.word()?)?;
    anyhow::ensure!(
        (LENDS..DISK).contains(&place),
        "no server that lends has the number {place}"
    );
    let lend = read.word()? as usize;
    let away = read.long()?;
    let (kept, behind) = (read.word()? != 0, read.long()?);
    let never_halts = read.word()? != 0;
    anyhow::ensure!(
        never_halts || !carried::halts_stay_behind(),
        "this server is a virtual machine with Intel's processors, and the machine might halt here"
    );
    anyhow::ensure!(
        away <= most,
        "this server lends at most {} MiB, and the machine asks for {}",
        most >> 20,
        away >> 20
    );
    let here = left(&std::fs::read_to_string("/proc/meminfo")?, size, false);
    let here = here.context("this server does not say how much memory it has left")?;
    anyhow::ensure!(
        away.min(size) <= here,
        "this server lends {} MiB, and has {} left for a machine of {}",
        away.min(size) >> 20,
        here >> 20,
        size >> 20
    );
    let theirs = read.words()?;
    let cpus = u8::try_from(read.word()?)?;
    let kvm = Kvm::new().context("cannot open KVM")?;
    let vm = Arc::new(kvm.create_vm().context("cannot create a virtual machine")?);
    carried::stay_when_idle(&vm)?;
    let made = memory::make(&memory::Backing::Plain, start, more)?;
    let laid = lay_as(place, &made.guest, away, &[(HOME, size)], lend)?;
    let log = kept.then(|| Log::of(&vm, &made.guest)).transpose()?;
    memory::register(&vm, &made.guest, log.is_some())?;
    let irqchip = arch::create(&vm, crate::fitting::InterruptController::GicV3, cpus)?;
    let vcpus = (0..cpus)
        .map(|id| {
            let vcpu = vm
                .create_vcpu(u64::from(id))
                .with_context(|| format!("cannot make processor {id}"))?;
            carried::show(&vcpu, &carried::read_shown(read.bytes()?)?)?;
            Ok(vcpu)
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let shown = (read.long()?, read.long()?);
    anyhow::ensure!(
        shown.1 <= SHOWN,
        "the machine is shown {} MiB beside its memory",
        shown.1 >> 20
    );
    arch::ready(&vm, &irqchip, &vcpus)?;
    let first = vcpus.first().context("the machine has no processor")?;
    let msrs = carried::msrs(&kvm, first, Some(&theirs))?;
    Ok(Built {
        kvm,
        vm,
        guest: made.guest,
        laid,
        vcpus,
        msrs,
        shown,
        place,
        log,
        behind,
    })
}

fn one(cross: TcpStream, listener: &TcpListener, most: u64, key: Key) -> anyhow::Result<()> {
    let mut hello = Vec::new();
    let hello = link::receive(&cross, &mut hello)?;
    let Built {
        kvm: _kvm,
        vm,
        guest,
        laid,
        vcpus,
        msrs,
        shown: (at, bytes),
        place,
        log,
        behind,
    } = match build(hello, most) {
        Ok(built) => built,
        Err(error) => {
            let mut refusal = Out::default();
            refusal.word(1).bytes(format!("{error:#}").as_bytes());
            link::send(&cross, &refusal, &[])?;
            return Err(error);
        }
    };
    let carrier = Carrier::of(msrs.clone(), carried::hertz(&vcpus[0])?);
    {
        let mut taken = Out::default();
        taken.words(&msrs);
        let mut answer = Out::default();
        answer.word(0).bytes(&taken.0);
        link::send(&cross, &answer, &[])?;
    }
    let link = Link::answer(cross, listener, key)?;
    let _shown = match bytes {
        0 => None,
        _ => {
            let mapping = Mapping::receive(&link.cross, bytes)
                .context("the machine's home does not show what it said")?;
            let slot = u32::try_from(guest.iter().count())?;
            Some(memory::show_readonly(&vm, slot, Arc::new(mapping), at)?)
        }
    };
    let (ahead, answered) = link::ahead(&link.cross, false)?;

    let (endings, mut ended) = tokio::sync::mpsc::unbounded_channel();
    let gate = Arc::new(Gate::new(Wanted::Pause, vec![true; vcpus.len()]));
    let touches: Arc<Mutex<Vec<Touch>>> = Arc::default();
    let touch = Arc::new(Mutex::new(lock(&link.touch).try_clone()?));
    let bus = |ports: bool| {
        let mut bus = Bus::default();
        bus.insert(
            0,
            u64::MAX,
            shared(Forward {
                ports,
                side: laid.side.clone(),
                gate: gate.clone(),
                touches: touches.clone(),
                touch: touch.clone(),
            }),
        );
        bus
    };
    let buses = Arc::new(Buses {
        ports: bus(true),
        memory: bus(false),
        psci: arch::Psci,
        readonly: Vec::new(),
        threads: Some(laid.threads.clone()),
    });
    let count = vcpus.len();
    let processors = Arc::new(Processors::start(gate, vcpus, buses, endings.clone())?);
    let line = Line::new(HOME, link, carrier, -ahead)?;
    let log = log.map(Arc::new);
    let side = Arc::new(Side {
        me: place,
        pages: laid.pages,
        vm,
        processors: processors.clone(),
        threads: laid.threads,
        lines: Mutex::new(vec![line.clone()]),
        keeper: None,
        left_at: Mutex::default(),
        beside: Box::new(Away {
            touches,
            log: log.clone(),
        }),
        state: Mutex::new(State::new(Where::There(HOME))),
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
        endings,
        running: Mutex::default(),
    });
    let _ = laid.side.set(Arc::downgrade(&side));
    tracing::info!(
        processors = count,
        place,
        answers_us = (answered * 1e6) as u64,
        kept = log.is_some(),
        seals = side.pages.seals(),
        "this server lends to a machine"
    );
    let telling = {
        let (side, touch) = (side.clone(), touch);
        std::thread::Builder::new()
            .name("virtax-lend-end".into())
            .spawn(move || {
                if let Some(ending) = ended.blocking_recv()
                    && !side.ended()
                {
                    tell(&touch, &ending);
                }
            })?
    };
    let wide = Wide {
        side: side.clone(),
        home: None,
        stop: laid.stop,
        watch: Some(laid.watch),
    };
    spawn("portage-leave", &side, |side| side.leaves())?;
    spawn("portage-ahead", &side, |side| side.goes_ahead())?;
    attend("portage-arrive", &side, &line, Side::arrives)?;
    attend("portage-give", &side, &line, Side::gives)?;
    attend("portage-take", &side, &line, Side::takes)?;
    attend("portage-call", &side, &line, called)?;
    if let Some(log) = log {
        spawn("portage-due", &side, move |side| due(side, &log, behind))?;
    }
    side.until_ended();
    drop(wide);
    let _ = side
        .endings
        .send(Ending::Crash(String::from("the machine has ended")));
    let _ = telling.join();
    drop(processors);
    Ok(())
}

/// Has the processors go home when they were here for long, or wrote so much that is nowhere else, `behind` bytes.
fn due(side: &Side, log: &Log, behind: u64) -> anyhow::Result<()> {
    loop {
        let since = {
            let mut state = lock(&side.state);
            loop {
                match state.place {
                    Where::Here => break state.since,
                    Where::Ended => return Ok(()),
                    _ => state = side.wait(state),
                }
            }
        };
        let (stayed, wrote) = (now() - since, log.pages()? * PAGE as u64);
        if stayed > STAYS || wrote > behind {
            side.ask_to_go(Why::Due);
        }
        // As quickly as they wrote so far, they will have written that much then, at half of the way there.
        let left = match wrote {
            0 => stayed,
            _ => stayed * behind.saturating_sub(wrote) as f64 / wrote as f64 / 2.0,
        };
        if !side.lives(left.clamp(LOOKS.0, LOOKS.1)) {
            return Ok(());
        }
    }
}

/// Hears the machine's home call the processors, ask what time it is here, or say that the machine has ended.
fn called(side: &Side, line: &Arc<Line>) -> Result<(), Trouble> {
    let mut call = lock(&line.link.call).try_clone()?;
    let silence = super::patience().map_or(SILENCE, |patience| SILENCE.max(patience * 2));
    call.set_read_timeout(Some(silence))?;
    let mut word = [0; 9];
    loop {
        let gone = |error: std::io::Error| {
            line.lost(anyhow::Error::from(error).context("the machine's home is gone"))
        };
        call.read_exact(&mut word).map_err(gone)?;
        match word[0] {
            CLOCK => call.write_all(&now().to_le_bytes()).map_err(gone)?,
            COME => {
                let mut stay = [0; 8];
                stay.copy_from_slice(&word[1..]);
                side.called(u64::from_le_bytes(stay));
            }
            _ => {
                side.end();
                return Ok(());
            }
        }
    }
}

struct Away {
    touches: Arc<Mutex<Vec<Touch>>>,
    log: Option<Arc<Log>>,
}

impl Beside for Away {
    fn still(&self) -> anyhow::Result<bool> {
        Ok(false)
    }

    fn touches(&self) -> Vec<Touch> {
        std::mem::take(&mut *lock(&self.touches))
    }

    fn wrote(&self, pages: &Pages) -> anyhow::Result<Vec<u32>> {
        let Some(log) = &self.log else {
            return Ok(Vec::new());
        };
        let mut written = log.look()?;
        let slots = written.iter().enumerate();
        let wrote = pages.alone(slots.flat_map(|(slot, written)| pages.of_slot(slot, written)));
        let shared = pages.but_shared(&mut written);
        log.shared.store(shared, Ordering::SeqCst);
        *lock(&log.written) = written;
        Ok(wrote)
    }

    fn heard(&self) -> anyhow::Result<()> {
        self.log.as_ref().map_or(Ok(()), |log| log.clear())
    }

    fn undo(&self) -> anyhow::Result<()> {
        Ok(())
    }

    fn again(&self, _touches: Vec<Touch>, go: &dyn Fn()) {
        go();
    }
}

/// The machine's devices as its processors reach them from here.
struct Forward {
    ports: bool,
    side: Arc<Lying>,
    gate: Arc<Gate>,
    touches: Arc<Mutex<Vec<Touch>>>,
    touch: Arc<Mutex<TcpStream>>,
}

fn head(what: u8, ports: bool, length: usize, address: u64) -> [u8; 16] {
    let mut head = [0; 16];
    head[0] = what;
    head[1] = u8::from(ports);
    head[2..4].copy_from_slice(&(length as u16).to_le_bytes());
    head[8..16].copy_from_slice(&address.to_le_bytes());
    head
}

fn tell(touch: &Mutex<TcpStream>, ending: &Ending) {
    let (kind, words) = match ending {
        Ending::PowerOff => (0, ""),
        Ending::Reset => (1, ""),
        Ending::Crash(words) => (2, words.as_str()),
    };
    let words = &words.as_bytes()[..words.len().min(1000)];
    let mut message = head(END, false, words.len(), kind).to_vec();
    message.extend_from_slice(words);
    let _ = lock(touch).write_all(&message);
}

/// The ports of the first serial port, whose polled output is written without the processors going home for it.
const SERIAL: std::ops::Range<u64> = 0x3f8..0x400;

impl Forward {
    fn asked(&self, offset: u64, data: &mut [u8]) -> std::io::Result<()> {
        let mut touch = lock(&self.touch);
        touch.write_all(&head(READ, self.ports, data.len(), offset))?;
        touch.read_exact(data)
    }

    /// Writes what is written to the serial port, if it raises no interrupt there.
    fn quietly(&self, offset: u64, data: &[u8]) -> std::io::Result<bool> {
        let mut touch = lock(&self.touch);
        let mut message = head(WRITE, self.ports, data.len(), offset).to_vec();
        message.extend_from_slice(data);
        touch.write_all(&message)?;
        let mut taken = [0; 1];
        touch.read_exact(&mut taken)?;
        Ok(taken[0] != 0)
    }
}

impl Device for Forward {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        if self.asked(offset, data).is_err() {
            data.fill(0xff);
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        if self.ports && SERIAL.contains(&offset) && self.quietly(offset, data).unwrap_or(false) {
            return;
        }
        // The processor that wrote does not run on before the device has it: it stops here, and all go home.
        lock(&self.touches).push(Touch {
            ports: self.ports,
            address: offset,
            data: data.to_vec(),
        });
        self.gate.set(Wanted::Pause);
        if let Some(side) = self.side.get().and_then(Weak::upgrade) {
            side.ask_to_go(Why::Device);
        }
    }
}
