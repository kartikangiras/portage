//! One machine on several servers.
//!
//! The machine has the memory of all of them. Its processors run on one server at a time, all of them, and cross together
//! to where the memory they work on is; the few pages that more than one server needs lie on each of those, and go along
//! when they changed ([`pages`]). Its devices stay on the server it was started on, its home ([`home`]), and touch its
//! memory only while its processors are there: they are stopped as the processors leave and go on as they come back, each
//! as a pause and a resume do it. What the machine asks of a device from another server takes its processors home, and so
//! does what comes in for it from outside.
//!
//! The other servers lend ([`lend`]). Each talks to the home alone. What they have of the machine is on the home's disk
//! once more ([`keeper`]), so the machine goes on when one of them is lost ([`side`]).
//!
//! To the machine a crossing is an instruction that took long. Neither its kernel nor its programs know of it.

pub mod carried;
pub mod home;
pub mod hunger;
pub mod keeper;
pub mod lend;
pub mod link;
pub mod pages;
pub mod served;
pub mod side;

use std::collections::VecDeque;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, Weak};
use std::thread::JoinHandle;

use anyhow::Context;
use vm_memory::GuestMemoryMmap;
use vmm_sys_util::eventfd::{EFD_NONBLOCK, EventFd};

pub use super::bus::lock;
use super::vcpu::Threads;
use crate::assets::Mapping;
use crate::fitting::{Boot, Fittings, Lends, Wide as Ordered};
use crate::proof::Key;
pub use home::{Machine, Wide};
use keeper::Keeper;
use pages::{DISK, HOME, LENDS, NOBODY, Pages, Place};
use side::{Side, Trouble};

/// What a server keeps of its memory for what else runs on it when a machine takes the rest: this much, or a part of
/// all it has.
const KEPT: u64 = 128 << 20;
const KEPT_PART: u64 = 32;
/// How much a server that lends may have of a machine that its home's disk does not have as it is, before the processors
/// go home for that: one in so many of the machine's bytes, within these bounds.
const BEHIND_PART: u64 = 512;
const BEHIND_LEAST: u64 = 8 << 20;
const BEHIND_MOST: u64 = 64 << 20;

/// What other servers lend to this one, and how much of its own this one gives to a machine at most, in bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Offer {
    lends: Vec<Lends>,
    key: Key,
    own: u64,
    keep: Option<PathBuf>,
}

/// Has a machine that is larger than what this server has left, or that may grow to be, live on others too, when they
/// lend to this: as the machine's order says, or `VIRTAX_BORROW`, which names the address that each lends at and how much, in MiB, such as
/// `10.0.0.2:7404,16000 10.0.0.3:7404,8000`, and may say after that how much of its own this server gives to one machine
/// at most. `VIRTAX_BORROW_KEEP` names a directory for what the others hold then, so that they can be lost. The machine's
/// memory is plain then, whatever the worker gives it. Where it must not halt ([`carried::halts_stay_behind`]), its kernel
/// is told to look for work all the while.
pub fn borrows(memory: u64, most: u64, fittings: &mut Fittings) -> anyhow::Result<()> {
    spreads(memory, most, fittings)?;
    if fittings.wide.is_some() {
        gives_memory_back();
    }
    if fittings.wide.is_some() && carried::halts_stay_behind() {
        never_halts(&mut fittings.boot)?;
    }
    Ok(())
}

/// How long a server may be silent before the others take it for lost, where `VIRTAX_PORTAGE_PATIENCE` says so in seconds:
/// the machine's home waits so long for a server that lends, and that one twice as long for the home. A host that stands
/// still for some seconds now and then is not lost, and taking it for lost costs all that it had: that comes from the disk
/// then. The longer the patience, the later a machine goes on after a server that is truly gone.
pub fn patience() -> Option<std::time::Duration> {
    let said = std::env::var("VIRTAX_PORTAGE_PATIENCE").ok()?;
    let seconds = said
        .parse::<f64>()
        .ok()
        .filter(|seconds| (0.2..=120.0).contains(seconds));
    if seconds.is_none() {
        tracing::warn!(%said, "VIRTAX_PORTAGE_PATIENCE is not a number of seconds from 0.2 to 120: it is left as it is");
    }
    seconds.map(std::time::Duration::from_secs_f64)
}

/// Pages on their way between servers pass through this program's own memory, up to half a megabyte in one piece and on many
/// threads. The C library keeps for each thread the most that it ever needed at once, and that adds up to hundreds of
/// megabytes that nothing uses, on a server whose memory is counted: so it has two pools for all the threads. What is as
/// large as such a piece stays in a pool, though: got from the kernel and given back each time, every piece cost a fault for
/// each of its pages and stopped all the processors as it went, and a program that works through its memory in rows ran at
/// less than half its speed. Only what is larger than any piece goes straight back to the kernel.
pub fn gives_memory_back() {
    /// More than any piece of pages on their way, in bytes.
    const LARGE: libc::c_int = 4 << 20;
    /// A pool gives back what is free at its end beyond so many bytes.
    const KEPT: libc::c_int = 8 << 20;
    #[cfg(target_env = "gnu")]
    // SAFETY: mallopt only sets parameters of the allocator.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, LARGE);
        libc::mallopt(libc::M_TRIM_THRESHOLD, KEPT);
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
}

fn never_halts(boot: &mut Boot) -> anyhow::Result<()> {
    match boot {
        Boot::Kernel { command_line, .. } => command_line.push_str(" idle=poll"),
        Boot::Firmware { .. } => anyhow::bail!(
            "this server is a virtual machine with Intel's processors: a machine on several servers must not halt here, and \
             one that brings its own kernel cannot be told so"
        ),
    }
    Ok(())
}

fn spreads(memory: u64, most: u64, fittings: &mut Fittings) -> anyhow::Result<()> {
    let said = std::env::var("VIRTAX_BORROW").ok();
    let offer = match (fittings.wide.take(), said) {
        (Some(ordered), _) if ordered.home.is_some() => {
            fittings.memory = None;
            fittings.wide = Some(ordered);
            return Ok(());
        }
        (Some(ordered), _) => Some(Offer {
            lends: ordered.lends,
            key: ordered.key,
            own: u64::MAX,
            keep: ordered.keep,
        }),
        (None, Some(said)) => Some(Offer {
            keep: std::env::var_os("VIRTAX_BORROW_KEEP").map(PathBuf::from),
            ..Offer::read(&said, Key::told()?)?
        }),
        (None, None) => None,
    };
    // A machine that was saved goes on where its memory was brought to.
    let Some(offer) = offer.filter(|_| fittings.state.is_none()) else {
        return Ok(());
    };
    // It never grows larger than all of the servers together.
    let most = most.max(memory);
    let several = offer.lends.len() > 1;
    let here = left(&std::fs::read_to_string("/proc/meminfo")?, most, several);
    let here = here.context("this server does not say how much memory it has left")?;
    if let Some(home) = offer.home(memory, most, here)? {
        if let Some(keep) = &offer.keep {
            keeper::room(keep, most.min(offer.lent()))?;
        }
        tracing::info!(
            memory_mib = memory >> 20,
            most_mib = most >> 20,
            home_mib = home >> 20,
            lent_mib = offer.lent() >> 20,
            "the machine is larger than what this server has left, or may grow to be, and can live on others too"
        );
        fittings.memory = None;
        fittings.wide = Some(Ordered {
            lends: offer.lends,
            key: offer.key,
            home: Some(home),
            keep: offer.keep,
        });
    }
    Ok(())
}

impl Offer {
    fn read(said: &str, key: Key) -> anyhow::Result<Self> {
        let read = || {
            let mut words = said.split_whitespace();
            let first = words.next()?;
            let mut lends = vec![];
            // The first may say how much of its own this server gives.
            let (first, own) = match first.rsplit_once(',') {
                Some((lend, own)) if lend.contains(',') => {
                    (lend, own.parse::<u64>().ok()?.checked_mul(1 << 20)?)
                }
                _ => (first, u64::MAX),
            };
            for word in std::iter::once(first).chain(words) {
                lends.push(home::lends(word)?);
            }
            let keep = None;
            Some(Self {
                lends,
                key,
                own,
                keep,
            })
        };
        read().with_context(|| {
            format!("VIRTAX_BORROW is ADDRESS:PORT,MIB[,MIB] [ADDRESS:PORT,MIB ..], not {said:?}")
        })
    }

    fn lent(&self) -> u64 {
        self.lends.iter().map(|lends| lends.memory).sum()
    }

    /// What this server, which has `left`, holds of a machine of `memory` bytes that may grow to `most`; nothing when it
    /// holds all of it alone, however large that gets.
    fn home(&self, memory: u64, most: u64, left: u64) -> anyhow::Result<Option<u64>> {
        let here = left.min(self.own);
        if most <= here {
            return Ok(None);
        }
        anyhow::ensure!(
            memory <= here + self.lent(),
            "the machine has {} MiB, and this server has {} left and borrows {}",
            memory >> 20,
            here >> 20,
            self.lent() >> 20
        );
        Ok(Some(here))
    }
}

/// What a server with `total` bytes of memory needs beside its part of a machine of `memory` bytes, which `several` lend to
/// if it is the machine's home.
pub fn kept(total: u64, memory: u64, several: bool) -> u64 {
    KEPT.max(total / KEPT_PART) + pages::beside(memory, several) + behind(memory)
}

/// How much a server that lends may have of a machine of `memory` bytes that its home's disk does not have as it is.
pub fn behind(memory: u64) -> u64 {
    (memory / BEHIND_PART).clamp(BEHIND_LEAST, BEHIND_MOST)
}

/// How much of a machine of `memory` bytes a server can hold, in whole chunks, as its /proc/meminfo has it; `several` as
/// for [`kept`].
fn left(meminfo: &str, memory: u64, several: bool) -> Option<u64> {
    let field = |name: &str| -> Option<u64> {
        let line = meminfo.lines().find_map(|line| line.strip_prefix(name))?;
        let kib: u64 = line.split_whitespace().next()?.parse().ok()?;
        Some(kib << 10)
    };
    let kept = kept(field("MemTotal:")?, memory, several);
    let left = field("MemAvailable:")?.saturating_sub(kept);
    Some(left / pages::CHUNK as u64 * pages::CHUNK as u64)
}

/// This server's part of the machine, once it has one: what the machine's threads reach it by never keeps it.
type Lying = OnceLock<Weak<Side>>;

/// The machine's memory watched, from before anything is written into it; on several servers once it is spread.
pub struct Laid {
    /// How much of the machine its home has at most, the servers that lend to it, and what the disk has of what they
    /// hold: known to the home alone.
    home: u64,
    lends: Vec<Lends>,
    key: Key,
    keeper: Option<Keeper>,
    /// What the machine is shown beside its memory, and where: the same on all servers.
    shown: Option<(u64, Arc<Mapping>)>,
    pages: Arc<Pages>,
    side: Arc<Lying>,
    threads: Arc<Threads>,
    stop: EventFd,
    watch: JoinHandle<()>,
}

/// How much of a machine its home can hold that has `held` of it already, and `more` for what it needs beside it; of one of
/// `memory` bytes, which `several` lend to, and no more than `most`.
fn holds(held: u64, more: u64, memory: u64, several: bool, most: u64) -> anyhow::Result<u64> {
    let left = left(&std::fs::read_to_string("/proc/meminfo")?, memory, several);
    let left = left.context("this server does not say how much memory it has left")?;
    Ok(most.min(held + left + more))
}

/// Has the threads of this program share what they take memory from. Each has its own else, and keeps as much there as it
/// ever had at a time: beside a machine that takes nearly all of a server, that is too much.
fn share_what_is_free() {
    #[cfg(target_env = "gnu")]
    // SAFETY: it sets a number for the allocator.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
}

/// Lays the memory of a machine that starts out for several servers, `size` bytes when it is as large as it can grow.
pub fn lay(guest: &GuestMemoryMmap, size: u64, ordered: Ordered) -> anyhow::Result<Laid> {
    share_what_is_free();
    let home = ordered.home;
    let home = home.context("nobody said how much of the machine is here")?;
    anyhow::ensure!(
        ordered.holds() >= size,
        "the machine's servers give {} MiB, less than its {}",
        ordered.holds() >> 20,
        size >> 20
    );
    anyhow::ensure!(
        ordered.lends.len() <= usize::from(DISK - LENDS),
        "{} servers are more than can lend to a machine",
        ordered.lends.len()
    );
    let lent = ordered.lends.iter().map(|lends| lends.memory).sum();
    let keeper = match &ordered.keep {
        Some(keep) => match Keeper::new(keep, size, size.min(lent)) {
            Ok(keeper) => Some(keeper),
            Err(error) => {
                tracing::warn!(
                    error = format!("{error:#}"),
                    "what other servers hold of the machine is on no disk: it ends if one of them is lost"
                );
                None
            }
        },
        None => None,
    };
    // Those that lend come to it as they are there.
    let disk = keeper.as_ref().map(|_| (DISK, size));
    let laid = lay_as(HOME, guest, home, disk.as_slice(), ordered.lends.len())?;
    Ok(Laid {
        home,
        lends: ordered.lends,
        key: ordered.key,
        keeper,
        ..laid
    })
}

fn lay_as(
    me: Place,
    guest: &GuestMemoryMmap,
    room: u64,
    places: &[(Place, u64)],
    lend: usize,
) -> anyhow::Result<Laid> {
    let pages = Arc::new(Pages::new(me, guest, room, places, lend)?);
    // For a test: a server that lends has some of the machine's first pages before it knows what is whose.
    let strewn = std::env::var("VIRTAX_PORTAGE_STRAYS").ok();
    if me != HOME
        && let Some(count) = strewn.and_then(|count| count.parse().ok())
    {
        pages.strews(count);
    }
    let side = Arc::new(OnceLock::new());
    let stop = EventFd::new(EFD_NONBLOCK)?;
    let watch = {
        let (pages, side, stop) = (pages.clone(), side.clone(), stop.try_clone()?);
        std::thread::Builder::new()
            .name("portage-memory".into())
            .spawn(move || watches(&pages, &side, &stop))?
    };
    Ok(Laid {
        home: room,
        lends: Vec::new(),
        key: Key::default(),
        keeper: None,
        shown: None,
        pages,
        side,
        threads: Arc::default(),
        stop,
        watch,
    })
}

impl Laid {
    pub fn threads(&self) -> Arc<Threads> {
        self.threads.clone()
    }

    /// The machine is shown `mapping` at `at`, which it only reads.
    pub fn shows(&mut self, at: u64, mapping: Arc<Mapping>) {
        self.shown = Some((at, mapping));
    }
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
        let mut waiting = waiting.drain(..);
        while let Some(fault) = waiting.next() {
            match &side {
                Some(side) => again(side, || side.serve(fault, waiting.len(), &mut stuck)),
                // The machine is put together: all that it has so far is here.
                None => {
                    pages.notes("unplaced", fault.page, 1);
                    if pages.whose(fault.page) == NOBODY {
                        let _ = pages.take(fault.page, HOME);
                    }
                    let _ = pages.make(fault.page);
                }
            }
        }
        if let Some(side) = &side {
            again(side, || side.unstick(&mut stuck));
        }
    }
}

/// Does `act` once more each time a server is lost over it.
fn again(side: &Side, mut act: impl FnMut() -> Result<(), Trouble>) {
    while let Err(trouble) = act() {
        let lost = matches!(trouble, Trouble::Lost(..));
        if let Err(error) = side.bear(trouble) {
            side.fail(&error);
            return;
        }
        if !lost {
            return;
        }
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
        let home = |gib: u64| offer.home(gib * GIB, gib * GIB, 3 * GIB);
        assert_eq!(home(3).unwrap(), None);
        assert_eq!(home(6).unwrap(), Some(3 * GIB));
        assert_eq!(home(7).unwrap(), Some(3 * GIB));
        // One that fits now and may not later can live on both from the start.
        assert_eq!(offer.home(GIB, 9 * GIB, 3 * GIB).unwrap(), Some(3 * GIB));
        assert_eq!(offer.home(GIB, 3 * GIB, 3 * GIB).unwrap(), None);
        let refused = home(8).unwrap_err().to_string();
        assert!(refused.contains("8192 MiB"), "{refused}");
        let capped = |own: &str, gib: u64| {
            let offer = read(&format!("10.0.0.2:7404,4096,{own}")).unwrap();
            offer
                .home(gib * GIB, gib * GIB, 3 * GIB)
                .unwrap()
                .map(|home| home / GIB)
        };
        assert_eq!(capped("2048", 2), None);
        assert_eq!(capped("2048", 3), Some(2), "no more than it may give");
        assert_eq!(capped("9216", 4), Some(3), "no more than it has");
        for unread in ["10.0.0.2,4096", "10.0.0.2:7404", "10.0.0.2:7404,1,2,3", ""] {
            assert!(read(unread).is_err());
        }
        let several = read("10.0.0.2:7404,4096,2048 10.0.0.3:7404,1024").unwrap();
        assert_eq!((several.lends.len(), several.own), (2, 2 * GIB));
        assert_eq!(
            several.home(7 * GIB, 7 * GIB, 3 * GIB).unwrap(),
            Some(2 * GIB)
        );
        assert!(several.home(8 * GIB, 8 * GIB, 3 * GIB).is_err());
    }

    #[test]
    fn a_machine_that_must_not_halt_is_told_so_or_is_not_started() {
        let file = || PathBuf::from("bzImage").into();
        let mut kernel = Boot::Kernel {
            kernel: file(),
            command_line: String::from("console=ttyS0"),
            initramfs: None,
        };
        never_halts(&mut kernel).unwrap();
        assert!(
            matches!(kernel, Boot::Kernel { command_line, .. } if command_line == "console=ttyS0 idle=poll")
        );
        assert!(never_halts(&mut Boot::Firmware { firmware: file() }).is_err());
    }

    #[test]
    fn a_server_keeps_memory_for_itself_and_more_of_it_for_a_larger_machine() {
        let says = |total: u64, available: u64, memory: u64| {
            let meminfo =
                format!("MemTotal: {total} kB\nMemFree: 1 kB\nMemAvailable: {available} kB\n");
            left(&meminfo, memory, false)
        };
        let whole = |bytes: u64| bytes / pages::CHUNK as u64 * pages::CHUNK as u64;
        let own = pages::beside(6 * GIB, false) + behind(6 * GIB);
        assert_eq!(
            says(8 << 20, 7 << 20, 6 * GIB),
            Some(whole(7 * GIB - GIB / 4 - own))
        );
        assert_eq!(
            says(2 << 20, 1 << 20, 6 * GIB),
            Some(whole(GIB - KEPT - own))
        );
        assert_eq!(says(2 << 20, 1024, 6 * GIB), Some(0));
        assert_eq!(left("MemTotal: 1 kB\n", GIB, false), None);
        // Measured beside a server's part: 200 MiB for a machine of 1500 MiB, 410 for one of 6000, and 660 for one of
        // 34304 that kept few of the other server's pages.
        let mib = |memory: u64| pages::beside(memory << 20, false) >> 20;
        assert!((200..280).contains(&mib(1500)), "{}", mib(1500));
        assert!((410..480).contains(&mib(6000)), "{}", mib(6000));
        assert!((660..1024).contains(&mib(34304)), "{}", mib(34304));
    }
}
