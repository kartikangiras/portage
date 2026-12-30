//! The state of a machine's processors and interrupt controllers as they cross from one of its servers to the other.
//!
//! It is what a move carries ([`arch::save_processor`]), less what both servers know already (what the processors show
//! the machine of themselves), and with their time stamp counters going on: a crossing is no pause to the machine, only
//! an instant that took long.
//!
//! [`arch::save_processor`]: crate::vm::arch::save_processor

use std::io;
use std::os::fd::AsRawFd;

use anyhow::Context;
use kvm_bindings::{
    CpuId, KVM_IRQCHIP_IOAPIC, KVM_IRQCHIP_PIC_MASTER, KVM_IRQCHIP_PIC_SLAVE,
    KVM_MAX_CPUID_ENTRIES, KVM_VCPU_TSC_CTRL, KVM_VCPU_TSC_OFFSET, KVM_VCPUEVENT_VALID_SMM,
    KVM_X86_DISABLE_EXITS_HLT, KVM_X86_DISABLE_EXITS_PAUSE, Msrs, kvm_clock_data, kvm_cpuid_entry2,
    kvm_device_attr, kvm_enable_cap, kvm_irqchip, kvm_msr_entry, kvm_vcpu_events, kvm_xsave,
};
use kvm_ioctls::{Kvm, VcpuFd, VmFd};
use zerocopy::{FromBytes, Immutable, IntoBytes};

use super::link::now;

const TSC: u32 = 0x10;
const TSC_DEADLINE: u32 = 0x6e0;
/// The machine's wall clock, which KVM writes into the machine's memory as it is set: said once, as it starts.
const WALL_CLOCKS: [u32; 2] = [0x11, 0x4b56_4d00];
const KVM_CAP_X86_DISABLE_EXITS: u32 = kvm_bindings::KVM_CAP_X86_DISABLE_EXITS;
const KVM_FEATURES: u32 = 0x4000_0001;
/// What KVM offers a machine that keeps nothing in the machine's memory but its clock: the old and the new clock, that
/// it is stable, and that a processor may say it looks for work by itself before it halts. The rest (stolen time, faults
/// told to the machine, ends of interrupts said in memory) is written by the host behind the processors' back, and a
/// machine on two servers is offered none of it.
const PLAIN_FEATURES: u32 = 1 | 1 << 1 | 1 << 3 | 1 << 12 | 1 << 24;
/// What tells the machine that each of its processors has one of the host's to itself (KVM_HINTS_REALTIME), as is so where
/// they halt without leaving KVM ([`stay_when_idle`]). Its Linux then has a processor that runs out of work look for more
/// for a moment before it halts, so that whoever has some for it need not interrupt it.
const OWN_PROCESSORS: u32 = 1;
/// Of what a processor says of itself (leaf 1, ECX): that it runs machines the way Intel's do (VMX).
const INTELS_WAY: u32 = 1 << 5;
const CHIPS: [u32; 3] = [
    KVM_IRQCHIP_PIC_MASTER,
    KVM_IRQCHIP_PIC_SLAVE,
    KVM_IRQCHIP_IOAPIC,
];

fn put<T: IntoBytes + Immutable>(into: &mut Vec<u8>, value: &T) {
    into.extend_from_slice(value.as_bytes());
}

fn get<T: FromBytes>(from: &mut &[u8]) -> anyhow::Result<T> {
    let (value, rest) = T::read_from_prefix(from)
        .map_err(|_| anyhow::anyhow!("what came of the machine's processors is cut short"))?;
    *from = rest;
    Ok(value)
}

/// The kernel's ioctls of a processor's attributes (KVM_SET_DEVICE_ATTR, KVM_GET_DEVICE_ATTR), which kvm-ioctls gives
/// arm64's processors alone.
const SET_ATTRIBUTE: libc::c_ulong = 0x4018_aee1;
const GET_ATTRIBUTE: libc::c_ulong = 0x4018_aee2;

fn offset_of(vcpu: &VcpuFd, order: libc::c_ulong, value: &mut u64) -> io::Result<()> {
    let attribute = kvm_device_attr {
        group: KVM_VCPU_TSC_CTRL,
        attr: u64::from(KVM_VCPU_TSC_OFFSET),
        addr: std::ptr::from_mut(value).addr() as u64,
        flags: 0,
    };
    // SAFETY: both orders take a kvm_device_attr whose address is that of a live u64, read or written by the kernel.
    match unsafe { libc::ioctl(vcpu.as_raw_fd(), order, &raw const attribute) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

fn counter() -> u64 {
    // SAFETY: rdtsc has no preconditions.
    unsafe {
        std::arch::x86_64::_mm_lfence();
        std::arch::x86_64::_rdtsc()
    }
}

/// Has the machine's idle processors halt without leaving KVM, and look for work before that: a KVM that can leave a
/// processor waiting for memory halted instead, and fetches it on a thread of its own, would hide from us that a processor
/// waits.
pub fn stay_when_idle(vm: &VmFd) -> anyhow::Result<()> {
    let mut cap = kvm_enable_cap {
        cap: KVM_CAP_X86_DISABLE_EXITS,
        ..Default::default()
    };
    cap.args[0] = u64::from(KVM_X86_DISABLE_EXITS_HLT | KVM_X86_DISABLE_EXITS_PAUSE);
    vm.enable_cap(&cap)
        .context("this host's KVM lets no processor halt within it")
}

/// Has `vcpu`, which stands still, be halted no longer, on a host that runs machines the way Intel's processors do.
///
/// There a processor that halts without leaving KVM is noted down as halted in a place that KVM lets nobody see or set. It
/// stays so whatever state it is given: it would wait for an interrupt then in the middle of its work, and where that is a
/// program's the host refuses to run it at all, for no program can halt. An INIT ends that. KVM takes one along with a
/// processor's events, and carries it out as it is asked what the processor is at. All else it does is set anew after it.
fn wakes(vcpu: &VcpuFd) -> anyhow::Result<()> {
    let mut events = kvm_vcpu_events {
        flags: KVM_VCPUEVENT_VALID_SMM,
        ..Default::default()
    };
    events.smi.latched_init = 1;
    vcpu.set_vcpu_events(&events)?;
    vcpu.get_mp_state()?;
    Ok(())
}

/// Shows processor `vcpu` only those of KVM's own features that a machine on two servers can have.
pub fn show_plain(vcpu: &VcpuFd) -> anyhow::Result<()> {
    let mut entries = vcpu.get_cpuid2(KVM_MAX_CPUID_ENTRIES)?.as_slice().to_vec();
    for entry in &mut entries {
        if entry.function == KVM_FEATURES {
            entry.eax &= PLAIN_FEATURES;
            entry.edx |= OWN_PROCESSORS;
        }
    }
    show(vcpu, &entries)
}

pub fn show(vcpu: &VcpuFd, entries: &[kvm_cpuid_entry2]) -> anyhow::Result<()> {
    let cpuid = CpuId::from_entries(entries).map_err(|error| anyhow::anyhow!("{error:?}"))?;
    vcpu.set_cpuid2(&cpuid)
        .context("this host does not take the machine's CPUID")
}

pub fn shown(vcpu: &VcpuFd) -> anyhow::Result<Vec<u8>> {
    let mut into = Vec::new();
    for entry in vcpu.get_cpuid2(KVM_MAX_CPUID_ENTRIES)?.as_slice() {
        put(&mut into, entry);
    }
    Ok(into)
}

pub fn read_shown(mut from: &[u8]) -> anyhow::Result<Vec<kvm_cpuid_entry2>> {
    let mut entries = Vec::new();
    while !from.is_empty() {
        entries.push(get(&mut from)?);
    }
    Ok(entries)
}

/// The machine's time as its processors left a server: its time stamp counter and KVM's clock, and when they were read
/// by the server's own clock.
#[derive(Clone, Copy)]
pub struct Time {
    read: f64,
    counter: u64,
    clock: kvm_clock_data,
}

impl Time {
    pub fn read(&self) -> f64 {
        self.read
    }

    /// The machine's time now, `hertz` being how fast it counts: it went on as its processors crossed. Never before
    /// `least`, the time the machine has seen already.
    fn now(&self, hertz: f64, least: &Self) -> (u64, u64) {
        let late = (now() - self.read).clamp(0.0, 1e6);
        (
            self.counter
                .wrapping_add((late * hertz) as u64)
                .max(least.counter),
            (self.clock.clock + (late * 1e9) as u64).max(least.clock.clock),
        )
    }
}

/// What each server takes of the machine's processors and sets on its own.
pub struct Carrier {
    /// The MSRs that both servers' KVMs read and take, the deadline of the timer last: it is set once the counter is.
    msrs: Vec<u32>,
    hertz: f64,
    /// Whether a processor that halted here has to be woken before it is given another state ([`wakes`]).
    stays_halted: bool,
}

/// The MSRs of `candidates`, or of all this host's KVM lists, that it reads of `vcpu` and takes back.
pub fn msrs(kvm: &Kvm, vcpu: &VcpuFd, candidates: Option<&[u32]>) -> anyhow::Result<Vec<u32>> {
    let listed = match candidates {
        Some(candidates) => candidates.to_vec(),
        None => kvm.get_msr_index_list()?.as_slice().to_vec(),
    };
    let taken = |index: u32| {
        let entry = kvm_msr_entry {
            index,
            ..Default::default()
        };
        let Ok(mut one) = Msrs::from_entries(&[entry]) else {
            return false;
        };
        vcpu.get_msrs(&mut one).ok() == Some(1) && vcpu.set_msrs(&one).ok() == Some(1)
    };
    let mut kept: Vec<u32> = listed
        .into_iter()
        .filter(|index| *index != TSC && !WALL_CLOCKS.contains(index) && taken(*index))
        .collect();
    kept.sort_by_key(|index| *index == TSC_DEADLINE);
    Ok(kept)
}

/// How fast the machine's processors count.
pub fn hertz(vcpu: &VcpuFd) -> anyhow::Result<f64> {
    let khz = vcpu.get_tsc_khz();
    let khz = khz.context("this host's processors do not say how fast they count")?;
    Ok(f64::from(khz) * 1e3)
}

impl Carrier {
    pub fn of(msrs: Vec<u32>, hertz: f64) -> Self {
        Self {
            msrs,
            hertz,
            stays_halted: std::arch::x86_64::__cpuid(1).ecx & INTELS_WAY != 0,
        }
    }

    /// Adds to `into` the machine's time and its interrupt controllers, as its processors stand still; answers its time.
    pub fn take_chips(
        &self,
        vm: &VmFd,
        first: &VcpuFd,
        into: &mut Vec<u8>,
    ) -> anyhow::Result<Time> {
        let mut offset = 0;
        offset_of(first, GET_ATTRIBUTE, &mut offset)
            .context("cannot read the machine's time stamp counter")?;
        let clock = vm.get_clock()?;
        let (read, counted) = (now(), counter());
        let time = Time {
            read,
            counter: counted.wrapping_add(offset),
            clock,
        };
        put(into, &time.counter);
        put(into, &time.clock);
        for chip_id in CHIPS {
            let mut chip = kvm_irqchip {
                chip_id,
                ..Default::default()
            };
            vm.get_irqchip(&mut chip)?;
            put(into, &chip);
        }
        Ok(time)
    }

    /// Sets the machine's time and its interrupt controllers; answers how far its processors' counters are from this
    /// host's. The time is the one that came along, read at `read` by this host's clock; or `kept`, this server's own
    /// from when the processors left it: so the machine's clock is its home's, however the other server's runs.
    pub fn set_chips(
        &self,
        vm: &VmFd,
        from: &mut &[u8],
        read: f64,
        kept: Option<Time>,
    ) -> anyhow::Result<u64> {
        let came = Time {
            read,
            counter: get(from)?,
            clock: get(from)?,
        };
        for chip_id in CHIPS {
            let chip: kvm_irqchip = get(from)?;
            anyhow::ensure!(
                chip.chip_id == chip_id,
                "the machine's interrupt controllers came out of order"
            );
            vm.set_irqchip(&chip)?;
        }
        let time = kept.unwrap_or(came);
        let mut clock = time.clock;
        clock.clock = time.now(self.hertz, &came).1;
        clock.flags = 0;
        vm.set_clock(&clock)?;
        let (goes_on, counted) = (time.now(self.hertz, &came).0, counter());
        Ok(goes_on.wrapping_sub(counted))
    }

    pub fn take(&self, vcpu: &VcpuFd, into: &mut Vec<u8>) -> anyhow::Result<()> {
        put(into, &vcpu.get_mp_state()?);
        put(into, &vcpu.get_regs()?);
        put(into, &vcpu.get_sregs()?);
        put(into, &vcpu.get_xsave()?);
        put(into, &vcpu.get_xcrs()?);
        put(into, &vcpu.get_debug_regs()?);
        put(into, &vcpu.get_lapic()?);
        put(into, &vcpu.get_vcpu_events()?);
        let entries: Vec<_> = self
            .msrs
            .iter()
            .map(|&index| kvm_msr_entry {
                index,
                ..Default::default()
            })
            .collect();
        let mut msrs =
            Msrs::from_entries(&entries).map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let read = vcpu.get_msrs(&mut msrs)?;
        anyhow::ensure!(
            read == entries.len(),
            "KVM reads the MSR {:#x} no more",
            entries[read].index
        );
        for entry in msrs.as_slice() {
            put(into, &entry.data);
        }
        Ok(())
    }

    pub fn set(&self, vcpu: &VcpuFd, from: &mut &[u8], mut offset: u64) -> anyhow::Result<()> {
        if self.stays_halted {
            wakes(vcpu).context("cannot wake a processor that halted")?;
        }
        vcpu.set_mp_state(get(from)?)?;
        vcpu.set_regs(&get(from)?)?;
        vcpu.set_sregs(&get(from)?)?;
        let xsave: kvm_xsave = get(from)?;
        // SAFETY: the area is a whole kvm_xsave, the size KVM_SET_XSAVE reads.
        unsafe { vcpu.set_xsave(&xsave) }?;
        vcpu.set_xcrs(&get(from)?)?;
        vcpu.set_debug_regs(&get(from)?)?;
        offset_of(vcpu, SET_ATTRIBUTE, &mut offset)
            .context("cannot set the machine's time stamp counter")?;
        vcpu.set_lapic(&get(from)?)?;
        let events: kvm_vcpu_events = get(from)?;
        let entries = self
            .msrs
            .iter()
            .map(|&index| {
                Ok(kvm_msr_entry {
                    index,
                    data: get(from)?,
                    ..Default::default()
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let msrs = Msrs::from_entries(&entries).map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let written = vcpu.set_msrs(&msrs)?;
        anyhow::ensure!(
            written == entries.len(),
            "this host does not take the machine's MSR {:#x}",
            entries[written].index
        );
        vcpu.set_vcpu_events(&events)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::thread::JoinHandleExt;
    use std::time::Duration;

    use kvm_bindings::kvm_segment;
    use kvm_ioctls::VcpuExit;
    use vm_memory::{Bytes, GuestAddress};

    use super::*;
    use crate::fitting::InterruptController;
    use crate::vm::{arch, memory};

    fn time(read: f64, counter: u64, nanoseconds: u64) -> Time {
        Time {
            read,
            counter,
            clock: kvm_clock_data {
                clock: nanoseconds,
                ..Default::default()
            },
        }
    }

    #[test]
    fn the_machines_time_goes_on_as_its_processors_cross() {
        let left = time(now() - 2.0, 1_000, 5_000_000_000);
        let (counter, clock) = left.now(1e9, &left);
        assert!((2_000_001_000..3_000_000_000).contains(&counter));
        assert!((7_000_000_000..8_000_000_000).contains(&clock));
    }

    #[test]
    fn the_machines_time_never_goes_back() {
        let left = time(now(), 1_000, 5_000);
        let seen = time(0.0, 1 << 60, 1 << 61);
        assert_eq!(left.now(1e9, &seen), (1 << 60, 1 << 61));
        // Read after now, by a clock taken to be ahead of what it is.
        let ahead = time(now() + 5.0, 1_000, 5_000);
        assert_eq!(ahead.now(1e9, &ahead), (1_000, 5_000));
    }

    /// Halts, again and again.
    const HALTS: [u8; 3] = [0xf4, 0xeb, 0xfd];
    /// Looks for work, again and again, and never halts.
    const POLLS: [u8; 4] = [0xf3, 0x90, 0xeb, 0xfc];
    /// Writes to the port 0x42.
    const WORKS: [u8; 2] = [0xe6, 0x42];
    const AT: u64 = 0x1000;

    /// A machine of one processor, which is about to run `code`, a program's or its kernel's.
    struct One {
        kvm: Kvm,
        vm: VmFd,
        vcpu: VcpuFd,
        memory: memory::Made,
    }

    impl One {
        fn new(code: &[u8], program: bool) -> Self {
            let kvm = Kvm::new().unwrap();
            let vm = kvm.create_vm().unwrap();
            stay_when_idle(&vm).unwrap();
            let memory = memory::make(&memory::Backing::Plain, 4 << 20, 0).unwrap();
            memory::register(&vm, &memory.guest, false).unwrap();
            memory.guest.write_slice(code, GuestAddress(AT)).unwrap();
            let chips = arch::create(&vm, InterruptController::GicV3, 1).unwrap();
            let vcpu = vm.create_vcpu(0).unwrap();
            let shown = kvm.get_supported_cpuid(KVM_MAX_CPUID_ENTRIES).unwrap();
            vcpu.set_cpuid2(&shown).unwrap();
            arch::ready(&vm, &chips, std::slice::from_ref(&vcpu)).unwrap();
            let ring = if program { 3 } else { 0 };
            let segment = |number: u16, type_: u8| kvm_segment {
                limit: u32::MAX,
                selector: number << 3 | u16::from(ring),
                type_,
                present: 1,
                dpl: ring,
                db: 1,
                s: 1,
                g: 1,
                ..Default::default()
            };
            let mut sregs = vcpu.get_sregs().unwrap();
            (sregs.cs, sregs.ss) = (segment(1, 0xb), segment(2, 0x3));
            (sregs.ds, sregs.es) = (segment(2, 0x3), segment(2, 0x3));
            (sregs.fs, sregs.gs) = (segment(2, 0x3), segment(2, 0x3));
            sregs.cr0 |= 1;
            vcpu.set_sregs(&sregs).unwrap();
            let mut regs = vcpu.get_regs().unwrap();
            // A program may reach for a port here, too.
            (regs.rip, regs.rflags) = (AT, 3 << 12 | 1 << 1);
            vcpu.set_regs(&regs).unwrap();
            Self {
                kvm,
                vm,
                vcpu,
                memory,
            }
        }

        /// The port that it writes to, or why it does not within a while.
        fn runs(mut self) -> (Self, Result<u16, String>) {
            extern "C" fn kicked(_: libc::c_int) {}
            // SAFETY: the handler does nothing: the signal ends KVM_RUN by itself.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = kicked as *const () as usize;
                libc::sigaction(libc::SIGUSR2, &raw const action, std::ptr::null_mut());
            }
            let running = std::thread::spawn(move || {
                let did = match self.vcpu.run() {
                    Ok(VcpuExit::IoOut(port, _)) => Ok(port),
                    Err(error) if error.errno() == libc::EINTR => Err(String::from("nothing")),
                    Ok(other) => Err(format!("{other:?}")),
                    Err(error) => Err(error.to_string()),
                };
                (self, did)
            });
            std::thread::sleep(Duration::from_millis(200));
            if !running.is_finished() {
                // SAFETY: the thread is joined only below.
                unsafe { libc::pthread_kill(running.as_pthread_t(), libc::SIGUSR2) };
            }
            running.join().unwrap()
        }

        /// What crosses of it, and when that was read.
        fn leaves(&self, carrier: &Carrier) -> (Vec<u8>, Time) {
            let mut carried = Vec::new();
            let time = carrier.take_chips(&self.vm, &self.vcpu, &mut carried);
            carrier.take(&self.vcpu, &mut carried).unwrap();
            (carried, time.unwrap())
        }

        fn arrives(&self, carrier: &Carrier, (carried, time): &(Vec<u8>, Time)) {
            let mut from = &carried[..];
            let offset = carrier.set_chips(&self.vm, &mut from, time.read(), None);
            carrier.set(&self.vcpu, &mut from, offset.unwrap()).unwrap();
        }

        /// Has it write to the port 0x43 in real mode, for an NMI.
        fn nudged(self) -> (Self, Result<u16, String>) {
            let memory = &self.memory.guest;
            let handler = [0x00, 0x01, 0x00, 0x02];
            memory.write_slice(&handler, GuestAddress(0x2008)).unwrap();
            memory
                .write_slice(&[0xe6, 0x43], GuestAddress(0x2100))
                .unwrap();
            memory.write_slice(&HALTS, GuestAddress(0x2200)).unwrap();
            let segment = |base: u64, type_: u8| kvm_segment {
                base,
                limit: 0xffff,
                selector: (base >> 4) as u16,
                type_,
                present: 1,
                s: 1,
                ..Default::default()
            };
            let mut sregs = self.vcpu.get_sregs().unwrap();
            (sregs.cs, sregs.ss) = (segment(0x2000, 0xb), segment(0x3000, 0x3));
            (sregs.ds, sregs.es) = (segment(0x2000, 0x3), segment(0x2000, 0x3));
            (sregs.fs, sregs.gs) = (segment(0x2000, 0x3), segment(0x2000, 0x3));
            (sregs.idt.base, sregs.idt.limit) = (0x2000, 0x3ff);
            sregs.cr0 &= !1;
            self.vcpu.set_sregs(&sregs).unwrap();
            let mut regs = self.vcpu.get_regs().unwrap();
            (regs.rip, regs.rsp, regs.rflags) = (0x200, 0x100, 1 << 1);
            self.vcpu.set_regs(&regs).unwrap();
            self.vcpu.nmi().unwrap();
            self.runs()
        }
    }

    /// The state that a processor is given is that of one that works, and has the processor work, whether it is new here, had
    /// halted, or had only looked for work. What else would have it do so is told where it does not.
    #[test]
    #[ignore = "needs /dev/kvm"]
    fn a_processor_that_had_halted_goes_on_with_what_it_is_given() {
        let mut all = Vec::new();
        for idles in [None, Some(&POLLS[..]), Some(&HALTS)] {
            for program in [false, true] {
                let there = One::new(&WORKS, program);
                let msrs = msrs(&there.kvm, &there.vcpu, None).unwrap();
                let mut carrier = Carrier::of(msrs, hertz(&there.vcpu).unwrap());
                let left = there.leaves(&carrier);
                let mut here = One::new(idles.unwrap_or(&HALTS), false);
                let before = match idles {
                    None => "is new",
                    Some(code) if code == HALTS => "halted",
                    Some(_) => "polled",
                };
                let mut told = format!("{before}, goes on in a program: {program}:");
                if idles.is_some() {
                    let (one, did) = here.runs();
                    here = one;
                    told += &format!(" {did:?},");
                }
                here.memory
                    .guest
                    .write_slice(&WORKS, GuestAddress(AT))
                    .unwrap();
                here.arrives(&carrier, &left);
                let (here, did) = here.runs();
                told += &format!(" then {did:?}");
                let works = did == Ok(0x42);
                if !works {
                    let (here, again) = here.runs();
                    carrier.stays_halted = true;
                    here.arrives(&carrier, &left);
                    let (here, reset) = here.runs();
                    let (here, nudged) = here.nudged();
                    carrier.stays_halted = false;
                    here.arrives(&carrier, &left);
                    told += &format!(
                        "; once more {again:?}; after an INIT {reset:?}; an NMI {nudged:?}, and then {:?}",
                        here.runs().1
                    );
                }
                println!("{told}");
                all.push((works, told));
            }
        }
        assert!(all.iter().all(|(works, _)| *works), "{all:#?}");
    }
}
