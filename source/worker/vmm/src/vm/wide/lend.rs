//! The server that lends its memory and its processors to a machine of another's.
//!
//! It has the machine's memory laid out as its home does, the same processors, and none of its devices: what the
//! machine asks of one goes home, and most of it takes the processors along.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};

use anyhow::Context;
use kvm_ioctls::{Kvm, VcpuFd};

use vm_memory::GuestMemoryBackend;

use super::carried::{self, Carrier};
use super::link::{self, In, Link, Out, now};
use super::pages::Who;
use super::{
    CLOCK, COME, Counts, END, Laid, Lying, Place, READ, Side, State, Touch, WRITE, Where, Why,
    Wide, lay_as, left, lock, spawn,
};
use crate::assets::Mapping;
use crate::proof::Key;
use crate::vm::bus::{Bus, Device, shared};
use crate::vm::vcpu::{Buses, Gate, Processors, Wanted};
use crate::vm::{Ending, arch, memory};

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
    let listener = TcpListener::bind(at).with_context(|| format!("cannot listen at {at}"))?;
    // SAFETY: the handler touches nothing but two atomics.
    unsafe { libc::signal(libc::SIGUSR1, replaced as *const () as libc::sighandler_t) };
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

struct Built {
    kvm: Kvm,
    vm: Arc<kvm_ioctls::VmFd>,
    /// Kept mapped for as long as the machine's processors may run on it.
    guest: vm_memory::GuestMemoryMmap,
    laid: Laid,
    vcpus: Vec<VcpuFd>,
    msrs: Vec<u32>,
    /// Where the machine is shown something beside its memory, and how many bytes.
    shown: (u64, u64),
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
    let size = read.long()?;
    let (home, away) = (read.long()?, read.long()?);
    anyhow::ensure!(
        away <= most,
        "this server lends at most {} MiB, and the machine asks for {}",
        most >> 20,
        away >> 20
    );
    let here = left(&std::fs::read_to_string("/proc/meminfo")?, size);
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
    let made = memory::make(&memory::Backing::Plain, size, 0)?;
    let laid = lay_as(Who::Away, &made.guest, home, away, None)?;
    memory::register(&vm, &made.guest)?;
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
    } = match build(hello, most) {
        Ok(built) => built,
        Err(error) => {
            let mut refusal = Out::default();
            refusal.word(1).bytes(format!("{error:#}").as_bytes());
            link::send(&cross, &refusal, &[])?;
            return Err(error);
        }
    };
    let carrier = Carrier::new(msrs.clone(), &vcpus[0])?;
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
    let cut = link.cutter()?;
    let side = Arc::new(Side {
        me: Who::Away,
        pages: laid.pages.clone(),
        vm,
        carrier,
        processors: processors.clone(),
        threads: laid.threads,
        link,
        ahead: AtomicU64::new((-ahead).to_bits()),
        left_at: Mutex::default(),
        place: Box::new(Away { touches }),
        state: Mutex::new(State::new(Where::There)),
        changed: Condvar::new(),
        crossing: Mutex::new(()),
        serving: Mutex::new(()),
        hunger: Mutex::default(),
        counts: Counts::default(),
        trace: super::trace(),
        endings,
    });
    let _ = laid.side.set(Arc::downgrade(&side));
    tracing::info!(
        processors = count,
        answers_us = (answered * 1e6) as u64,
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
    let running = vec![
        laid.watch,
        spawn("virtax-wide-leave", &side, Side::leaves)?,
        spawn("virtax-wide-arrive", &side, Side::arrives)?,
        spawn("virtax-wide-give", &side, Side::gives)?,
        spawn("virtax-wide-call", &side, called)?,
    ];
    let wide = Wide {
        side: side.clone(),
        stop: laid.stop,
        cut: Box::new(cut),
        running,
        pages: laid.pages,
    };
    side.until_ended();
    drop(wide);
    let _ = side
        .endings
        .send(Ending::Crash(String::from("the machine has ended")));
    let _ = telling.join();
    drop(processors);
    Ok(())
}

/// Hears the machine's home call the processors, ask what time it is here, or say that the machine has ended.
fn called(side: &Side) -> anyhow::Result<()> {
    let mut call = lock(&side.link.call).try_clone()?;
    let mut word = [0; 9];
    loop {
        call.read_exact(&mut word)
            .context("the machine's home is gone")?;
        if word[0] == CLOCK {
            call.write_all(&now().to_le_bytes())
                .context("the machine's home is gone")?;
            continue;
        }
        let stay = u64::from_le_bytes(word[1..].try_into()?);
        if word[0] == COME {
            let here = {
                let mut state = lock(&side.state);
                state.called = stay;
                state.came == stay && state.place == Where::Here
            };
            if here {
                side.ask_to_go(Why::Called);
            }
            continue;
        }
        lock(&side.state).place = Where::Ended;
        side.changed.notify_all();
        return Ok(());
    }
}

struct Away {
    touches: Arc<Mutex<Vec<Touch>>>,
}

impl Place for Away {
    fn still(&self) -> anyhow::Result<bool> {
        Ok(false)
    }

    fn touches(&self) -> Vec<Touch> {
        std::mem::take(&mut *lock(&self.touches))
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
