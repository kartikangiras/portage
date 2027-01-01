//! Where each page of a machine that lives on several servers is.
//!
//! The machine's memory is laid out whole on each of its servers, and each page belongs to one of them. The machine's
//! memory is given out in chunks of 2 MiB, each to the server that the machine touched it on first, while that one has
//! room. A page of another server's is brought here when something here needs it, and from then on lies on both. The
//! machine's processors run on one server at a time, all of them, so a page on both is only ever changed on one: as they
//! leave, what changed since they came goes with them, and nothing else has to be kept the same.
//!
//! One server is the machine's home, and the others lend. Those that lend know of the home alone: it brings them what they
//! need of each other's. The home has one more place for pages, a file on its disk ([`super::keeper`]). What no server has
//! room for belongs there, and all that belonged to a server which was lost.
//!
//! What touches a page that is not here waits in the host's kernel (userfaultfd) until it is.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::Context;
use vm_memory::{GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};

use crate::vm::bus::lock;

mod busy;

#[cfg(test)]
use busy::AGAIN;
pub use busy::{AT_ONCE, BACK_AT_ONCE, Hand};

pub const PAGE: usize = 4096;
/// What goes along of a page that changed: the lines of it that did.
const LINE: usize = 64;
pub const CHUNK: usize = 2 << 20;
pub const PER_CHUNK: u32 = (CHUNK / PAGE) as u32;
/// The most pages brought here at once.
pub const MOST: u32 = 128;
/// Who goes through memory of another server's goes on when no more than so many pages that are here lie between.
const NEAR: u32 = 64;
/// How many that go through memory are followed at once: the machine's programs take turns on its processors.
const STREAMS: usize = 16;
/// What works through a chunk asks for its pages soon after each other: with no more than so many asks for others between.
/// What needs one here and one there asks for pages of any chunk again too, some time.
const SOON: u32 = 256;
/// How many crossings a page brought here is kept: this many at first, and twice as many as the last time when it is
/// needed again before that long has passed. A page that both servers need stays, and one that was needed once goes.
/// Where the processors seldom cross, what is brought meanwhile counts: as many pages as are kept at most for so many
/// crossings. What was needed long ago would stay otherwise, and what was brought just now would go for it.
const KEPT: u64 = 64;
const KEPT_MOST: u32 = 6;
/// The most pages of the other server's that are kept here: one in so many of the machine's, within these bounds. Each
/// is compared at every crossing, and takes this server's memory.
const KEPT_PART: u32 = 64;
const KEPT_LEAST_PAGES: u32 = 1024;
const KEPT_MOST_PAGES: u32 = 8192;
/// How many threads look for what changed of the pages on both as the processors leave, nothing else of the machine
/// running on this server then, and how many pages are worth one.
const LOOKING: usize = 4;
/// A page that did not change here at so many crossings in a row is sealed: the host tells of the first write into it,
/// and nobody looks at it until then. Twice as many each time that it was written into after all, for that is told
/// slowly.
const STILL: u16 = 64;
const BROKE_MOST: u8 = 5;
/// The most pages sealed as the processors leave once, and the most of the other server's that are kept here sealed:
/// one in so many of the machine's, up to a quarter of a gibibyte.
const SEALS: usize = 256;
const SEALED_PART: u32 = 32;
const SEALED_MOST_PAGES: u32 = 64 << 10;
/// How many chunks are looked at to see how much lies ahead of who works through memory.
const AHEAD: usize = 64;
/// How much of its room a server keeps, as long as another one has more, for pages that it comes to use and others have:
/// one page in so many, up to a gibibyte. Without that each would cost one of its own that had better stay.
const SPARE_PART: u32 = 32;
const SPARE_MOST: u32 = 256 << 10;
/// What this vmm takes by itself, with what waits to be written to the disk, and what is noted of each page of the machine,
/// in bytes: here, and by the kernel in its tables for the two places that have it, for KVM and for the file that it lies in.
const OWN: u64 = 128 << 20;
const NOTED: u64 = 64;
const WORTH_LOOKING: usize = 256;

/// How many of the other server's pages are kept here at most of a machine that has `pages`, and how many sealed.
fn most_kept(pages: u32) -> u32 {
    (pages / KEPT_PART).clamp(KEPT_LEAST_PAGES, KEPT_MOST_PAGES)
}

fn most_sealed(pages: u32) -> u32 {
    (pages / SEALED_PART).min(SEALED_MOST_PAGES)
}

/// What a server needs beside its part of a machine of `memory` bytes: this vmm's own, what is noted of each page, and
/// the other server's pages that are kept here, of which twice as many are until the processors leave. The home of one that
/// `several` lend to has as many again, for what they have of each other's is there too.
pub fn beside(memory: u64, several: bool) -> u64 {
    let pages = u32::try_from(memory / PAGE as u64).unwrap_or(u32::MAX);
    let kept = 2 * u64::from(most_kept(pages)) + u64::from(most_sealed(pages));
    let kept = kept << u32::from(several);
    OWN + u64::from(pages) * NOTED + kept * PAGE as u64
}

/// A place that pages of the machine belong to, by a number that is the same on all of its servers.
pub type Place = u8;
/// No place yet: the machine never touched them.
pub const NOBODY: Place = 0;
/// The server that has the machine's devices, and where it starts.
pub const HOME: Place = 1;
/// The first of the servers that lend. The others have the numbers after it.
pub const LENDS: Place = 2;
/// The file on the home's disk.
pub const DISK: Place = Place::MAX;

/// Pages that are as far from each other each, some of them left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub first: u32,
    pub step: i32,
    /// Which of the pages from the first on there are, a bit for each, the first's the lowest.
    pub which: u128,
}

impl Run {
    /// All pages from the `first` on, `count` of them, at most [`MOST`].
    pub fn new(first: u32, count: u32, step: i32) -> Self {
        let which = match count.min(MOST) {
            0 => 0,
            count => u128::MAX >> (MOST - count),
        };
        Self { first, step, which }
    }

    fn page(self, nth: u32) -> u32 {
        let far = nth.cast_signed().wrapping_mul(self.step);
        self.first.wrapping_add_signed(far)
    }

    pub fn pages(self) -> impl Iterator<Item = u32> {
        let mut left = self.which;
        std::iter::from_fn(move || {
            let nth = (left != 0).then(|| left.trailing_zeros())?;
            left &= left - 1;
            Some(self.page(nth))
        })
    }

    pub fn count(self) -> u32 {
        self.which.count_ones()
    }

    /// How far it goes, those that are left out counted too.
    pub fn length(self) -> u32 {
        MOST - self.which.leading_zeros()
    }

    /// Those of its pages that `keeps` says yes to, from the first of these on.
    fn only(self, keeps: impl Fn(u32) -> bool) -> Self {
        let bits = (0..self.length()).filter(|nth| self.which >> nth & 1 != 0);
        let which = bits.filter(|nth| keeps(self.page(*nth)));
        let which = which.fold(0u128, |which, nth| which | 1 << nth);
        let skipped = if which == 0 {
            0
        } else {
            which.trailing_zeros()
        };
        Self {
            first: self.page(skipped),
            which: which >> skipped,
            ..self
        }
    }
}

/// How something in the machine goes through memory of the other server's, whatever processor it is on.
#[derive(Clone, Copy)]
struct Stream {
    /// The page it last asked for, and how far that was from the one before.
    last: u32,
    step: i32,
    /// Which ask of all that was, and which its first one, by which it is known.
    asked: u32,
    first: u32,
    /// How far from each other the pages were that it was brought then, and the one it asks for next if it goes on.
    by: i32,
    next: u32,
    /// How often in a row it went on.
    run: u32,
}

impl Default for Stream {
    fn default() -> Self {
        Self {
            last: 0,
            step: 0,
            asked: 0,
            first: 0,
            by: 1,
            next: u32::MAX,
            run: 0,
        }
    }
}

impl Stream {
    /// It asks for `page`: how far from each other the pages are that it is likely to need, and how many it needs. What
    /// is read of a file, or of a database, is seldom less than two.
    fn asks(&mut self, page: u32) -> (i32, u32) {
        let step = page.wrapping_sub(self.last).cast_signed();
        let steps = step == self.step && step != 0;
        self.run = match page == self.next || steps {
            true => self.run + 1,
            false => 0,
        };
        if page != self.next {
            self.by = if steps { step } else { 1 };
        }
        (self.last, self.step) = (page, step);
        let many = match self.run {
            0 => 2,
            1 => 4,
            2 => 16,
            3 => 64,
            _ => MOST,
        };
        (self.by, if self.by == 1 { many } else { many.min(16) })
    }
}

/// What works through memory of another place's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Works {
    /// By what it is known.
    pub what: u32,
    /// How many pages of that place's lie ahead of it, or around it, before those of others begin to be more.
    pub ahead: u32,
    /// Whether it goes from one to the next.
    pub in_a_row: bool,
}

/// What the memory here does about a page something here waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// It is this server's own: it is here, or was never written into and is made here.
    Mine,
    /// It is here: whoever waits goes on.
    Wake,
    /// It was asked for already, or is just going: whoever waits goes on once it is here, or gone.
    Coming,
    /// Its chunk belonged to nobody: this server's from now on.
    Take,
    /// It is another place's: it is brought here, and the rest of `run` with it, or the processors go there. `new` when
    /// its chunk belonged to nobody and becomes that place's; `much` when something works through the chunk.
    Bring {
        from: Place,
        run: Run,
        new: bool,
        much: Option<Works>,
    },
}

/// What was seen of a chunk of another place's.
#[derive(Clone, Copy)]
struct Seen {
    /// How many pages were brought for asks in it that went on from no other, each soon after the one before, which was
    /// the `asked`th of all.
    fresh: u32,
    asked: u32,
    /// Whether the machine goes through it from one page to the next, whether it works on it in any order, as far as is
    /// known, and how often it was in vain to go to it for that.
    through: bool,
    often: bool,
    vain: u8,
}

const NOTHING_SEEN: Seen = Seen {
    fresh: 0,
    asked: 0,
    through: false,
    often: false,
    vain: 0,
};

#[derive(Clone, Copy)]
struct Both {
    page: u32,
    /// Where in `was` it is as it was; NOWHERE for one that is sealed, which is what it was.
    slot: u32,
    /// The crossing at which it goes back, for one of the other place's.
    until: u64,
    /// At how many crossings in a row it had not changed here.
    still: u16,
}

/// The pages that are here and at one other place.
struct Share {
    with: Place,
    /// Each page's place in `both`, or in `sealed` and marked SEALED, and one: 0 for a page that is not at both.
    at: Vec<u32>,
    both: Vec<Both>,
    /// Those that the host watches: they went into it at the crossing `until`.
    sealed: Vec<Both>,
    /// How many of each are guests here, and belong to the other place; and how many of these a third place has from here,
    /// and cannot go before they are gone there.
    guests: [usize; 2],
    passed: [usize; 2],
    /// Each page of `both` as it was when the two places last had the same.
    was: Slots,
    /// The chunks that belong to somebody by now, of which the other place has not heard.
    news: Vec<u32>,
}

impl Share {
    fn new(with: Place, size: usize) -> io::Result<Self> {
        Ok(Self {
            with,
            at: vec![0; size / PAGE],
            both: Vec::new(),
            sealed: Vec::new(),
            guests: [0; 2],
            passed: [0; 2],
            was: Slots::new(size)?,
            news: Vec::new(),
        })
    }

    fn has(&self, page: u32) -> bool {
        self.at.get(page as usize).is_some_and(|at| *at != 0)
    }

    fn seals(&self, page: u32) -> bool {
        self.at
            .get(page as usize)
            .is_some_and(|at| at & SEALED != 0)
    }

    /// The page of `both` is at both places from now on, `sealed` or not; a `guest` here if it is the other's.
    fn add(&mut self, both: Both, sealed: bool, guest: bool) {
        self.guests[usize::from(sealed)] += usize::from(guest);
        let (list, mark) = match sealed {
            true => (&mut self.sealed, SEALED),
            false => (&mut self.both, 0),
        };
        self.at[both.page as usize] = (list.len() as u32 + 1) | mark;
        list.push(both);
    }

    /// How many guests can go that are looked at.
    fn going(&self) -> usize {
        self.guests[0] - self.passed[0]
    }

    /// `page`, at both and not sealed, as it was.
    fn was(&self, page: u32) -> Option<*mut u8> {
        let at = self.at.get(page as usize)?.checked_sub(1)?;
        self.both
            .get(at as usize)
            .map(|both| self.was.page(both.slot))
    }

    /// `page` is at both no more, if it was.
    fn remove(&mut self, page: u32, guest: bool) -> Option<Both> {
        let at = std::mem::take(self.at.get_mut(page as usize)?);
        let place = (at & !SEALED).checked_sub(1)?;
        let sealed = at & SEALED != 0;
        self.guests[usize::from(sealed)] -= usize::from(guest);
        let list = match sealed {
            true => &mut self.sealed,
            false => &mut self.both,
        };
        let both = list.swap_remove(place as usize);
        if let Some(moved) = list.get(place as usize) {
            self.at[moved.page as usize] = at;
        }
        if !sealed {
            self.was.free.push(both.slot);
        }
        Some(both)
    }
}

/// Room for pages: what one no longer takes the next one gets, so that no more is ever taken than there were at once.
struct Slots {
    area: Area,
    used: u32,
    free: Vec<u32>,
}

const NOWHERE: u32 = u32::MAX;

impl Slots {
    /// Room for as many pages as `size` bytes are.
    fn new(size: usize) -> io::Result<Self> {
        Ok(Self {
            area: Area::new(size, None)?,
            used: 0,
            free: Vec::new(),
        })
    }

    fn take(&mut self) -> u32 {
        self.free.pop().unwrap_or_else(|| {
            self.used += 1;
            self.used - 1
        })
    }

    fn page(&self, slot: u32) -> *mut u8 {
        self.area.page(slot)
    }
}

struct Table {
    me: Place,
    /// Whose each page is. A server that lends takes all that is not its own for the home's.
    owner: Vec<Place>,
    /// How many pages each place has of its own, and how many it has room for.
    held: [u32; 256],
    room: [u32; 256],
    shares: Vec<Share>,
    /// The pages that were asked for and are not here yet.
    coming: HashSet<u32>,
    /// At home, whether the disk has each page of another place's that is here otherwise than it is here.
    stale: Vec<bool>,
    /// How often each page was written into after it was sealed.
    broke: Vec<u8>,
    /// What the host tells of each chunk: of one that is this server's alone nothing, and it makes its pages by itself.
    told: Vec<u64>,
    /// Pages that are about to go to another place, or back there: whoever writes into one waits until they are gone, and
    /// none is asked for before that.
    going: HashSet<u32>,
    /// How long each page was last kept, as KEPT doubled so many times, and the crossing at which it went back.
    kept: Vec<u8>,
    went: Vec<u32>,
    /// When a processor last needed each page of another place's here, in milliseconds; and of the home's own when a server
    /// that lends last asked for it, with AGAIN if that was not for the first time.
    needed: Vec<u32>,
    seen: Vec<Seen>,
    /// Since the processors came here: who goes through memory, and the page that each thread last asked for.
    streams: Vec<Stream>,
    last: HashMap<i32, u32>,
    /// How often something here asked for pages of other places'.
    asks: u32,
    crossings: u64,
    /// How many pages were brought here to be kept, and how many of them count for a crossing.
    brought: u64,
    for_one: u64,
}

struct Stretch {
    host: usize,
    size: usize,
    offset: usize,
}

/// Whether `VIRTAX_PORTAGE_PROVE` is set, as a test does it: then it is noted what is done with the machine's first pages.
fn noting() -> bool {
    static NOTING: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *NOTING.get_or_init(|| std::env::var_os("VIRTAX_PORTAGE_PROVE").is_some())
}

/// Has the host lay the `size` bytes of a mapping from `at` on in single pages only, never many in one huge page. A host that
/// knows no huge pages refuses, and lays single ones anyway.
fn small(at: *mut libc::c_void, size: usize) {
    // SAFETY: madvise is told of a mapping that lives longer than the call, and touches none of its memory.
    let _ = unsafe { libc::madvise(at, size, libc::MADV_NOHUGEPAGE) };
}

/// A mapping of its own, unmapped as it goes.
struct Area {
    at: *mut u8,
    size: usize,
}

// SAFETY: the area is plain memory; what may be read or written of it when is the table's to say.
unsafe impl Send for Area {}
// SAFETY: as above.
unsafe impl Sync for Area {}

impl Area {
    fn new(size: usize, file: Option<&File>) -> io::Result<Self> {
        let (kind, fd) = match file {
            Some(file) => (libc::MAP_SHARED, file.as_raw_fd()),
            None => (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1),
        };
        // SAFETY: a new mapping at an address the kernel chooses, of a descriptor open for the call or of none.
        let at = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                kind | libc::MAP_NORESERVE,
                fd,
                0,
            )
        };
        if at == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            at: at.cast(),
            size,
        })
    }

    fn small(&self) {
        small(self.at.cast(), self.size);
    }

    fn page(&self, page: u32) -> *mut u8 {
        debug_assert!((page as usize) < self.size / PAGE);
        // SAFETY: the page lies inside the mapping.
        unsafe { self.at.add(page as usize * PAGE) }
    }
}

impl Drop for Area {
    fn drop(&mut self) {
        // SAFETY: the mapping was made in new and is unmapped once.
        unsafe { libc::munmap(self.at.cast(), self.size) };
    }
}

/// Pages that changed, which of their lines did, a bit for each, and these lines one after another.
#[derive(Default)]
pub struct Changed {
    pub pages: Vec<u32>,
    pub lines: Vec<u64>,
    pub contents: Vec<u8>,
}

impl Changed {
    fn add(&mut self, more: Self) {
        self.pages.extend(more.pages);
        self.lines.extend(more.lines);
        self.contents.extend(more.contents);
    }
}

/// What travels with the processors of the machine's memory, from one place to another.
#[derive(Default)]
pub struct Changes {
    /// The chunks that are somebody's by now.
    pub took: Vec<u32>,
    pub changed: Changed,
    /// The other place's pages that are kept here no longer.
    pub dropped: Vec<u32>,
    /// Those of them that the home's disk does not have as they are now.
    pub unkept: Vec<u32>,
}

/// The same as it is heard at the other place.
#[derive(Debug, Clone, Copy, Default)]
pub struct Heard<'a> {
    pub took: &'a [u32],
    pub pages: &'a [u32],
    pub lines: &'a [u64],
    pub contents: &'a [u8],
    pub dropped: &'a [u32],
    /// The pages of its own that came whole before that, for the home's disk.
    pub own: &'a [u32],
}

/// How many pages of the machine are whose, and how many are shared with this server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counts {
    pub home: u32,
    pub lent: Vec<(Place, u32)>,
    pub disk: u32,
    pub all: u32,
    pub both: u32,
    pub sealed: u32,
}

const SEALED: u32 = 1 << 31;

/// A page something here waits for, and the thread that does: for the page to be here, or to write into it, `sealed`.
#[derive(Debug, Clone, Copy)]
pub struct Fault {
    pub page: u32,
    pub sealed: bool,
    pub thread: i32,
}

pub struct Pages {
    me: Place,
    total: u32,
    /// How many servers lend to the machine, there or not. They share what is kept of others' pages.
    lend: u32,
    file: Arc<File>,
    /// The machine's memory as the machine itself reaches it: an access of a page that is not here waits.
    stretches: Vec<Stretch>,
    faults: Mutex<Option<Arc<OwnedFd>>>,
    /// The same memory as this module reaches it: never waits, and touches only what is here.
    plain: Area,
    /// Whether the host tells of writes into pages that are here.
    seals: bool,
    began: Instant,
    table: Mutex<Table>,
    /// Whether this server looked once for pages that the host has here and the table has not.
    swept: std::sync::atomic::AtomicBool,
    /// For a test: what was done with the machine's first pages here, the first few times.
    story: Mutex<Vec<String>>,
}

const UFFD_API: u64 = 0xaa;
const UFFDIO_API: libc::c_ulong = 0xc018_aa3f;
const UFFDIO_REGISTER: libc::c_ulong = 0xc020_aa00;
const UFFDIO_UNREGISTER: libc::c_ulong = 0x8010_aa01;
const UFFDIO_WAKE: libc::c_ulong = 0x8010_aa02;
const UFFDIO_COPY: libc::c_ulong = 0xc028_aa03;
const UFFDIO_WRITEPROTECT: libc::c_ulong = 0xc018_aa06;
/// What a range is watched for.
const MISSING: u64 = 1;
const WRITES: u64 = 1 << 1;
/// How pages are put or sealed.
const DONT_WAKE: u64 = 1;
const SEAL: u64 = 1;
const UNSEAL: u64 = 0;
/// What the host's kernel has to be able to: to tell of writes, too, into memory that is a file's.
const TELLS_WRITES: u64 = 1 | 1 << 12;
const MISSING_SHMEM: u64 = 1 << 5;
const THREAD_ID: u64 = 1 << 8;
/// The flag of a fault that is a write into a sealed page.
const INTO_SEALED: u64 = 1 << 1;
const PAGEFAULT: u8 = 0x12;
/// More descriptors than a monitor opens, and fewer than any host allows it.
const HIGHEST: RawFd = 1_000;

fn order<T>(faults: &OwnedFd, what: libc::c_ulong, argument: &mut T) -> io::Result<()> {
    // SAFETY: each of this module's calls passes the structure the named ioctl reads and writes, alive for the call.
    match unsafe { libc::ioctl(faults.as_raw_fd(), what, std::ptr::from_mut(argument)) } {
        result if result < 0 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

impl Table {
    /// Where in `shares` the pages are that `place` has too.
    fn share(&self, place: Place) -> Option<usize> {
        self.shares.iter().position(|share| share.with == place)
    }

    fn here(&self, page: u32) -> bool {
        self.owner.get(page as usize) == Some(&self.me)
            || self.shares.iter().any(|share| share.has(page))
    }

    /// Whether `place` has room for one more chunk; `well` when it still has some after that for what it comes to use of
    /// other places'.
    fn fits(&self, place: Place, well: bool) -> bool {
        let room = self.room[usize::from(place)];
        let spare = if well {
            (room / SPARE_PART).min(SPARE_MOST)
        } else {
            0
        };
        self.held[usize::from(place)] + PER_CHUNK + spare <= room
    }

    /// Who takes the chunk of `page`, which is nobody's, as this server, the home, sees it: itself, or else a lending server,
    /// as long as they have well enough room; then as long as they have any; and else the disk. Not `but`. Of the lending
    /// servers it is the one that has what lies beside the chunk, for what is used together shall lie together, and else the
    /// one that has the most of the machine already: one is full before the next begins, and what a program goes through in
    /// a row lies on few of them.
    fn takes(&self, page: u32, but: Place) -> Option<Place> {
        let has = |place: Place| self.held[usize::from(place)];
        let first = page / PER_CHUNK * PER_CHUNK;
        let beside = [first.checked_sub(1), first.checked_add(PER_CHUNK)];
        let beside = beside.map(|page| self.owner.get(page? as usize).copied());
        let others = self.shares.iter().map(|share| share.with);
        let others = others.filter(|with| *with != but);
        let fits = |well: bool| {
            let lends = others.clone();
            let lends = lends.filter(|with| *with != DISK && self.fits(*with, well));
            match self.fits(self.me, well) {
                true => Some(self.me),
                false => lends.max_by_key(|with| (beside.contains(&Some(*with)), has(*with))),
            }
        };
        let disk = || others.clone().find(|with| *with == DISK);
        fits(true).or_else(|| fits(false)).or_else(disk)
    }

    /// The chunk of `page`, nobody's until now, is `place`'s; the places that `know` are not told. False when it is
    /// somebody's already.
    fn belongs(&mut self, page: u32, place: Place, know: &[Place]) -> bool {
        let chunk = page / PER_CHUNK;
        let first = (chunk * PER_CHUNK) as usize;
        let end = (first + PER_CHUNK as usize).min(self.owner.len());
        let Some(pages) = self.owner.get_mut(first..end) else {
            return false;
        };
        if pages.iter().any(|owner| *owner != NOBODY) {
            return false;
        }
        pages.fill(place);
        self.held[usize::from(place)] += (end - first) as u32;
        for share in &mut self.shares {
            if share.with != DISK && share.with != place && !know.contains(&share.with) {
                share.news.push(chunk);
            }
        }
        true
    }

    fn add(&mut self, share: usize, both: Both, sealed: bool) {
        let guest = self.owner[both.page as usize] == self.shares[share].with;
        self.shares[share].add(both, sealed, guest);
        if let Some(passed) = self.passes(share, both.page) {
            *passed += 1;
        }
    }

    fn remove(&mut self, share: usize, page: u32) -> Option<Both> {
        let guest = *self.owner.get(page as usize)? == self.shares[share].with;
        if let Some(passed) = self.passes(share, page) {
            *passed -= 1;
        }
        self.shares[share].remove(page, guest)
    }

    /// The count of guests at a third place, if `page` is among them for no other reason than that `share` has it.
    fn passes(&mut self, share: usize, page: u32) -> Option<&mut usize> {
        if self.shares.len() == 1 || !self.shares[share].has(page) {
            return None;
        }
        let of = self.share(self.owner[page as usize])?;
        let others = self.shares.iter().enumerate();
        let others = others.filter(|(at, other)| *at != of && other.has(page));
        let others = others.count();
        let counts = match share == of {
            true => others > 0,
            false => others == 1 && self.shares[of].has(page),
        };
        let of = &mut self.shares[of];
        let sealed = usize::from(of.seals(page));
        counts.then_some(&mut of.passed[sealed])
    }

    /// How many guests of each share are at a third place, too: of those that are looked at, and of the sealed ones.
    fn passed(&self) -> Vec<[usize; 2]> {
        let third = |share: usize, both: &&Both| {
            let mut others = self.shares.iter().enumerate();
            self.owner[both.page as usize] == self.shares[share].with
                && others.any(|(at, other)| at != share && other.has(both.page))
        };
        let shares = self.shares.iter().enumerate();
        let passed = shares.map(|(at, share)| {
            [&share.both, &share.sealed]
                .map(|list| list.iter().filter(|both| third(at, both)).count())
        });
        passed.collect()
    }

    /// How many pages of the place `of` there are from `chunk` on, that one's among them, in the direction `by`, or else in
    /// both; as far as at least half of each chunk is that place's, and no further than AHEAD.
    fn ahead(&self, of: Place, chunk: usize, by: isize, in_a_row: bool) -> u32 {
        let has = |chunk: usize| {
            let first = chunk * PER_CHUNK as usize;
            let end = (first + PER_CHUNK as usize).min(self.owner.len());
            let pages = self.owner.get(first..end).unwrap_or_default();
            pages.iter().filter(|whose| **whose == of).count() as u32
        };
        let goes_on = |by: isize| {
            let chunks = (1..AHEAD as isize).map(|far| chunk.checked_add_signed(far * by));
            let pages = chunks.map(|chunk| chunk.map_or(0, has));
            pages
                .take_while(|pages| *pages * 2 >= PER_CHUNK)
                .sum::<u32>()
        };
        let back = if in_a_row { 0 } else { goes_on(-by) };
        has(chunk) + goes_on(by) + back
    }

    /// Who asks for `page`, by its place in `streams`: one that goes on with it, or else a new one, in place of the one that
    /// asked for nothing for the longest. How far it is from the page before is up to the `thread`.
    fn goes_on(&mut self, page: u32, thread: i32) -> usize {
        let last = self.last.insert(thread, page).unwrap_or_default();
        let next = |stream: &Stream| page == stream.next;
        // What lies between, if it is here, was gone through without asking for it.
        let near = |stream: &Stream| {
            let next = stream.next;
            page > next && page - next < NEAR && (next..page).all(|page| self.here(page))
        };
        let steps = |stream: &Stream| {
            stream.step != 0 && page.wrapping_sub(stream.last).cast_signed() == stream.step
        };
        let find = |goes_on: &dyn Fn(&Stream) -> bool| self.streams.iter().position(goes_on);
        let nears = find(&near);
        let at = find(&next).or(nears).or_else(|| find(&steps));
        let at = at.unwrap_or_else(|| {
            let asks = self.asks;
            let new = Stream {
                last,
                first: asks,
                ..Stream::default()
            };
            let each = self.streams.iter().enumerate();
            let oldest = each.max_by_key(|(_, stream)| asks.wrapping_sub(stream.asked));
            match oldest.map(|(at, _)| at) {
                Some(at) if self.streams.len() == STREAMS => {
                    self.streams[at] = new;
                    at
                }
                _ => {
                    self.streams.push(new);
                    self.streams.len() - 1
                }
            }
        });
        let stream = &mut self.streams[at];
        stream.asked = self.asks;
        if nears == Some(at) && stream.next != page {
            (stream.last, stream.next) = (page.wrapping_add_signed(-stream.step), page);
        }
        at
    }

    /// How many crossings there were, and what counts for one.
    fn time(&self) -> u64 {
        self.crossings + self.brought / self.for_one
    }

    /// The crossing at which `page`, brought here now, goes back: what is needed `once`, as far as is known, goes as
    /// the processors next leave.
    fn keep(&mut self, page: u32, once: bool) -> u64 {
        let now = self.time();
        self.brought += u64::from(!once);
        let (kept, went) = (&mut self.kept[page as usize], self.went[page as usize]);
        let away = now - u64::from(went);
        let again = went != 0 && away <= KEPT << *kept;
        *kept = match again {
            true => (*kept + 1).min(KEPT_MOST as u8),
            false => 0,
        };
        match again || !once {
            true => now + (KEPT << *kept),
            false => 0,
        }
    }

    /// Takes the guests out of the `both` of a share, or its `sealed`, that go back now: those whose time has come, and
    /// the next ones until at most `most` are left. One that a third place has from here stays as long as that has it.
    fn go_back(&mut self, share: usize, sealed: bool, most: u32) -> Vec<u32> {
        let time = self.time();
        let mine = &self.shares[share];
        let goes = |page: u32| {
            let mut others = self.shares.iter().enumerate();
            self.owner[page as usize] == mine.with
                && !others.any(|(at, other)| at != share && other.has(page))
        };
        let list = if sealed { &mine.sealed } else { &mine.both };
        let guests = list.iter().filter(|both| goes(both.page));
        let mut order: Vec<(u64, u32)> = guests.map(|both| (both.until, both.page)).collect();
        let over = order.len().saturating_sub(most as usize);
        if over > 0 {
            order.select_nth_unstable(over - 1);
        }
        let now = if sealed { 0 } else { time };
        let goes = order.iter().enumerate();
        let pages: Vec<u32> = goes
            .filter(|(at, (until, _))| *at < over || *until <= now)
            .map(|(_, (_, page))| *page)
            .collect();
        for &page in &pages {
            self.remove(share, page);
            self.went[page as usize] = time as u32;
        }
        pages
    }
}

impl Pages {
    /// The memory of a machine that starts now, all of it nobody's, as its server `me` has it: with `room` for so many
    /// bytes of it, and beside other `places` that have room for so many. So many servers `lend` to it, there or not yet.
    pub fn new(
        me: Place,
        guest: &GuestMemoryMmap,
        room: u64,
        places: &[(Place, u64)],
        lend: usize,
    ) -> anyhow::Result<Self> {
        let mut stretches = Vec::new();
        let mut file = None;
        for region in guest.iter() {
            let place = region
                .file_offset()
                .context("the machine's memory is no file, and cannot lie on several servers")?;
            stretches.push(Stretch {
                host: region.as_ptr().addr(),
                size: usize::try_from(region.len())?,
                offset: usize::try_from(place.start())?,
            });
            file = Some(place.arc().clone());
        }
        let file = file.context("the machine has no memory")?;
        let size: usize = stretches.iter().map(|stretch| stretch.size).sum();
        let total = u32::try_from(size / PAGE).context("the machine is too large to spread")?;
        anyhow::ensure!(total < SEALED, "the machine is too large to spread");
        let mut rooms = [0; 256];
        for (place, room) in places.iter().chain(&[(me, room)]) {
            rooms[usize::from(*place)] = whole_chunks(*room);
        }
        // Each page of the machine has to be the host's by itself. Where the host lays many into one large piece of its
        // own, a page that is not here comes with its neighbour, empty, and nobody is asked for it; and one that is given
        // back stays, emptied. That holds for both ways into this memory, the machine's and this module's.
        let plain = Area::new(size, Some(&file)).context("cannot map the machine's memory")?;
        plain.small();
        for stretch in &stretches {
            small(stretch.host as *mut libc::c_void, stretch.size);
        }
        let (faults, seals) = watch(&stretches)?;
        let told = if seals { MISSING | WRITES } else { MISSING };
        let shares = places.iter().map(|(with, _)| Share::new(*with, size));
        let shares = shares.collect::<io::Result<_>>();
        let chunks = size.div_ceil(CHUNK);
        let lend = u32::try_from(lend.max(1))?;
        // The home has what is kept of all that lend together, and each of these its part.
        let kept = most_kept(total) / if me == HOME { 1 } else { lend };
        Ok(Self {
            me,
            total,
            lend,
            plain,
            swept: std::sync::atomic::AtomicBool::new(false),
            story: Mutex::default(),
            file,
            stretches,
            faults: Mutex::new(Some(Arc::new(faults))),
            seals,
            began: Instant::now(),
            table: Mutex::new(Table {
                me,
                owner: vec![NOBODY; total as usize],
                held: [0; 256],
                room: rooms,
                shares: shares.context("cannot map what the memory was")?,
                coming: HashSet::new(),
                stale: vec![false; total as usize],
                broke: vec![0; total as usize],
                told: vec![told; chunks],
                going: HashSet::new(),
                kept: vec![0; total as usize],
                went: vec![0; total as usize],
                needed: vec![0; total as usize],
                seen: vec![NOTHING_SEEN; chunks],
                streams: Vec::with_capacity(STREAMS),
                last: HashMap::new(),
                asks: 0,
                crossings: 0,
                brought: 0,
                for_one: (u64::from(kept) / KEPT).max(1),
            }),
        })
    }

    /// The descriptor what waits is read from, while the memory is watched.
    pub fn faults(&self) -> Option<Arc<OwnedFd>> {
        lock(&self.faults).clone()
    }

    /// Watches the memory no longer: whatever waits goes on, with whatever is here. As the machine ends.
    pub fn let_go(&self) {
        lock(&self.faults).take();
    }

    /// What waits now, at most as many as `into` holds.
    pub fn waiting(&self, faults: &OwnedFd, into: &mut Vec<Fault>) {
        let mut messages = [[0u64; 4]; 16];
        // SAFETY: the array is valid for its whole length and outlives the call.
        let read = unsafe {
            libc::read(
                faults.as_raw_fd(),
                messages.as_mut_ptr().cast(),
                size_of_val(&messages),
            )
        };
        let count = usize::try_from(read).unwrap_or(0) / 32;
        for message in &messages[..count] {
            if message[0] as u8 != PAGEFAULT {
                continue;
            }
            // A page's fault: its flags, its address, and the thread that waits.
            if let Some(page) = self.page_at(message[2] as usize) {
                into.push(Fault {
                    page,
                    sealed: message[1] & INTO_SEALED != 0,
                    thread: message[3] as u32 as i32,
                });
            }
        }
    }

    fn page_at(&self, address: usize) -> Option<u32> {
        self.stretches
            .iter()
            .find(|stretch| (stretch.host..stretch.host + stretch.size).contains(&address))
            .map(|stretch| ((address - stretch.host + stretch.offset) / PAGE) as u32)
    }

    /// Where pages `page` on, `count` of them, lie as the machine reaches them: in one stretch, as a chunk does.
    fn host(&self, page: u32, count: u32) -> [u64; 2] {
        let at = page as usize * PAGE;
        let stretch = self
            .stretches
            .iter()
            .find(|stretch| (stretch.offset..stretch.offset + stretch.size).contains(&at));
        let Some(stretch) = stretch else {
            return [0, 0];
        };
        let from = at - stretch.offset;
        let size = (count as usize * PAGE).min(stretch.size - from);
        [(stretch.host + from) as u64, size as u64]
    }

    /// The pages of the machine's `slot`th stretch of memory that `written` has a bit for.
    pub fn of_slot(&self, slot: usize, written: &[u64]) -> impl Iterator<Item = u32> {
        let first = self.stretches.get(slot).map_or(0, |one| one.offset / PAGE) as u32;
        written.iter().enumerate().flat_map(move |(at, word)| {
            let (first, mut left) = (first + at as u32 * 64, *word);
            std::iter::from_fn(move || {
                let bit = (left != 0).then(|| left.trailing_zeros())?;
                left &= left - 1;
                Some(first + bit)
            })
        })
    }

    pub fn wake(&self, page: u32, count: u32) {
        if let Some(fd) = self.faults() {
            let _ = order(&fd, UFFDIO_WAKE, &mut self.host(page, count));
        }
    }

    /// Whose `page` is.
    pub fn whose(&self, page: u32) -> Place {
        let table = lock(&self.table);
        table.owner.get(page as usize).copied().unwrap_or(NOBODY)
    }

    /// What to do about `page`, which `thread` waits for here, that of a `processor` or of a device.
    pub fn choose(&self, page: u32, thread: i32, processor: bool) -> Choice {
        let mut table = lock(&self.table);
        let table = &mut *table;
        if table.coming.contains(&page) || table.going.contains(&page) {
            return Choice::Coming;
        }
        let owner = table.owner[page as usize];
        if owner == self.me {
            return Choice::Mine;
        }
        if table.here(page) {
            return Choice::Wake;
        }
        let new = owner == NOBODY;
        let from = match new {
            true if self.me != HOME && table.fits(self.me, false) => return Choice::Take,
            _ if self.me != HOME => HOME,
            true => match table.takes(page, NOBODY) {
                Some(place) if place != self.me => place,
                _ => return Choice::Take,
            },
            false => owner,
        };
        table.asks = table.asks.wrapping_add(1);
        let at = table.goes_on(page, thread);
        let stream = &mut table.streams[at];
        let (step, likely) = stream.asks(page);
        let (goes_on, through) = (stream.run >= 1, step == 1 && stream.run >= 4);
        let chunk = (page / PER_CHUNK) as usize;
        let first = chunk * PER_CHUNK as usize;
        let end = (first + PER_CHUNK as usize).min(table.owner.len());
        let theirs = table.owner[first..end].iter();
        let theirs = theirs.filter(|whose| **whose == owner).count();
        let beside = [chunk.wrapping_sub(1), chunk + 1].iter().any(|at| {
            let first = at.checked_mul(PER_CHUNK as usize);
            let whose = first.and_then(|first| table.owner.get(first));
            whose == Some(&owner) && table.seen[*at].often
        });
        let seen = &mut table.seen[chunk];
        if table.asks.wrapping_sub(seen.asked) > SOON {
            seen.fresh = 0;
        }
        seen.asked = table.asks;
        if processor && !new && from != DISK {
            let fresh = seen.fresh >> seen.vain;
            seen.through |= through;
            seen.often |= fresh >= 96 || (beside && fresh >= 8);
        }
        let likely = likely.max(if seen.fresh >= 64 { 16 } else { 1 });
        let there = |page: u32| {
            let theirs = match new {
                true => (page / PER_CHUNK) as usize == chunk && page < self.total,
                false => table.owner.get(page as usize) == Some(&owner),
            };
            // One that is going is here still, whatever the table says: it would be taken away once it had come again.
            let moves = table.coming.contains(&page) || table.going.contains(&page);
            theirs && !moves && !table.here(page)
        };
        let likely = Run::new(page, likely, step);
        let run = likely.only(there);
        // It goes on with the first page after those that are here, or soon are.
        let soon = |page: u32| there(page) || table.here(page) || table.coming.contains(&page);
        let ends = (0..likely.length()).map(|nth| likely.page(nth));
        let next = ends.into_iter().find(|page| !soon(*page));
        table.streams[at].next = next.unwrap_or_else(|| likely.page(likely.length()));
        let seen = &mut table.seen[chunk];
        if !goes_on {
            seen.fresh += run.count();
        }
        // One that needs a page here and there does not go through what another one went through. And where most of what is
        // around it lies here, it is quicker to bring the rest than to go.
        let works = seen.often || (seen.through && goes_on);
        let in_a_row = !seen.often;
        let much = works && from != DISK && theirs * 2 >= end - first;
        let much = much.then(|| Works {
            what: table.streams[at].first,
            ahead: table.ahead(from, chunk, if step < 0 { -1 } else { 1 }, in_a_row),
            in_a_row,
        });
        Choice::Bring {
            from,
            run,
            new,
            much,
        }
    }

    /// The place that has more than half of what the machine has anywhere, if one has.
    pub fn mostly(&self) -> Option<Place> {
        let table = lock(&self.table);
        let has = |place: Place| u64::from(table.held[usize::from(place)]);
        let most = (HOME..=DISK).max_by_key(|place| has(*place))?;
        (has(most) * 2 > (HOME..=DISK).map(has).sum()).then_some(most)
    }

    /// The place of whose pages twice as many are here as are kept when the processors next leave.
    pub fn full(&self) -> Option<Place> {
        self.fuller(2.0)
    }

    /// The place of whose pages more than so many times as many are here as are kept, and the most of all. Those that a
    /// third place has from here do not count: they could not go.
    pub fn fuller(&self, times: f64) -> Option<Place> {
        let table = lock(&self.table);
        let most = (f64::from(self.most()) * times) as usize;
        let full = table.shares.iter().max_by_key(|share| share.going())?;
        (full.going() > most).then_some(full.with)
    }

    /// How many pages of one other place's are kept here at most.
    fn most(&self) -> u32 {
        most_kept(self.total) / self.lend
    }

    /// It was in vain that the processors went to the chunk of `page`: next time more has to speak for it. What they
    /// worked through before they do not work through now.
    pub fn in_vain(&self, page: u32) {
        let mut table = lock(&self.table);
        for seen in &mut table.seen {
            (seen.through, seen.often) = (false, false);
        }
        if let Some(seen) = table.seen.get_mut((page / PER_CHUNK) as usize) {
            seen.vain = (seen.vain + 1).min(3);
        }
    }

    /// Makes the chunk of `page` this server's: the host gives its pages as they are touched. `by` knows of it: this
    /// server, or the other that asked for it.
    pub fn take(&self, page: u32, by: Place) -> io::Result<()> {
        let fd = self.faults();
        let mut table = lock(&self.table);
        if !table.belongs(page, self.me, &[by]) {
            return Ok(());
        }
        let chunk = page / PER_CHUNK;
        self.notes("take", chunk * PER_CHUNK, PER_CHUNK as usize);
        if let Some(fd) = fd {
            order(
                &fd,
                UFFDIO_UNREGISTER,
                &mut self.host(chunk * PER_CHUNK, PER_CHUNK),
            )?;
            table.told[chunk as usize] = 0;
        }
        Ok(())
    }

    /// Has the host tell of `what` in `chunk` from now on, if it does not yet.
    fn watches(&self, table: &mut Table, chunk: u32, what: u64) -> io::Result<()> {
        let told = &mut table.told[chunk as usize];
        let (true, Some(fd)) = (*told & what != what, self.faults()) else {
            return Ok(());
        };
        let [at, size] = self.host(chunk * PER_CHUNK, PER_CHUNK);
        order(&fd, UFFDIO_REGISTER, &mut [at, size, *told | what, 0])?;
        *told |= what;
        Ok(())
    }

    /// Who is to have the chunk of `page`, which the server `by` asks for as nobody's: whoever has room for it, and else
    /// this server. None when it is somebody's after all.
    pub fn taker(&self, page: u32, by: Place) -> Option<Place> {
        let table = lock(&self.table);
        if table.owner.get(page as usize) != Some(&NOBODY) {
            return None;
        }
        Some(table.takes(page, by).unwrap_or(self.me))
    }

    /// The chunk of `page`, nobody's until now, is `place`'s, and `by` had asked for it.
    pub fn leave_to(&self, page: u32, place: Place, by: Place) {
        lock(&self.table).belongs(page, place, &[by]);
    }

    /// Has `page`, this server's own, be here for whoever waits for it: nobody ever wrote into one that is not.
    pub fn make(&self, page: u32) -> io::Result<()> {
        self.notes("make", page, 1);
        match self.copy(page, &[0; PAGE]) {
            // The host gives the pages of a chunk that is this server's alone by itself.
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => {}
            made => made?,
        }
        self.wake(page, 1);
        Ok(())
    }

    /// Puts `contents` where the pages from `page` on lie, as far as they are not here: each is here whole or not at
    /// all to whatever touches it. What waits for them is not told.
    fn copy(&self, page: u32, contents: &[u8]) -> io::Result<()> {
        let Some(fd) = self.faults() else {
            return Ok(());
        };
        let mut left = contents;
        while !left.is_empty() {
            let page = page + ((contents.len() - left.len()) / PAGE) as u32;
            // The host takes no more at once than what it tells the same of.
            let chunk = PER_CHUNK - page % PER_CHUNK;
            let [to, size] = self.host(page, chunk.min((left.len() / PAGE) as u32));
            let mut copy = [to, left.as_ptr().addr() as u64, size, DONT_WAKE, 0];
            let done = match order(&fd, UFFDIO_COPY, &mut copy) {
                Ok(()) => size,
                Err(error) if error.raw_os_error() == Some(libc::EAGAIN) => {
                    copy[4].cast_signed().max(0).cast_unsigned()
                }
                Err(error) if error.raw_os_error() == Some(libc::EEXIST) => {
                    self.notes("exists", page, 1);
                    PAGE as u64
                }
                Err(error) => return Err(error),
            };
            left = &left[done as usize..];
        }
        Ok(())
    }

    /// The pages of `run` were asked of the place `from`; `new` when their chunk was nobody's: it is that place's.
    pub fn asked(&self, from: Place, run: Run, new: bool) {
        let mut table = lock(&self.table);
        if new {
            table.belongs(run.first, from, &[from]);
        }
        table.coming.extend(run.pages());
    }

    /// The pages of `run` do not come: whoever waits for them asks again.
    pub fn missed(&self, run: Run) {
        let mut table = lock(&self.table);
        for page in run.pages() {
            table.coming.remove(&page);
        }
        drop(table);
        self.wake_all(run);
    }

    /// Whether any page of `run` is on its way here.
    pub fn comes(&self, run: Run) -> bool {
        let table = lock(&self.table);
        run.pages().any(|page| table.coming.contains(&page))
    }

    fn wake_all(&self, run: Run) {
        let pages: Vec<u32> = run.pages().collect();
        for part in pages.chunk_by(|page, next| *next == page + 1) {
            self.wake(part[0], part.len() as u32);
        }
    }

    /// Puts `contents`, the pages of `run` of the place `from`, here: at both from now on. `processor` when one waits
    /// for them, and not a device or another server.
    pub fn put(&self, from: Place, run: Run, contents: &[u8], processor: bool) -> io::Result<()> {
        let pages: Vec<u32> = run.pages().collect();
        let mut left = contents;
        for part in pages.chunk_by(|page, next| *next == page + 1) {
            let (these, rest) = left.split_at(part.len() * PAGE);
            self.copy(part[0], these)?;
            left = rest;
        }
        // What many are brought of at a time the machine works through.
        let once = !processor || (run.length() >= 16 && run.step == 1);
        {
            let mut table = lock(&self.table);
            let table = &mut *table;
            let share = table.share(from).ok_or(io::ErrorKind::NotFound)?;
            for (page, contents) in run.pages().zip(contents.as_chunks::<PAGE>().0) {
                table.coming.remove(&page);
                if table.shares[share].has(page) {
                    continue;
                }
                table.stale[page as usize] = false;
                let until = table.keep(page, once);
                self.share(table, share, page, until, contents);
            }
        }
        self.wake_all(run);
        Ok(())
    }

    /// `page` is at both places of `share` from now on, and was `contents` as the processors last crossed: it may be
    /// another by now, for one that runs did not wait. `until` is the crossing at which it goes back, for a guest.
    fn share(&self, table: &mut Table, share: usize, page: u32, until: u64, contents: &[u8; PAGE]) {
        let was = &mut table.shares[share].was;
        let slot = was.take();
        // SAFETY: a whole page of the area, which nobody reads before the page is at both.
        unsafe { std::ptr::copy_nonoverlapping(contents.as_ptr(), was.page(slot), PAGE) };
        let both = Both {
            page,
            slot,
            until,
            still: 0,
        };
        table.add(share, both, false);
    }

    /// The first pages of `run` that have to be brought here before another server can have them, and whose they are.
    pub fn missing(&self, run: Run) -> Option<(Place, Run)> {
        let table = lock(&self.table);
        let first = run.pages().find(|page| !table.here(*page))?;
        let whose = *table.owner.get(first as usize)?;
        let same = |page: u32| table.owner.get(page as usize) == Some(&whose);
        let run = run.only(|page| same(page) && !table.here(page));
        (whose != NOBODY).then_some((whose, run))
    }

    /// Gives the server `to` the pages of `run`, which are here and not its own: at both from now on.
    pub fn give(&self, to: Place, run: Run, into: &mut Vec<u8>) -> anyhow::Result<()> {
        let mut table = lock(&self.table);
        let table = &mut *table;
        let share = table.share(to).context("a stranger asks for pages")?;
        self.notes("give", run.first, run.count() as usize);
        into.clear();
        for page in run.pages() {
            let whose = table.owner.get(page as usize);
            anyhow::ensure!(
                whose.is_some_and(|whose| *whose != to) && table.here(page),
                "the other server asks for the page {page:#x}, which is not here"
            );
            // SAFETY: a whole page that is here, and stays as it is while the processors are away.
            let contents = unsafe { &*self.plain.page(page).cast::<[u8; PAGE]>() };
            into.extend_from_slice(contents);
            if !table.shares[share].has(page) {
                self.share(table, share, page, u64::MAX, contents);
            }
        }
        Ok(())
    }

    /// What of the memory goes to `place` as the processors leave for it, once nothing here changes it any more.
    pub fn leave(&self, place: Place) -> Changes {
        let mut table = lock(&self.table);
        let table = &mut *table;
        let Some(share) = table.share(place) else {
            return Changes::default();
        };
        if place != DISK {
            table.crossings += 1;
            table.asks = table.asks.wrapping_add(SOON);
            table.streams.clear();
            table.last.clear();
        }
        let Share { both, was, .. } = &mut table.shares[share];
        let changed = self.changed(both, was);
        for &page in &changed.pages {
            table.stale[page as usize] = true;
        }
        let mut dropped = table.go_back(share, false, self.most());
        let sealed = most_sealed(self.total) / self.lend;
        dropped.extend(table.go_back(share, true, sealed));
        let unkept = dropped.iter().copied();
        Changes {
            unkept: unkept
                .filter(|page| std::mem::take(&mut table.stale[*page as usize]))
                .collect(),
            took: std::mem::take(&mut table.shares[share].news),
            changed,
            dropped,
        }
    }

    /// Seals the pages shared with `place` that did not change here for long, once the processors are away: nothing
    /// writes into them then.
    pub fn seal(&self, place: Place) {
        let (true, Some(fd)) = (self.seals, self.faults()) else {
            return;
        };
        let mut table = lock(&self.table);
        let table = &mut *table;
        let Some(share) = table.share(place) else {
            return;
        };
        let still = table.shares[share].both.iter().filter(|both| {
            let broke = table.broke[both.page as usize];
            both.still >= STILL << broke
        });
        let mut still: Vec<u32> = still.take(SEALS).map(|both| both.page).collect();
        still.sort_unstable();
        for run in still.chunk_by(|page, next| *next == page + 1 && next % PER_CHUNK != 0) {
            let (first, count) = (run[0], run.len());
            if self.watches(table, first / PER_CHUNK, WRITES).is_err() {
                continue;
            }
            let [at, size] = self.host(first, count as u32);
            if order(&fd, UFFDIO_WRITEPROTECT, &mut [at, size, SEAL]).is_err() {
                continue;
            }
            for &page in run {
                if let Some(both) = table.remove(share, page) {
                    let (slot, until) = (NOWHERE, table.crossings);
                    table.add(
                        share,
                        Both {
                            slot,
                            until,
                            ..both
                        },
                        true,
                    );
                }
            }
        }
    }

    /// `page` is sealed no longer: it is looked at again wherever it was, and was what it is now. Whether it was sealed.
    fn open(&self, table: &mut Table, page: u32, but: Option<usize>) -> bool {
        let mut was = false;
        for share in 0..table.shares.len() {
            if Some(share) == but || !table.shares[share].seals(page) {
                continue;
            }
            table.remove(share, page);
            let until = match table.owner[page as usize] == table.shares[share].with {
                true => table.keep(page, false),
                false => u64::MAX,
            };
            // SAFETY: a whole page that is here, and sealed still.
            let contents = unsafe { &*self.plain.page(page).cast::<[u8; PAGE]>() };
            self.share(table, share, page, until, contents);
            was = true;
        }
        was
    }

    /// Lets who writes into `page`, which was sealed, go on: it is looked at again from now on.
    pub fn unseal(&self, page: u32) {
        let mut table = lock(&self.table);
        let table = &mut *table;
        // One that is about to go is let on with the others, once they are gone.
        if table.going.contains(&page) {
            return;
        }
        if self.open(table, page, None) {
            let broke = &mut table.broke[page as usize];
            *broke = (*broke + 1).min(BROKE_MOST);
        }
        if let Some(fd) = self.faults() {
            let [at, size] = self.host(page, 1);
            let _ = order(&fd, UFFDIO_WRITEPROTECT, &mut [at, size, UNSEAL]);
        }
    }

    /// What changed of the pages of `both` since the processors last crossed: what they are now is what they `was` from
    /// here on.
    fn changed(&self, both: &mut [Both], was: &Slots) -> Changed {
        let look = |part: &Mutex<&mut [Both]>| {
            let mut changed = Changed::default();
            for both in lock(part).iter_mut() {
                let lines = self.lines(both.page, was.page(both.slot), &mut changed.contents);
                if lines == 0 {
                    both.still = both.still.saturating_add(1);
                } else {
                    both.still = 0;
                    changed.pages.push(both.page);
                    changed.lines.push(lines);
                }
            }
            changed
        };
        let part = both.len().div_ceil(LOOKING).max(WORTH_LOOKING);
        let parts: Vec<_> = both.chunks_mut(part).map(Mutex::new).collect();
        std::thread::scope(|scope| {
            let looks = parts.iter().skip(1).map(|part| {
                let name = String::from("portage-look");
                let looks = std::thread::Builder::new().name(name);
                (part, looks.spawn_scoped(scope, move || look(part)))
            });
            let looking: Vec<_> = looks.collect();
            let mut changed = parts.first().map(look).unwrap_or_default();
            for (part, looks) in looking {
                changed.add(match looks.map(std::thread::ScopedJoinHandle::join) {
                    Ok(Ok(found)) => found,
                    Ok(Err(panic)) => std::panic::resume_unwind(panic),
                    // This server gives no thread more: it is looked at here.
                    Err(_) => look(part),
                });
            }
            changed
        })
    }

    /// Which lines of `page`, at both places, are others than they `was`, a bit for each: they are added to `into`, and
    /// were what they are now from here on.
    fn lines(&self, page: u32, was: *mut u8, into: &mut Vec<u8>) -> u64 {
        // SAFETY: both are whole pages, of the machine's memory and of what is kept of it; nothing changes the first now,
        // and nobody else has the second.
        let (now, was) = unsafe {
            (
                &*self.plain.page(page).cast::<[u8; PAGE]>(),
                &mut *was.cast::<[u8; PAGE]>(),
            )
        };
        let mut lines = 0;
        if now != was {
            let both = now
                .as_chunks::<LINE>()
                .0
                .iter()
                .zip(was.as_chunks_mut::<LINE>().0);
            for (at, (now, was)) in both.enumerate().filter(|(_, (now, was))| now != was) {
                lines |= 1 << at;
                into.extend_from_slice(now);
                *was = *now;
            }
        }
        lines
    }

    /// Gives back to the host the `pages`, another place's, that are here no longer.
    pub fn forget(&self, pages: &[u32]) {
        for (from, count) in runs(&mut pages.to_vec()) {
            self.notes("forget", from, count);
            // SAFETY: fallocate takes an open descriptor and plain numbers.
            let done = unsafe {
                libc::fallocate(
                    self.file.as_raw_fd(),
                    libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                    i64::from(from) * PAGE as i64,
                    (count * PAGE) as i64,
                )
            };
            if done != 0 {
                tracing::error!(error = %io::Error::last_os_error(), "a page that went to another server stays here");
            }
        }
    }

    /// Whether what came with the processors from `place` can be so, before any of it is taken in.
    fn check(&self, table: &Table, share: usize, heard: Heard<'_>) -> anyhow::Result<()> {
        let place = table.shares[share].with;
        for &chunk in heard.took {
            let page = chunk.saturating_mul(PER_CHUNK);
            anyhow::ensure!(
                page < self.total,
                "the other server took memory the machine does not have"
            );
            // A server that lends hears late of what is somebody's: some of it may be its own by now, from the disk.
            anyhow::ensure!(
                self.me != HOME || table.owner[page as usize] == NOBODY,
                "both servers took the chunk {chunk} of the machine's memory"
            );
        }
        let count: usize = heard
            .lines
            .iter()
            .map(|lines| lines.count_ones() as usize)
            .sum();
        anyhow::ensure!(
            heard.lines.len() == heard.pages.len() && heard.contents.len() == count * LINE,
            "what came with the processors is cut short"
        );
        for &page in heard.pages {
            anyhow::ensure!(
                table.shares[share].has(page),
                "the page {page:#x} came, and is not on both servers"
            );
        }
        for &page in heard.own {
            let whose = table.owner.get(page as usize).copied();
            let its = whose == Some(place) && !table.shares[share].has(page)
                || whose == Some(NOBODY) && heard.took.contains(&(page / PER_CHUNK));
            anyhow::ensure!(
                its,
                "the page {page:#x} came as the other server's own, and is not"
            );
        }
        Ok(())
    }

    /// Takes in what came with the processors from `place`: all of it, or nothing when it cannot be so.
    pub fn arrive(&self, place: Place, heard: Heard<'_>) -> anyhow::Result<()> {
        let mut table = lock(&self.table);
        let table = &mut *table;
        let share = table.share(place).context("a stranger's processors came")?;
        self.check(table, share, heard)?;
        for &chunk in heard.took {
            let page = chunk * PER_CHUNK;
            if !table.belongs(page, place, &[]) {
                let end = (page + PER_CHUNK).min(self.total) as usize;
                for owner in &mut table.owner[page as usize..end] {
                    if *owner == NOBODY {
                        *owner = place;
                        table.held[usize::from(place)] += 1;
                    }
                }
            }
        }
        let mut contents = heard.contents.as_chunks::<LINE>().0.iter();
        for (&page, lines) in heard.pages.iter().zip(heard.lines) {
            // To a third place it is another than it was, too.
            self.open(table, page, Some(share));
            table.stale[page as usize] = true;
            // What a sealed page was is not kept: it is what it is now.
            let was = match table.shares[share].seals(page) {
                true => None,
                false => table.shares[share].was(page),
            };
            let changed = (0..PAGE / LINE).filter(|at| lines >> at & 1 != 0);
            for (at, line) in changed.zip(&mut contents) {
                for whole in [Some(self.plain.page(page)), was].into_iter().flatten() {
                    // SAFETY: a line of a whole page that nothing here touches until the processors run.
                    unsafe {
                        std::ptr::copy_nonoverlapping(line.as_ptr(), whole.add(at * LINE), LINE);
                    }
                }
            }
        }
        for page in heard.dropped {
            table.remove(share, *page);
        }
        Ok(())
    }

    /// Of the pages that were written into here, those that are this server's and that no other place has: nobody else
    /// can say what they are now.
    pub fn alone(&self, wrote: impl Iterator<Item = u32>) -> Vec<u32> {
        let table = lock(&self.table);
        let own = |page: &u32| {
            table.owner.get(*page as usize) == Some(&self.me)
                && !table.shares.iter().any(|share| share.has(*page))
        };
        wrote.filter(own).collect()
    }

    /// Takes the pages that another place has, too, out of what was `written`, a bit for each page of each of the machine's
    /// stretches of memory: how many these were.
    pub fn but_shared(&self, written: &mut [Vec<u64>]) -> u64 {
        let table = lock(&self.table);
        let mut shared = 0;
        for (stretch, written) in self.stretches.iter().zip(written) {
            let first = (stretch.offset / PAGE) as u32;
            for (at, word) in written.iter_mut().enumerate() {
                let mut left = *word;
                while left != 0 {
                    let bit = left.trailing_zeros();
                    left &= left - 1;
                    let page = first + at as u32 * 64 + bit;
                    if table.shares.iter().any(|share| share.has(page)) {
                        *word &= !(1 << bit);
                        shared += 1;
                    }
                }
            }
        }
        shared
    }

    /// Where `pages`, which are here, lie, as few pieces as they are: to be sent as they are now, while nothing here
    /// writes into them.
    pub fn pieces(&self, pages: &[u32]) -> Vec<io::IoSlice<'_>> {
        let runs = pages.chunk_by(|page, next| *next == page + 1);
        runs.map(|run| {
            let size = run.len() * PAGE;
            // SAFETY: whole pages of a mapping that lives as long as this, which nothing writes into meanwhile.
            io::IoSlice::new(unsafe { std::slice::from_raw_parts(self.plain.page(run[0]), size) })
        })
        .collect()
    }

    /// For a test of this module: every page that `place` has too, and three numbers of each as it is here now, while
    /// nothing writes into it: one that follows from all of it, its first eight bytes and its last.
    pub fn proof(&self, place: Place) -> (Vec<u32>, Vec<[u64; 3]>) {
        let table = lock(&self.table);
        let Some(share) = table.share(place) else {
            return Default::default();
        };
        let share = &table.shares[share];
        let both = share.both.iter().chain(&share.sealed);
        let mut pages: Vec<u32> = both.map(|both| both.page).collect();
        pages.sort_unstable();
        let sums = pages.iter().map(|page| self.sums(*page)).collect();
        (pages, sums)
    }

    fn sums(&self, page: u32) -> [u64; 3] {
        // SAFETY: a whole page that is here, of a mapping that lives as long as this, which nothing writes into now.
        let words = unsafe { &*self.plain.page(page).cast::<[u64; PAGE / 8]>() };
        let sum = words.iter().fold(0_u64, |sum, word| {
            (sum.rotate_left(5) ^ word).wrapping_mul(0x9e37_79b9_7f4a_7c15)
        });
        [sum, words[0], words[PAGE / 8 - 1]]
    }

    /// For a test: notes what is done with pages among the machine's first, the first few times: `what`, from which page on,
    /// to how many, when, and on which thread.
    pub(super) fn notes(&self, what: &str, page: u32, count: usize) {
        if page >= 4 * PER_CHUNK || !noting() {
            return;
        }
        let mut story = lock(&self.story);
        if story.len() < 160 {
            let thread = std::thread::current();
            let by = thread.name().unwrap_or("?");
            let at = self.began.elapsed().as_secs_f64();
            story.push(format!("{at:.3} {what} {page:#x}+{count} {by}"));
        }
    }

    /// The stretches of pages that the host has for the machine's memory here and that are not here as far as this module
    /// knows: where each begins and how long it is.
    fn stray(&self, table: &Table) -> Vec<(u32, u32)> {
        let (fd, end) = (self.file.as_raw_fd(), i64::from(self.total) * PAGE as i64);
        let (mut found, mut at) = (Vec::<(u32, u32)>::new(), 0);
        while at < end {
            // SAFETY: lseek takes an open descriptor and plain numbers; nothing else reads this file from where it stands.
            let data = unsafe { libc::lseek(fd, at, libc::SEEK_DATA) };
            if data < 0 || data >= end {
                break;
            }
            // SAFETY: as above.
            let hole = unsafe { libc::lseek(fd, data, libc::SEEK_HOLE) };
            let hole = if hole < 0 { end } else { hole.min(end) };
            for page in (data / PAGE as i64) as u32..(hole / PAGE as i64) as u32 {
                if !table.here(page) && !table.coming.contains(&page) {
                    match found.last_mut() {
                        Some((first, count)) if *first + *count == page => *count += 1,
                        _ => found.push((page, 1)),
                    }
                }
            }
            at = hole.max(data + PAGE as i64);
        }
        found
    }

    /// Of the first few of these stretches: whose its pages are, what the host is told of its chunk, and how many of its
    /// pages the host really has in memory and how many of those are empty.
    fn told_of(&self, table: &Table, found: &[(u32, u32)]) -> Vec<String> {
        let told = found.iter().take(8).map(|&(first, count)| {
            let mut owners: Vec<Place> = (first..first + count).map(|page| table.owner[page as usize]).collect();
            owners.sort_unstable();
            owners.dedup();
            let mut held = vec![0_u8; count as usize];
            // SAFETY: mincore is told of whole pages of a mapping that lives as long as this, and of a byte for each.
            let known = unsafe { libc::mincore(self.plain.page(first).cast(), count as usize * PAGE, held.as_mut_ptr()) };
            let held = (first..).zip(&held).filter(|(_, held)| known == 0 && **held & 1 != 0);
            let (mut there, mut empty) = (0, 0);
            for (page, _) in held {
                there += 1;
                // SAFETY: a whole page that the host has in memory, of a mapping that lives as long as this.
                let words = unsafe { &*self.plain.page(page).cast::<[u64; PAGE / 8]>() };
                empty += u32::from(words.iter().all(|word| *word == 0));
            }
            let told = table.told.get((first / PER_CHUNK) as usize);
            format!("{first:#x}+{count} owners={owners:?} told={told:?} in-memory={there} empty={empty}")
        });
        let mut told: Vec<String> = told.collect();
        if found.len() > told.len() {
            told.push(format!("and {} more stretches", found.len() - told.len()));
        }
        told
    }

    /// For the same test: how many pages the host has for the machine's memory here that are not here as far as this
    /// module knows, and what is to be said of the first few stretches of them. Whoever reaches for one of these is given
    /// what lies there, and nobody is asked.
    pub fn strays(&self) -> (u64, Vec<String>) {
        let table = lock(&self.table);
        let found = self.stray(&table);
        let strays = found.iter().map(|(_, count)| u64::from(*count)).sum();
        (strays, self.told_of(&table, &found))
    }

    /// Gives back to the host every page that it has for the machine's memory here and that is not here as far as this
    /// module knows, and has the host tell of whatever reaches for one from now on: the first time, and every time if
    /// `each` time is asked for. A page that only the host knew of was never the machine's: whoever reached for it was
    /// given it as it lay there, empty, and nobody was asked for the page that the machine has. How many these were, and
    /// what is to be said of them and of how the first pages were used here.
    pub fn sweeps(&self, each: bool) -> Option<(u64, String)> {
        if self.swept.swap(true, std::sync::atomic::Ordering::SeqCst) && !each {
            return None;
        }
        // The table is held until they are gone: none of them may come to be somebody's meanwhile.
        let mut table = lock(&self.table);
        let found = self.stray(&table);
        let strays: u64 = found.iter().map(|(_, count)| u64::from(*count)).sum();
        if strays == 0 {
            return Some((0, String::new()));
        }
        let said = self.told_of(&table, &found).join("; ");
        for &(first, count) in &found {
            for chunk in first / PER_CHUNK..=(first + count - 1) / PER_CHUNK {
                if let Err(error) = self.watches(&mut table, chunk, MISSING) {
                    tracing::error!(%error, chunk, "the host does not tell of what is missing in a chunk");
                }
            }
        }
        let pages: Vec<u32> = found.iter().flat_map(|&(first, count)| first..first + count).collect();
        self.forget(&pages);
        let story = std::mem::take(&mut *lock(&self.story)).join(" | ");
        Some((strays, format!("{said}; before that: {story}")))
    }

    /// For a test of that: lays the machine's first `count` pages here, empty, as if something had reached for them
    /// before this server knew what is whose.
    pub fn strews(&self, count: u32) {
        for page in 0..count.min(self.total) {
            // SAFETY: a byte of a page inside a mapping that lives as long as this; the host lays an empty page there.
            let _ = unsafe { std::ptr::read_volatile(self.plain.page(page)) };
        }
    }

    /// What is not here as `place` said, with the processors that came from it, that it is there: how many pages were
    /// compared, and a line for each of the first few that only one of the two has, or that are not the same.
    pub fn disproved(&self, place: Place, pages: &[u32], sums: &[[u64; 3]]) -> (usize, Vec<String>) {
        let table = lock(&self.table);
        let Some(share) = table.share(place) else {
            return (0, Vec::new());
        };
        let mine = &table.shares[share];
        let about = |page: u32| {
            let others = table.shares.iter();
            let others = others.filter(|other| other.with != place && other.has(page));
            let others: Vec<String> = others
                .map(|other| format!("{}{}", other.with, if other.seals(page) { "s" } else { "" }))
                .collect();
            let at = page as usize;
            format!(
                "owner={} sealed={} also={others:?} stale={:?} broke={:?} kept={:?} went={:?} crossings={}",
                table.owner[at],
                mine.seals(page),
                table.stale.get(at),
                table.broke.get(at),
                table.kept.get(at),
                table.went.get(at),
                table.crossings,
            )
        };
        let there: HashMap<u32, [u64; 3]> = pages.iter().copied().zip(sums.iter().copied()).collect();
        let here = mine.both.iter().chain(&mine.sealed).map(|both| both.page);
        let mut here: Vec<u32> = here.collect();
        here.sort_unstable();
        let mut wrong = Vec::new();
        for &page in &here {
            match there.get(&page) {
                None => wrong.push(format!("only-here page={page:#x} {}", about(page))),
                Some(sums) if *sums != self.sums(page) => wrong.push(format!(
                    "differs page={page:#x} here={:x?} there={sums:x?} {}",
                    self.sums(page),
                    about(page)
                )),
                Some(_) => {}
            }
        }
        for &page in pages {
            if !mine.has(page) {
                let whose = table.owner.get(page as usize);
                let is_here = table.here(page);
                wrong.push(format!("only-there page={page:#x} owner={whose:?} here={is_here}"));
            }
        }
        let all = wrong.len();
        wrong.truncate(24);
        if all > 0 {
            wrong.insert(0, format!("wrong={all} of here={} there={}", here.len(), pages.len()));
        }
        (here.len(), wrong)
    }

    /// The server `place` was lost, as far as its home knows: all that was its own is on the disk, and what is here of
    /// that is the disk's.
    pub fn lost(&self, place: Place) -> io::Result<()> {
        let mut table = lock(&self.table);
        let table = &mut *table;
        let (Some(share), Some(disk)) = (table.share(place), table.share(DISK)) else {
            return Err(io::ErrorKind::NotFound.into());
        };
        let size = self.total as usize * PAGE;
        let gone = std::mem::replace(&mut table.shares[share], Share::new(place, size)?);
        for owner in &mut table.owner {
            if *owner == place {
                *owner = DISK;
            }
        }
        let held = std::mem::take(&mut table.held[usize::from(place)]);
        table.held[usize::from(DISK)] += held;
        table.room[usize::from(place)] = 0;
        for (sealed, list) in [(false, &gone.both), (true, &gone.sealed)] {
            for both in list {
                let page = both.page;
                if table.owner[page as usize] != DISK || table.shares[disk].has(page) {
                    continue;
                }
                let mut both = *both;
                if !sealed {
                    let was = &mut table.shares[disk].was;
                    let (from, slot) = (gone.was.page(both.slot), was.take());
                    // SAFETY: whole pages of two areas, which nobody else uses now.
                    unsafe { std::ptr::copy_nonoverlapping(from, was.page(slot), PAGE) };
                    both.slot = slot;
                }
                table.add(disk, both, sealed);
            }
        }
        // What that server had from here of a third one's it has no more.
        for (share, passed) in table.passed().into_iter().enumerate() {
            table.shares[share].passed = passed;
        }
        Ok(())
    }

    /// The server `place` lends to the machine, anew or for the first time, and has room for so many bytes of it. It
    /// knows nothing yet.
    pub fn opened(&self, place: Place, room: u64) -> io::Result<()> {
        let mut table = lock(&self.table);
        let size = self.total as usize * PAGE;
        let news = table.owner.chunks(PER_CHUNK as usize).enumerate();
        let news = news.filter(|(_, pages)| pages[0] != NOBODY);
        let news = news.map(|(chunk, _)| chunk as u32).collect();
        let fresh = Share {
            news,
            ..Share::new(place, size)?
        };
        match table.share(place) {
            Some(share) => table.shares[share] = fresh,
            None => table.shares.push(fresh),
        }
        table.room[usize::from(place)] = whole_chunks(room);
        Ok(())
    }

    /// This server has room for so many bytes of the machine from now on, or for what it has.
    pub fn has_room(&self, room: u64) {
        let mut table = lock(&self.table);
        let me = usize::from(self.me);
        table.room[me] = whole_chunks(room).max(table.held[me]);
    }

    /// How many bytes of the machine all servers there are have room for.
    pub fn room(&self) -> u64 {
        let table = lock(&self.table);
        let servers = table.room[..usize::from(DISK)].iter();
        servers.map(|room| u64::from(*room) * PAGE as u64).sum()
    }

    /// The next pages of the disk's from `after` on that are not here, and where to go on from: at most `most`, and no
    /// more than `place` has room for.
    pub fn on_disk(&self, place: Place, after: u32, most: usize) -> (Vec<u32>, u32) {
        let table = lock(&self.table);
        let (held, room) = (
            table.held[usize::from(place)],
            table.room[usize::from(place)],
        );
        let most = most.min(room.saturating_sub(held) as usize);
        let mut pages = Vec::new();
        let mut page = after;
        while page < self.total && pages.len() < most {
            if table.owner[page as usize] == DISK && !table.here(page) {
                pages.push(page);
            }
            page += 1;
        }
        (pages, if most == 0 { self.total } else { page })
    }

    /// Whether `pages` are the disk's still, and none of them is here.
    pub fn still_on_disk(&self, pages: &[u32]) -> bool {
        let table = lock(&self.table);
        let on_disk = |page: &u32| table.owner[*page as usize] == DISK && !table.here(*page);
        pages.iter().all(on_disk)
    }

    /// Pages of the disk's that are here and nowhere else, sorted: at most `most`, and no more than `place` has room for.
    pub fn here_of_disk(&self, place: Place, most: usize) -> Vec<u32> {
        let table = lock(&self.table);
        let (held, room) = (
            table.held[usize::from(place)],
            table.room[usize::from(place)],
        );
        let most = most.min(room.saturating_sub(held) as usize);
        let Some(disk) = table.share(DISK) else {
            return Vec::new();
        };
        let others = |page: u32| {
            let mut others = table.shares.iter().enumerate();
            others.any(|(at, other)| at != disk && other.has(page))
        };
        let share = &table.shares[disk];
        let here = share.both.iter().chain(&share.sealed);
        let here = here.map(|both| both.page).filter(|page| !others(*page));
        let mut pages: Vec<u32> = here.take(most).collect();
        pages.sort_unstable();
        pages
    }

    /// The server `place` has `pages`, which were the disk's, for its own, and as `contents` says; `both` when they are
    /// here, too, and stay.
    pub fn moved(&self, pages: &[u32], contents: &[u8], place: Place, both: bool) {
        let mut table = lock(&self.table);
        let table = &mut *table;
        let (Some(share), Some(disk)) = (table.share(place), table.share(DISK)) else {
            return;
        };
        for (&page, contents) in pages.iter().zip(contents.as_chunks::<PAGE>().0) {
            let here = table.remove(disk, page);
            table.owner[page as usize] = place;
            table.held[usize::from(DISK)] -= 1;
            table.held[usize::from(place)] += 1;
            if let Some(here) = here.filter(|_| both) {
                // The disk may have it as it was before: it is written once it leaves here.
                table.stale[page as usize] = true;
                self.share(table, share, page, here.until, contents);
            }
        }
    }

    /// `pages`, which `home` had on its disk, are this server's own from now on; `both` when it has them too.
    pub fn filled(
        &self,
        home: Place,
        pages: &[u32],
        contents: &[u8],
        both: bool,
    ) -> anyhow::Result<()> {
        if let Some(first) = pages.iter().min() {
            self.notes("filled", *first, pages.len());
        }
        let mut table = lock(&self.table);
        let table = &mut *table;
        let share = table.share(home).context("a stranger gives pages away")?;
        anyhow::ensure!(
            contents.len() == pages.len() * PAGE,
            "what came from the disk of the machine's home is cut short"
        );
        for (&page, contents) in pages.iter().zip(contents.as_chunks::<PAGE>().0) {
            anyhow::ensure!(
                page < self.total && !table.here(page),
                "the page {page:#x} came from the disk, and is here"
            );
            // SAFETY: a whole page of the machine's memory, which no processor touches before it hears that it is here.
            unsafe {
                std::ptr::copy_nonoverlapping(contents.as_ptr(), self.plain.page(page), PAGE);
            }
            let from = std::mem::replace(&mut table.owner[page as usize], self.me);
            table.held[usize::from(from)] = table.held[usize::from(from)].saturating_sub(1);
            table.held[usize::from(self.me)] += 1;
            if both {
                self.share(table, share, page, u64::MAX, contents);
            }
        }
        Ok(())
    }

    /// Whose most of each of so many equal parts of the machine's memory is, a character for each: 1 for the home, 2 and so
    /// on for the servers that lend, d for the disk, and a dot for nobody.
    pub fn map(&self, parts: usize) -> String {
        let total = self.total as usize;
        let part = total.div_ceil(parts.max(1)).max(1);
        let most = (0..total).step_by(part).map(|first| {
            let mut held = [0u32; 256];
            // Not all at once: whoever waits for a page needs the table, too.
            let table = lock(&self.table);
            for owner in &table.owner[first..(first + part).min(total)] {
                held[usize::from(*owner)] += 1;
            }
            drop(table);
            let most = held.iter().enumerate().max_by_key(|(_, held)| **held);
            match most.map_or(NOBODY, |(place, _)| place as Place) {
                NOBODY => '.',
                DISK => 'd',
                place => char::from_digit(u32::from(place), 36).unwrap_or('?'),
            }
        });
        most.collect()
    }

    /// Whether pages that do not change are sealed here: a host whose kernel cannot tell of writes has them all looked at.
    pub fn seals(&self) -> bool {
        self.seals
    }

    pub fn counts(&self) -> Counts {
        let table = lock(&self.table);
        let held = |place: Place| table.held[usize::from(place)];
        let lends = table.shares.iter().map(|share| share.with);
        let lends = lends.filter(|with| (LENDS..DISK).contains(with));
        let sealed = table.shares.iter().map(|share| share.sealed.len());
        let both = table.shares.iter().map(|share| share.both.len());
        let sealed = sealed.sum::<usize>() as u32;
        Counts {
            home: held(HOME),
            lent: lends.map(|with| (with, held(with))).collect(),
            disk: held(DISK),
            all: self.total,
            both: both.sum::<usize>() as u32 + sealed,
            sealed,
        }
    }
}

/// How many pages `bytes` have room for, in whole chunks.
fn whole_chunks(bytes: u64) -> u32 {
    let chunks = bytes / CHUNK as u64;
    u32::try_from(chunks * u64::from(PER_CHUNK)).unwrap_or(u32::MAX - PER_CHUNK)
}

/// Gives a descriptor a higher number than any other that a monitor has.
///
/// As a program is killed, the kernel lets go of what it had open from the highest number down. vhost's thread may wait for
/// a page just then, and nobody brings it any more. It goes on once the memory is watched no longer, and the kernel waits for
/// it before it lets go of vhost: with the lower number of the two, the monitor would never be gone, nor would its memory.
fn first_to_go(faults: OwnedFd) -> OwnedFd {
    // SAFETY: the descriptor is open, and the call touches no memory.
    match unsafe { libc::fcntl(faults.as_raw_fd(), libc::F_DUPFD_CLOEXEC, HIGHEST) } {
        // SAFETY: the descriptor was just opened, and nothing else owns it.
        fd if fd >= 0 => unsafe { OwnedFd::from_raw_fd(fd) },
        _ => faults,
    }
}

/// Watches the machine's memory: from now on whatever touches a page that is not here waits. Answers whether the host
/// can tell of writes into pages that are here, too.
fn watch(stretches: &[Stretch]) -> anyhow::Result<(OwnedFd, bool)> {
    let open = |wants: u64| -> io::Result<OwnedFd> {
        // SAFETY: userfaultfd takes flags alone.
        let fd =
            unsafe { libc::syscall(libc::SYS_userfaultfd, libc::O_CLOEXEC | libc::O_NONBLOCK) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the descriptor was just opened, and nothing else owns it.
        let faults = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
        order(&faults, UFFDIO_API, &mut [UFFD_API, wants, 0])?;
        Ok(first_to_go(faults))
    };
    let needs = MISSING_SHMEM | THREAD_ID;
    let (faults, seals) = match open(needs | TELLS_WRITES) {
        Ok(faults) => (faults, true),
        Err(_) => (
            open(needs).context("this host lets no program wait for its memory (userfaultfd)")?,
            false,
        ),
    };
    let what = if seals { MISSING | WRITES } else { MISSING };
    for stretch in stretches {
        let mut register = [stretch.host as u64, stretch.size as u64, what, 0];
        order(&faults, UFFDIO_REGISTER, &mut register)
            .context("cannot watch the machine's memory")?;
    }
    Ok((faults, seals))
}

/// Where each run of pages that follow each other begins, and how many they are.
fn runs(pages: &mut [u32]) -> impl Iterator<Item = (u32, usize)> {
    pages.sort_unstable();
    pages
        .chunk_by(|page, next| *next == page + 1)
        .map(|run| (run[0], run.len()))
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashMap, VecDeque};

    use super::*;
    use crate::vm::memory::{self, Backing};
    use crate::vm::portage::keeper::Piece;

    const MIB: u64 = 1 << 20;

    /// A machine's memory on several servers, all in this process, and beside it what the machine wrote.
    struct Machine {
        /// The home, and those that lend. One that was lost is there no more until it lends again.
        pages: Vec<Pages>,
        _guests: Vec<GuestMemoryMmap>,
        there: Vec<bool>,
        size: u64,
        rooms: Vec<u64>,
        /// The home's disk, if it keeps anything.
        disk: Option<HashMap<u32, [u8; PAGE]>>,
        /// The server the processors are on, how much they did there, and what they last left each for.
        at: usize,
        did: u32,
        went_for: Vec<Option<u32>>,
        crossings: u32,
        wrote: Vec<u8>,
        /// The pages written into on a server that lends since they came there, as KVM notes them, and what was in each
        /// place before, since they left the home.
        noted: BTreeSet<u32>,
        before: Vec<(usize, [u8; 8])>,
        /// What is on its way to where the processors are: whose it is, whether one of them waits, and what comes.
        coming: VecDeque<(Place, Run, bool, Vec<u8>)>,
        /// How many pages came home for good, and how many went back while the processors were at home.
        exchanged: usize,
        returned: usize,
        /// How many pages became a lending server's because it had asked for them again and again.
        settled: usize,
        /// How often the disk had pages of a server's that was there.
        read: usize,
        random: u64,
    }

    fn place(server: usize) -> Place {
        HOME + server as Place
    }

    fn one(page: u32) -> Run {
        Run::new(page, 1, 1)
    }

    impl Machine {
        /// A machine whose servers have room for so many MiB of it, its home first, which `keeps` what the others have.
        fn new(mib: u64, rooms: &[u64], keeps: bool, seed: u64) -> Self {
            let size = mib * MIB;
            let rooms: Vec<u64> = rooms.iter().map(|room| room * MIB).collect();
            let mut machine = Self {
                pages: Vec::new(),
                _guests: Vec::new(),
                there: vec![true; rooms.len()],
                went_for: vec![None; rooms.len()],
                size,
                disk: keeps.then(HashMap::new),
                at: 0,
                did: 0,
                crossings: 0,
                wrote: vec![0; size as usize],
                noted: BTreeSet::new(),
                before: Vec::new(),
                coming: VecDeque::new(),
                exchanged: 0,
                returned: 0,
                settled: 0,
                read: 0,
                random: seed | 1,
                rooms,
            };
            for server in 0..machine.rooms.len() {
                let (pages, guest) = machine.lays(server);
                machine.pages.push(pages);
                machine._guests.push(guest);
            }
            machine
        }

        fn lays(&self, server: usize) -> (Pages, GuestMemoryMmap) {
            let made = memory::make(&Backing::Plain, self.size, 0).unwrap();
            let mut places = vec![(HOME, self.size)];
            if server == 0 {
                places = (1..self.rooms.len())
                    .map(|server| (place(server), self.rooms[server]))
                    .collect();
                if self.disk.is_some() {
                    places.push((DISK, self.size));
                }
            }
            let room = self.rooms[server];
            let lend = self.rooms.len() - 1;
            let pages = Pages::new(place(server), &made.guest, room, &places, lend).unwrap();
            (pages, made.guest)
        }

        fn any(&mut self, below: u64) -> u64 {
            self.random ^= self.random << 13;
            self.random ^= self.random >> 7;
            self.random ^= self.random << 17;
            self.random % below
        }

        /// The page as it lies on the server `on`.
        fn lies(&self, on: usize, page: u32) -> &[u8; PAGE] {
            // SAFETY: a whole page of a mapping that lives as long as the machine, which nothing else touches.
            unsafe { &*self.pages[on].plain.page(page).cast::<[u8; PAGE]>() }
        }

        fn keeps(&mut self, pages: &[u32]) {
            let kept: Vec<_> = pages
                .iter()
                .map(|page| (*page, *self.lies(0, *page)))
                .collect();
            if let Some(disk) = &mut self.disk {
                disk.extend(kept);
            }
        }

        fn on_disk(&self, page: u32) -> [u8; PAGE] {
            let disk = self.disk.as_ref().unwrap();
            disk.get(&page).copied().unwrap_or([0; PAGE])
        }

        fn cross(&mut self, to: usize, page: Option<u32>) {
            assert!(to != self.at && self.there[to]);
            if to != 0 && self.at != 0 {
                self.cross(0, None);
            }
            while !self.coming.is_empty() {
                self.comes();
            }
            let from = self.at;
            let changes = self.pages[from].leave(place(to));
            if from == 0 {
                self.keeps(&changes.unkept);
                self.before.clear();
            }
            let noted = std::mem::take(&mut self.noted);
            let own = match from {
                0 => Vec::new(),
                _ => self.pages[from].alone(noted.into_iter()),
            };
            let whole: Vec<_> = own
                .iter()
                .map(|page| (*page, *self.lies(from, *page)))
                .collect();
            let changed = &changes.changed;
            let heard = Heard {
                took: &changes.took,
                pages: &changed.pages,
                lines: &changed.lines,
                contents: &changed.contents,
                dropped: &changes.dropped,
                own: &own,
            };
            self.pages[to].arrive(place(from), heard).unwrap();
            if let Some(disk) = &mut self.disk {
                disk.extend(whole);
            }
            let here = &self.pages[from];
            here.forget(&changes.dropped);
            here.seal(place(to));
            {
                let table = lock(&here.table);
                let share = &table.shares[table.share(place(to)).unwrap()];
                assert!(share.going() <= here.most() as usize);
                let passed = table.shares.iter().map(|share| share.passed);
                assert!(passed.eq(table.passed()), "miscounted");
            }
            if let (Some(page), 0..20) = (self.went_for[to], self.did) {
                self.pages[to].in_vain(page);
            }
            self.went_for[from] = page;
            (self.at, self.did) = (to, 0);
            self.crossings += 1;
            if to == 0 {
                self.settles(from, &changes.dropped);
            }
        }

        /// What the server that the processors came from has no longer, and asked for again and again, is its own.
        fn settles(&mut self, server: usize, dropped: &[u32]) {
            let home = &self.pages[0];
            let mut wished = home.wished(dropped);
            wished.truncate(home.spare(place(server)));
            let gone = home.shut(&wished).unwrap();
            self.pages[server]
                .filled(HOME, &gone.pages, &gone.contents, false)
                .unwrap();
            self.keeps(&gone.pages);
            self.pages[0].go(place(server), &gone.pages);
            self.settled += gone.pages.len();
        }

        /// What is here of the disk's memory goes back to it, as far as it is too much.
        fn tidies(&mut self) {
            let changes = self.pages[0].leave(DISK);
            self.keeps(&changes.unkept);
            self.pages[0].forget(&changes.dropped);
            self.pages[0].seal(DISK);
        }

        /// A server that lends is gone, at whatever the machine is.
        fn loses(&mut self, server: usize) {
            let (lost, others): (VecDeque<_>, _) = std::mem::take(&mut self.coming)
                .into_iter()
                .partition(|(from, ..)| self.at == server || *from == place(server));
            self.coming = others;
            self.pages[0].lost(place(server)).unwrap();
            for (_, run, ..) in lost {
                self.pages[0].missed(run);
            }
            self.there[server] = false;
            if self.at == server {
                for (at, was) in self.before.drain(..).rev() {
                    self.wrote[at..at + 8].copy_from_slice(&was);
                }
                self.noted.clear();
                (self.at, self.did) = (0, 0);
                self.went_for[0] = None;
            }
        }

        /// It lends again, and knows nothing.
        fn comes_back(&mut self, server: usize) {
            let (pages, guest) = self.lays(server);
            (self.pages[server], self._guests[server]) = (pages, guest);
            self.there[server] = true;
            self.went_for[server] = None;
            self.pages[0]
                .opened(place(server), self.rooms[server])
                .unwrap();
        }

        /// It is given up to so many times 100 of the disk's pages.
        fn fills(&mut self, server: usize, times: usize) {
            let mut after = 0;
            for _ in 0..times {
                let (pages, on) = self.pages[0].on_disk(place(server), after, 100);
                after = on;
                let (pages, both) = match pages.is_empty() {
                    true => (self.pages[0].here_of_disk(place(server), 100), true),
                    false => (pages, false),
                };
                let lies = |page: &u32| match both {
                    true => *self.lies(0, *page),
                    false => self.on_disk(*page),
                };
                let contents: Vec<u8> = pages.iter().flat_map(lies).collect();
                self.pages[server]
                    .filled(HOME, &pages, &contents, both)
                    .unwrap();
                self.pages[0].moved(&pages, &contents, place(server), both);
            }
        }

        /// The pages of `run`, which are `from`'s, as that gives them to the home.
        fn given(&self, from: Place, run: Run, new: bool) -> Vec<u8> {
            if from == DISK {
                return run.pages().flat_map(|page| self.on_disk(page)).collect();
            }
            let mut contents = Vec::new();
            let there = &self.pages[usize::from(from - HOME)];
            if new {
                there.take(run.first, HOME).unwrap();
            }
            there.give(HOME, run, &mut contents).unwrap();
            contents
        }

        /// Some of a place's pages that are here come home for good, and as many of the home's own go there for them.
        fn exchanges(&mut self) {
            let (at, any) = (self.any(self.pages.len() as u64) as usize, self.random);
            let of = match at {
                0 if self.disk.is_some() => DISK,
                0 => return,
                at if self.there[at] => place(at),
                _ => return,
            };
            let home = &self.pages[0];
            let (here, own) = {
                let table = lock(&home.table);
                let share = &table.shares[table.share(of).unwrap()];
                let here = share.both.iter().chain(&share.sealed).map(|both| both.page);
                let here: Vec<u32> = here.filter(|page| page % 3 != any as u32 % 3).collect();
                let whose = table.owner.iter().enumerate();
                let own = whose.filter(|(page, whose)| {
                    **whose == HOME && (*page as u64 ^ any).is_multiple_of(5)
                });
                let own: Vec<u32> = own.map(|(page, _)| page as u32).collect();
                (here, own)
            };
            let some = here.len().min(1 + any as usize % 60);
            let mut comes = home.guests(of, &here[..some]);
            let wants = comes.len().saturating_sub(home.spare(HOME));
            let from = own.len().saturating_sub(wants);
            let gone = home.shut(&own[any as usize % (from + 1)..][..wants.min(own.len())]);
            let gone = gone.unwrap();
            match of {
                DISK => {}
                _ => self.pages[at]
                    .filled(HOME, &gone.pages, &gone.contents, false)
                    .unwrap(),
            }
            self.keeps(&gone.pages);
            let home = &self.pages[0];
            home.go(of, &gone.pages);
            comes.truncate(home.spare(HOME));
            home.adopt(of, &comes);
            if of != DISK {
                self.pages[at].returned(HOME, &comes).unwrap();
            }
            self.exchanged += comes.len();
        }

        /// Some of a place's pages that are here go back while the processors are at home.
        fn returns(&mut self) {
            let (at, any) = (self.any(self.pages.len() as u64) as usize, self.random);
            let of = match at {
                0 if self.disk.is_some() => DISK,
                0 => return,
                at if self.there[at] => place(at),
                _ => return,
            };
            let home = &self.pages[0];
            let pages = home.leaving(of, 1 + any as usize % 60);
            home.shut_guests(&pages).unwrap();
            let [changed, same, unkept] = home.changed_guests(of, &pages);
            if of != DISK {
                let changed = Piece::of(&changed, &home.pieces(&changed));
                self.pages[at].back(HOME, &changed, &same).unwrap();
            }
            self.keeps(&unkept);
            self.pages[0].went_back(of, &pages);
            self.returned += pages.len();
        }

        /// Has the pages of `run`, which are `from`'s, at the home, too.
        fn fetch(&mut self, from: Place, run: Run, new: bool, processor: bool) {
            let contents = self.given(from, run, new);
            if new {
                self.pages[0].leave_to(run.first, from, from);
            }
            self.pages[0].put(from, run, &contents, processor).unwrap();
        }

        /// The next pages from one of the servers that were asked for some are here.
        fn comes(&mut self) {
            let any = self.any(self.coming.len() as u64) as usize;
            let from = self.coming[any].0;
            let first = self.coming.iter().position(|(one, ..)| *one == from);
            let (from, run, processor, contents) = self.coming.remove(first.unwrap()).unwrap();
            assert!(self.pages[self.at].comes(run));
            self.pages[self.at]
                .put(from, run, &contents, processor)
                .unwrap();
            assert!(!self.pages[self.at].comes(run));
        }

        /// Has `page` here, as the fault of a processor or a device does it.
        fn reach(&mut self, page: u32, processor: bool) {
            while !self.asks(page, processor, true) {
                if self.pages[self.at].comes(one(page)) {
                    self.comes();
                }
            }
        }

        /// One waits for `page`, and the processors may `go` for it. Whether it is here.
        fn asks(&mut self, page: u32, processor: bool, go: bool) -> bool {
            {
                let here = &self.pages[self.at];
                match here.choose(page, i32::from(processor), processor) {
                    Choice::Mine => here.make(page).unwrap(),
                    Choice::Wake => {}
                    Choice::Coming => return false,
                    Choice::Take => {
                        here.take(page, here.me).unwrap();
                        return false;
                    }
                    Choice::Bring { from, much, .. }
                        if processor
                            && go
                            && from != DISK
                            && self.did > 2
                            && (much.is_some() || here.full() == Some(from)) =>
                    {
                        self.cross(usize::from(from - HOME), Some(page));
                        return false;
                    }
                    Choice::Bring { from, run, new, .. } if self.at == 0 && from == DISK => {
                        self.fetch(from, run, new, processor);
                        if self.pages[0].full() == Some(DISK) {
                            self.tidies();
                        }
                        return false;
                    }
                    Choice::Bring { from, run, new, .. } if self.at == 0 => {
                        here.asked(from, run, new);
                        let contents = self.given(from, run, new);
                        if self.disk.is_some() && !new && self.random >> 40 & 1 == 0 {
                            // The disk has the same, and sooner: that server only knows of it.
                            let kept = run.pages().flat_map(|page| self.on_disk(page));
                            assert!(kept.eq(contents.iter().copied()), "{run:?} of {from}");
                            here.put(from, run, &contents, processor).unwrap();
                            self.read += 1;
                            return false;
                        }
                        self.coming.push_back((from, run, processor, contents));
                        return false;
                    }
                    Choice::Bring { run, new, .. } => {
                        let me = here.me;
                        match self.pages[0].taker(page, me).filter(|_| new) {
                            Some(HOME) => self.pages[0].take(page, me).unwrap(),
                            Some(from) => self.fetch(from, run, true, false),
                            None => {}
                        }
                        while let Some((from, part)) = self.pages[0].missing(run) {
                            self.fetch(from, part, false, false);
                        }
                        let mut contents = Vec::new();
                        self.pages[0].give(me, run, &mut contents).unwrap();
                        self.pages[0].asked_there(run);
                        self.pages[self.at].asked(HOME, run, new);
                        self.coming.push_back((HOME, run, processor, contents));
                        return false;
                    }
                }
            }
            true
        }

        fn work(&mut self, page: u32, processor: bool) {
            // Others wait for something, too, which comes while this one goes on.
            while self.any(4) == 0 {
                let other = self.any(u64::from(self.pages[0].total)) as u32;
                self.asks(other, self.random >> 32 & 1 == 0, false);
            }
            self.reach(page, processor);
            self.did += 1;
            let at = page as usize * PAGE;
            assert!(
                self.lies(self.at, page)[..] == self.wrote[at..at + PAGE],
                "the page {page:#x} is not what was written, after {} crossings",
                self.crossings
            );
            if self.any(2) == 0 {
                let here = &self.pages[self.at];
                let sealed = lock(&here.table)
                    .shares
                    .iter()
                    .any(|share| share.seals(page));
                if sealed {
                    here.unseal(page);
                }
                let (word, value) = (self.any(512) as usize, self.random.to_le_bytes());
                let to = at + word * 8;
                if self.at != 0 {
                    self.noted.insert(page);
                    self.before
                        .push((to, self.wrote[to..to + 8].try_into().unwrap()));
                }
                self.wrote[to..to + 8].copy_from_slice(&value);
                // SAFETY: eight bytes within a page that is here, of a mapping only this thread touches.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        value.as_ptr(),
                        self.pages[self.at].plain.page(page).add(word * 8),
                        8,
                    );
                }
            }
        }

        /// Whether all of the machine is what was written, its processors at home: where it is now, and on the disk as
        /// far as it is not at home.
        fn whole(&mut self) {
            if self.at != 0 {
                self.cross(0, None);
            }
            while !self.coming.is_empty() {
                self.comes();
            }
            for page in 0..self.pages[0].total {
                let at = page as usize * PAGE;
                let wrote = &self.wrote[at..at + PAGE];
                let (whose, here) = {
                    let table = lock(&self.pages[0].table);
                    (table.owner[page as usize], table.here(page))
                };
                match whose {
                    NOBODY => assert!(wrote.iter().all(|byte| *byte == 0)),
                    _ if here => assert!(self.lies(0, page)[..] == *wrote, "{page:#x}"),
                    DISK => {}
                    lends => {
                        let on = usize::from(lends - HOME);
                        assert!(self.lies(on, page)[..] == *wrote, "{page:#x} on {on}");
                    }
                }
                if self.disk.is_some() && whose != NOBODY && !here {
                    assert!(self.on_disk(page)[..] == *wrote, "{page:#x} on the disk");
                }
            }
        }
    }

    /// What a server's part of the machine takes of its memory.
    fn held(pages: &Pages) -> u64 {
        use std::os::unix::fs::MetadataExt;
        pages.file.metadata().unwrap().blocks() * 512
    }

    /// Has the machine do a bit of everything `steps` times; `between` is what befalls it.
    fn works(machine: &mut Machine, steps: u32, mut between: impl FnMut(&mut Machine)) {
        let total = machine.pages[0].total;
        let mut sweep = 0;
        for _ in 0..steps {
            between(machine);
            match machine.any(16) {
                // It works through its memory,
                0..=9 => {
                    machine.work(sweep, true);
                    sweep = (sweep + 1) % total;
                }
                // keeps coming back to a few pages all over it,
                10..=13 => {
                    let page = machine.any(200) as u32 * (total / 200);
                    machine.work(page, true);
                }
                // goes through it in steps,
                14 if machine.any(4) == 0 => {
                    let (from, step) = (machine.any(64) as u32, 1 + machine.any(300) as u32);
                    for at in 0..20 {
                        machine.work((from + at * step) % total, true);
                    }
                }
                // looks something up,
                14 => {
                    let page = machine.any(u64::from(total)) as u32;
                    machine.work(page, true);
                    if machine.at == 0 {
                        machine.exchanges();
                        machine.returns();
                    }
                }
                // and has a device do something, or something comes in for it.
                _ => {
                    let servers = machine.pages.len() as u64;
                    let goes = machine.at == 0 && machine.any(8) == 0;
                    let to = if goes {
                        machine.any(servers) as usize
                    } else {
                        0
                    };
                    if to != machine.at && machine.there[to] {
                        machine.cross(to, None);
                    }
                    let page = machine.any(u64::from(total)) as u32;
                    machine.work(page, machine.at != 0);
                }
            }
        }
    }

    #[test]
    fn a_machine_reads_what_it_wrote_wherever_it_runs() {
        let (mut exchanged, mut returned, mut settled, mut read) = (0, 0, 0, 0);
        for (seed, rooms) in [
            (1, &[40, 40][..]),
            (2, &[12, 60]),
            (3, &[64, 16]),
            (4, &[34, 32]),
            (5, &[20, 24, 22]),
            (6, &[8, 20, 20, 18]),
        ] {
            let mut machine = Machine::new(64, rooms, seed % 2 == 0, seed * 7919);
            works(&mut machine, 200_000, |_| {});
            assert!(machine.crossings > 1000, "{} crossings", machine.crossings);
            exchanged += machine.exchanged;
            returned += machine.returned;
            settled += machine.settled;
            read += machine.read;
            // What a page was takes no more room than there were pages at once.
            for pages in &machine.pages {
                for share in &lock(&pages.table).shares {
                    assert_eq!(
                        share.was.free.len() + share.both.len(),
                        share.was.used as usize
                    );
                }
            }
            machine.whole();
            // What each was last told of who holds what, all of them know once the processors were there.
            for server in 1..rooms.len() {
                machine.cross(server, None);
            }
            machine.cross(0, None);
            let home = machine.pages[0].counts();
            assert_eq!(home.disk, 0);
            for (server, pages) in machine.pages.iter().enumerate() {
                let table = lock(&pages.table);
                let own = table.held[usize::from(place(server))];
                assert!(u64::from(own) * PAGE as u64 <= machine.rooms[server]);
                if server > 0 {
                    assert!(home.lent.contains(&(place(server), own)));
                }
                let here = (0..pages.total).filter(|page| table.here(*page)).count();
                let most = here as u64 * PAGE as u64;
                drop(table);
                assert!(held(pages) <= most, "{} of {most} bytes", held(pages));
            }
        }
        assert!(
            exchanged > 5000 && returned > 5000 && settled > 5000 && read > 5000,
            "{exchanged} {returned} {settled} {read}"
        );
    }

    #[test]
    fn a_machine_goes_on_as_it_was_when_servers_are_lost_at_any_time() {
        for (seed, rooms) in [
            (1, &[40, 40][..]),
            (2, &[12, 60]),
            (3, &[24, 24, 24]),
            (4, &[8, 20, 20, 18]),
        ] {
            let mut machine = Machine::new(64, rooms, true, seed * 104_729);
            let (mut lost, mut there) = (0, 0);
            works(&mut machine, 120_000, |machine| {
                let there_now = machine.at != 0 && machine.any(200) == 0;
                if there_now || machine.any(1500) == 0 {
                    let server = match there_now {
                        true => machine.at,
                        false => 1 + machine.any(rooms.len() as u64 - 1) as usize,
                    };
                    match machine.there[server] {
                        true => {
                            there += usize::from(machine.at == server);
                            lost += 1;
                            machine.loses(server);
                        }
                        false => machine.comes_back(server),
                    }
                }
                if machine.any(400) == 0 {
                    let server = 1 + machine.any(rooms.len() as u64 - 1) as usize;
                    if machine.there[server] && machine.at != server {
                        let times = machine.any(80) as usize;
                        machine.fills(server, times);
                    }
                }
                if machine.any(20_000) == 0 {
                    machine.whole();
                }
            });
            assert!(
                lost > 25 && there > 10,
                "{lost} lost, {there} as it ran there"
            );
            machine.whole();
            // With all of them back, all of the memory is on servers again, but for what one of them has of the disk's.
            for server in 1..rooms.len() {
                if !machine.there[server] {
                    machine.comes_back(server);
                }
                machine.fills(server, 200);
            }
            {
                let table = lock(&machine.pages[0].table);
                let disk = (0..table.owner.len() as u32)
                    .filter(|page| table.owner[*page as usize] == DISK);
                let lends = &table.shares[..rooms.len() - 1];
                let lent = |page: u32| lends.iter().any(|share| share.has(page));
                assert!(disk.into_iter().all(lent));
            }
            machine.whole();
            works(&mut machine, 20_000, |_| {});
            machine.whole();
        }
    }

    #[test]
    fn a_page_that_changed_and_left_before_the_loss_is_on_the_disk_as_it_was() {
        let mut machine = Machine::new(8, &[4, 4], true, 1);
        let write = |machine: &mut Machine, byte: u8| {
            machine.reach(3, true);
            let here = &machine.pages[machine.at];
            // SAFETY: a whole page that is here, of a mapping only this thread touches.
            unsafe { here.plain.page(3).write_bytes(byte, PAGE) };
            machine.wrote[3 * PAGE..4 * PAGE].fill(byte);
            if machine.at != 0 {
                machine.noted.insert(3);
            }
        };
        machine.cross(1, None);
        write(&mut machine, 1);
        machine.cross(0, None);
        let kept = |machine: &Machine, byte: u8| machine.on_disk(3) == [byte; PAGE];
        assert!(machine.pages[0].whose(3) == LENDS && kept(&machine, 1));
        // Changed at home, it goes along to the server that has it, and to the disk only as it leaves the home.
        write(&mut machine, 2);
        machine.cross(1, None);
        machine.cross(0, None);
        assert!(kept(&machine, 1));
        let all_go = |machine: &Machine, share: usize| {
            let mut table = lock(&machine.pages[0].table);
            table.shares[share]
                .both
                .iter_mut()
                .for_each(|both| both.until = 0);
        };
        all_go(&machine, 0);
        machine.cross(1, None);
        assert!(kept(&machine, 2));
        // What is written into it there is undone with that server.
        let wrote = machine.wrote.clone();
        write(&mut machine, 3);
        machine.loses(1);
        machine.wrote = wrote;
        machine.whole();
        machine.reach(3, true);
        assert!(machine.lies(0, 3) == &[2; PAGE]);
        // Neither is what was changed here just before, and has gone nowhere yet.
        write(&mut machine, 4);
        all_go(&machine, 1);
        machine.tidies();
        assert!(kept(&machine, 4) && machine.pages[0].counts().both == 0);
        machine.whole();
    }

    #[test]
    fn what_a_third_server_has_from_the_home_calls_nobody_to_take_it_back() {
        let mut machine = Machine::new(80, &[16, 16, 16, 16, 16], true, 1);
        for page in 0..machine.pages[0].total {
            machine.reach(page, true);
        }
        let of = |machine: &Machine, server: usize| -> Vec<u32> {
            let table = lock(&machine.pages[0].table);
            let whose = table.owner.iter().enumerate();
            let its = whose.filter(|(_, whose)| **whose == place(server));
            its.map(|(page, _)| page as u32).collect()
        };
        let works = |machine: &mut Machine, at: usize, with: &[u32]| {
            machine.cross(at, None);
            for _ in 0..1000 {
                let page = with[machine.any(with.len() as u64) as usize];
                machine.reach(page, true);
            }
            machine.cross(0, None);
        };
        // The others that lend work with the first one's memory, each with a part of its own, and keep some of it.
        let its = of(&machine, 1);
        for (at, part) in its.chunks(its.len().div_ceil(3)).enumerate() {
            works(&mut machine, 2 + at, part);
        }
        machine.cross(1, None);
        machine.cross(0, None);
        // What is left here of it cannot go.
        assert_eq!(machine.pages[0].full(), None);
        // And it does not hide what comes to be too much now, with which the first one works.
        let its = of(&machine, 2);
        works(&mut machine, 1, &its);
        assert_eq!(machine.pages[0].full(), Some(place(2)));
        machine.cross(2, None);
        machine.cross(0, None);
        assert_eq!(machine.pages[0].full(), None);
        machine.whole();
    }

    #[test]
    fn who_goes_on_in_steps_is_brought_the_more_the_longer() {
        let mut stream = Stream::default();
        let mut asks = |page| {
            let (step, count) = stream.asks(page);
            stream.next = Run::new(page, count, step).page(count);
            (step, count)
        };
        assert_eq!(asks(700), (1, 2));
        assert_eq!(asks(702), (1, 4));
        assert_eq!(asks(706), (1, 16));
        assert_eq!(asks(722), (1, 64));
        assert_eq!(asks(786), (1, MOST));
        // Somewhere else, in steps of its own.
        assert_eq!(asks(5000), (1, 2));
        assert_eq!(asks(4872), (1, 2));
        assert_eq!(asks(4744), (-128, 4));
        assert_eq!(asks(4232), (-128, 16));
        assert_eq!(asks(2184), (-128, 16));
        // The same page over and over is no step.
        assert_eq!(asks(2184), (1, 2));
        assert_eq!(asks(2184), (1, 2));
    }

    #[test]
    fn who_goes_through_memory_that_is_partly_here_is_brought_the_rest() {
        let machine = Machine::new(64, &[40, 40], false, 5);
        {
            // Every third page is the lending server's.
            let mut table = lock(&machine.pages[0].table);
            let owners = table.owner.iter_mut().enumerate();
            owners.for_each(|(page, owner)| *owner = if page % 3 == 0 { LENDS } else { HOME });
        }
        let mut asked = Vec::new();
        for page in 0..4 * PER_CHUNK {
            match machine.pages[0].choose(page, 7, true) {
                Choice::Mine | Choice::Coming => {}
                Choice::Bring { run, much, .. } => {
                    assert!(much.is_none() && run.pages().all(|page| page % 3 == 0));
                    machine.pages[0].asked(LENDS, run, false);
                    asked.push(run.count());
                }
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(asked[..6], [1, 2, 6, 22, 43, 43]);
        assert!(asked.len() < 24 && asked.iter().sum::<u32>() >= 4 * PER_CHUNK / 3);
        let run = Run::new(9, 7, 2).only(|page| page > 12 && page != 17);
        assert_eq!(run.pages().collect::<Vec<_>>(), [13, 15, 19, 21]);
        assert_eq!((run.first, run.count(), run.length()), (13, 4, 5));
        assert_eq!(Run::new(9, 7, 2).only(|_| false).count(), 0);
        assert_eq!(Run::new(1, MOST, 1).length(), MOST);
    }

    #[test]
    fn who_goes_through_memory_that_was_nobodys_goes_on_from_chunk_to_chunk() {
        let mut machine = Machine::new(64, &[16, 48], true, 1);
        // The home keeps one of its eight chunks free, for the other server has more.
        let first = 7 * PER_CHUNK;
        (0..first).for_each(|page| machine.reach(page, true));
        let mut asked = Vec::new();
        for page in first..first + 3 * PER_CHUNK {
            if let Choice::Bring { from, run, new, .. } = machine.pages[0].choose(page, 7, true) {
                machine.pages[0].asked(from, run, new);
                asked.push((run.count(), new));
            }
        }
        let counts: Vec<u32> = asked.iter().map(|(count, _)| *count).collect();
        assert_eq!(counts[..8], [2, 4, 16, 64, MOST, MOST, MOST, 42]);
        assert_eq!(counts[8..], [MOST; 8]);
        assert_eq!(asked.iter().filter(|(_, new)| *new).count(), 3);
    }

    #[test]
    fn a_server_keeps_some_room_for_what_it_comes_to_use_as_long_as_another_has_more() {
        // Eight chunks at home, four each on two other servers, and the rest on the disk.
        let machine = Machine::new(64, &[16, 8, 8], true, 1);
        let mut table = lock(&machine.pages[0].table);
        let mut takes = |chunks: &mut dyn Iterator<Item = u32>| {
            let mut took = Vec::new();
            for page in chunks.map(|chunk| chunk * PER_CHUNK) {
                let place = table.takes(page, NOBODY).unwrap();
                table.belongs(page, place, &[]);
                took.push(place);
            }
            took
        };
        // One server that lends is filled before the next begins, whatever lies where; and what lies side by side goes to
        // one server, from either side.
        let (one, other) = (LENDS, LENDS + 1);
        assert_eq!(takes(&mut (0..7)), [HOME; 7]);
        assert_eq!(takes(&mut (7..9)), [other; 2]);
        assert_eq!(takes(&mut (20..22).rev()), [other, one]);
        assert_eq!(takes(&mut [9, 19].into_iter()), [one; 2]);
        // Nobody has room to spare any more, and then nobody has any.
        assert_eq!(takes(&mut (10..13)), [HOME, other, one]);
        assert_eq!(takes(&mut (13..15)), [DISK; 2]);
        assert_eq!(table.takes(15 * PER_CHUNK, DISK), None);
    }

    #[test]
    fn what_lies_ahead_of_who_works_through_memory_is_counted_as_far_as_it_is_that_servers() {
        let machine = Machine::new(400, &[200, 200], true, 1);
        let mut table = lock(&machine.pages[0].table);
        let chunk = |chunk: usize| chunk * PER_CHUNK as usize..(chunk + 1) * PER_CHUNK as usize;
        table.owner.fill(HOME);
        (10..14).for_each(|which| table.owner[chunk(which)].fill(LENDS));
        // Less than half of the next one is that server's.
        table.owner[chunk(14)][..200].fill(LENDS);
        assert_eq!(table.ahead(LENDS, 11, 1, true), 3 * PER_CHUNK);
        assert_eq!(table.ahead(LENDS, 11, -1, true), 2 * PER_CHUNK);
        assert_eq!(table.ahead(LENDS, 11, 1, false), 4 * PER_CHUNK);
        assert_eq!(table.ahead(LENDS, 14, 1, true), 200);
        // It goes to the end of the memory at most, and no further than some way.
        assert_eq!(table.ahead(HOME, 199, 1, true), PER_CHUNK);
        assert_eq!(table.ahead(HOME, 100, 1, true), AHEAD as u32 * PER_CHUNK);
    }

    #[test]
    fn what_was_needed_just_before_something_went_through_memory_does_not_count() {
        let machine = Machine::new(8, &[4, 4], true, 1);
        let home = &machine.pages[0];
        let now = home.milliseconds();
        let long_ago = now.wrapping_add(1 << 30);
        let first = 1000;
        {
            let mut table = lock(&home.table);
            table.needed[(first - MOST - 1) as usize] = now;
            table.needed[(first - MOST) as usize] = now;
            table.needed[(first - 1) as usize] = now | AGAIN;
            table.needed[(first - 2) as usize] = long_ago;
            table.needed[(first + 15) as usize] = now;
            table.needed[(first + 16) as usize] = now;
        }
        home.gone_through(Run::new(first, 16, 1));
        let table = lock(&home.table);
        let needed = |page: u32| table.needed[page as usize];
        assert_eq!(needed(first - MOST - 1), now);
        assert_eq!(needed(first - MOST), 0);
        assert_eq!(needed(first - 1), 0);
        assert_eq!(needed(first - 2), long_ago);
        assert_eq!(needed(first + 15), 0);
        assert_eq!(needed(first + 16), now);
    }

    #[test]
    fn a_map_tells_whose_most_of_each_part_is() {
        let machine = Machine::new(8, &[4, 4], true, 1);
        let home = &machine.pages[0];
        {
            let mut table = lock(&home.table);
            table.owner[..500].fill(HOME);
            table.owner[500..1200].fill(LENDS);
            table.owner[1200..1400].fill(DISK);
        }
        assert_eq!(home.map(4), "12d.");
        assert_eq!(home.map(1), "2");
        assert_eq!((home.map(3).len(), home.map(1 << 20).len()), (3, 2048));
    }

    #[test]
    fn a_chunk_is_worked_through_when_it_is_asked_for_again_and_again() {
        let mut machine = Machine::new(2048, &[1024, 1024], false, 3);
        let total = machine.pages[0].total;
        lock(&machine.pages[0].table).owner.fill(LENDS);
        let much = |machine: &Machine, page| match machine.pages[0].choose(page, 7, true) {
            Choice::Bring { much, .. } => much.is_some(),
            other => panic!("{other:?}"),
        };
        // One page here and one there, a hundred times as many as a chunk takes to count as worked through.
        for _ in 0..100_000 {
            let page = machine.any(u64::from(total)) as u32;
            assert!(!much(&machine, page));
        }
        // In two chunks alone, in any order.
        assert!((0..200).any(|_| {
            let page = 5 * PER_CHUNK + machine.any(u64::from(2 * PER_CHUNK)) as u32;
            much(&machine, page)
        }));
        // In order, through all of it: each chunk is known by its first page then,
        let mut page = 0;
        while page < total {
            much(&machine, page);
            page = lock(&machine.pages[0].table).streams[0].next;
        }
        // for whoever goes on from there, and not for one that needs a page of it,
        let goes_on = |page| [much(&machine, page), much(&machine, page + 2)];
        assert_eq!(goes_on(900 * PER_CHUNK), [false, true]);
        assert_eq!(goes_on(77 * PER_CHUNK), [false, true]);
        // until it was in vain to go for one of them.
        machine.pages[0].in_vain(77 * PER_CHUNK);
        assert_eq!(goes_on(901 * PER_CHUNK), [false, false]);
    }

    #[test]
    fn several_that_take_turns_on_the_processors_are_told_apart() {
        let mut machine = Machine::new(1024, &[512, 512], false, 3);
        lock(&machine.pages[0].table).owner.fill(LENDS);
        let asks =
            |machine: &Machine, page, thread| match machine.pages[0].choose(page, thread, true) {
                Choice::Bring { run, .. } => (run.count(), run.step),
                other => panic!("{other:?}"),
            };
        let mut at = [10_000, 50_000, 90_000];
        for count in [2, 4, 16, 64, MOST, MOST] {
            for (which, page) in at.iter_mut().enumerate() {
                // Each comes to be on the other processor now and then, and others need a page here and there.
                let thread = machine.any(2) as i32;
                assert_eq!(
                    asks(&machine, *page, thread),
                    (count.min(PER_CHUNK), 1),
                    "{which}"
                );
                *page += count;
                for _ in 0..3 {
                    let page = 120_000 + machine.any(100_000) as u32;
                    asks(&machine, page, thread);
                }
            }
        }
        // More than are followed: the one that asked for nothing for the longest is new again.
        for page in 0..STREAMS as u32 {
            asks(&machine, 230_000 + page * page * 100, 5);
        }
        assert_eq!(asks(&machine, at[0], 0), (2, 1));
    }

    #[test]
    fn a_page_needed_again_stays_longer_and_one_needed_once_goes() {
        let machine = Machine::new(8, &[4, 4], false, 1);
        let mut table = lock(&machine.pages[0].table);
        let mut again = |away: u64, times: u64| {
            table.crossings += away;
            let until = table.keep(5, false);
            assert_eq!(until, table.crossings + times * KEPT);
            // It went back when it was to.
            table.crossings = until;
            table.went[5] = until as u32;
        };
        again(100, 1);
        again(2, 2);
        again(2 * KEPT, 4);
        // It was not needed for longer than it had been kept.
        again(4 * KEPT + 1, 1);
    }

    /// `page` is here too from now on, and goes back at the crossing `until`.
    fn guest(table: &mut Table, page: u32, until: u64) {
        let (slot, still) = (table.shares[0].was.take(), 0);
        let both = Both {
            page,
            slot,
            until,
            still,
        };
        table.add(0, both, false);
    }

    #[test]
    fn what_is_brought_counts_as_crossings_do_where_there_are_few() {
        let machine = Machine::new(8, &[4, 4], false, 1);
        let mut table = lock(&machine.pages[0].table);
        table.owner.fill(LENDS);
        let bring = |table: &mut Table, page: u32| {
            let until = table.keep(page, false);
            guest(table, page, until);
        };
        // Needed again and again, some time ago.
        for _ in 0..4 {
            bring(&mut table, 5);
            table.crossings += 1;
            table.go_back(0, false, 0);
        }
        bring(&mut table, 5);
        let most = most_kept(KEPT_LEAST_PAGES);
        for page in 6..6 + most {
            bring(&mut table, page);
        }
        // It is still worth more than the first of those that were brought since,
        let gone = table.go_back(0, false, most);
        assert!(gone.contains(&6) && !gone.contains(&5) && !gone.contains(&(5 + most)));
        // and stays no longer than many times as many as are kept.
        for page in 0..(most << 4) {
            table.keep(1500 + page % 500, false);
        }
        assert!(table.go_back(0, false, most).contains(&5));
    }

    #[test]
    fn what_is_needed_once_goes_back_and_what_is_needed_again_stays() {
        let machine = Machine::new(8, &[4, 4], false, 1);
        let mut table = lock(&machine.pages[0].table);
        table.crossings = 100;
        assert_eq!(table.keep(5, true), 0);
        table.went[5] = 101;
        table.crossings = 102;
        assert_eq!(table.keep(5, true), 102 + 2 * KEPT);
    }

    #[test]
    fn no_more_go_back_early_than_have_to() {
        let machine = Machine::new(8, &[4, 4], false, 1);
        let mut table = lock(&machine.pages[0].table);
        table.owner[..PER_CHUNK as usize].fill(LENDS);
        table.crossings = 60;
        for (page, until) in [70, 65, 80, 71, 55, 90].into_iter().enumerate() {
            guest(&mut table, page as u32, until);
        }
        assert_eq!(table.go_back(0, false, 6), [4]);
        assert!(table.go_back(0, false, 5).is_empty());
        assert_eq!(table.go_back(0, false, 4), [1]);
        let mut both = table.go_back(0, false, 2);
        both.sort_unstable();
        assert_eq!((both, table.shares[0].guests), (vec![0, 3], [2, 0]));
    }

    #[test]
    fn a_page_written_as_soon_as_it_is_here_goes_along_as_it_was_written() {
        let machine = Machine::new(8, &[4, 4], false, 1);
        let [here, there] = &machine.pages[..] else {
            panic!("two servers");
        };
        there.take(3, HOME).unwrap();
        here.leave_to(3, LENDS, LENDS);
        let mut contents = Vec::new();
        there.give(HOME, one(3), &mut contents).unwrap();
        // One processor waited for the page, and another writes into it before the first is told that it is here.
        here.copy(3, &contents).unwrap();
        // SAFETY: a byte of a page that is here, of a mapping only this thread touches.
        unsafe { *here.plain.page(3) = 7 };
        here.put(LENDS, one(3), &contents, true).unwrap();
        let changed = here.leave(LENDS).changed;
        assert_eq!(
            (&changed.pages[..], &changed.lines[..]),
            (&[3][..], &[1][..])
        );
        assert_eq!((changed.contents[0], changed.contents.len()), (7, LINE));
    }

    /// Has `page`, the other server's, on both for good, and the processors cross so often that it is sealed on both.
    fn sealed(machine: &mut Machine, page: u32) {
        machine.reach(page, true);
        lock(&machine.pages[0].table).shares[0].both[0].until = u64::MAX;
        for _ in 0..2 * (u32::from(STILL) + 1) {
            machine.cross(1 - machine.at, None);
        }
        for pages in &machine.pages {
            assert_eq!(lock(&pages.table).shares[0].at[page as usize], 1 | SEALED);
        }
    }

    #[test]
    fn a_write_into_a_sealed_page_is_told_and_goes_along() {
        let mut machine = Machine::new(8, &[4, 4], false, 1);
        machine.pages[1].take(3, HOME).unwrap();
        machine.pages[0].leave_to(3, LENDS, LENDS);
        sealed(&mut machine, 3);
        let [here, there] = &machine.pages[..] else {
            panic!("two servers");
        };
        let faults = here.faults().unwrap();
        let read = |pages: &Pages| -> u8 {
            // SAFETY: a byte of a page that is here, as the machine reads it.
            unsafe { ((pages.host(3, 1)[0] + 100) as *const u8).read_volatile() }
        };
        assert_eq!((read(here), read(there)), (0, 0));
        std::thread::scope(|scope| {
            let at = here.host(3, 1)[0] + 100;
            // SAFETY: a byte of a page that is here, as the machine writes it: it waits until it is told.
            let writes = scope.spawn(move || unsafe { (at as *mut u8).write_volatile(7) });
            let mut waiting = Vec::new();
            while waiting.is_empty() {
                here.waiting(&faults, &mut waiting);
            }
            assert!(!writes.is_finished());
            assert_eq!(waiting.len(), 1);
            assert_eq!((waiting[0].page, waiting[0].sealed), (3, true));
            here.unseal(3);
            writes.join().unwrap();
        });
        assert_eq!(read(here), 7);
        // It is looked at again, and what changed goes to where it is sealed still.
        machine.cross(1 - machine.at, None);
        let [here, there] = &machine.pages[..] else {
            panic!("two servers");
        };
        assert_eq!((read(here), read(there)), (7, 7));
        assert_eq!(lock(&there.table).shares[0].at[3], 1 | SEALED);
        assert_eq!(lock(&here.table).shares[0].at[3], 1);
    }

    #[test]
    fn a_sealed_page_that_goes_back_is_brought_anew_and_can_be_written() {
        let mut machine = Machine::new(8, &[4, 4], false, 1);
        machine.pages[1].take(3, HOME).unwrap();
        machine.pages[0].leave_to(3, LENDS, LENDS);
        sealed(&mut machine, 3);
        let gone = lock(&machine.pages[0].table).go_back(0, true, 0);
        assert_eq!(gone, [3]);
        machine.pages[0].forget(&gone);
        let dropped = Heard {
            dropped: &gone,
            ..Heard::default()
        };
        machine.pages[1].arrive(HOME, dropped).unwrap();
        let both = |server: usize| machine.pages[server].counts().both;
        assert_eq!((both(0), both(1)), (0, 0));
        machine.reach(3, true);
        let here = &machine.pages[0];
        assert_eq!(lock(&here.table).shares[0].at[3], 1);
        // SAFETY: a byte of a page that is here and not sealed, as the machine writes it.
        unsafe { (here.host(3, 1)[0] as *mut u8).write_volatile(9) };
        machine.cross(1 - machine.at, None);
        // SAFETY: a byte of a page that is there, as the machine reads it.
        let read = unsafe { (machine.pages[1].host(3, 1)[0] as *const u8).read_volatile() };
        assert_eq!(read, 9);
    }

    #[test]
    fn what_the_other_server_says_is_not_taken_on_trust() {
        let machine = Machine::new(8, &[4, 4], false, 1);
        let pages = &machine.pages[0];
        let arrive = |took: &[u32], came: &[u32], lines: &[u64], bytes: usize, own: &[u32]| {
            let heard = Heard {
                took,
                pages: came,
                lines,
                contents: &vec![0; bytes],
                dropped: &[],
                own,
            };
            pages.arrive(LENDS, heard).is_ok()
        };
        assert!(!arrive(&[4], &[], &[], 0, &[]));
        assert!(!arrive(&[], &[3], &[1], LINE, &[]));
        assert!(!arrive(&[], &[3], &[3], LINE, &[]));
        assert!(!arrive(&[], &[3], &[], 0, &[]));
        assert!(!arrive(&[], &[3], &[1], 63, &[]));
        assert!(!arrive(&[], &[u32::MAX], &[1], LINE, &[]));
        assert!(!arrive(&[], &[], &[], 0, &[3]));
        assert!(!arrive(&[1], &[], &[], 0, &[3, 700]));
        // Nothing of it was taken in.
        assert_eq!(pages.whose(700), NOBODY);
        assert!(arrive(&[1], &[], &[], 0, &[700]));
        assert_eq!(pages.whose(700), LENDS);
        let dropped = Heard {
            dropped: &[u32::MAX],
            ..Heard::default()
        };
        assert!(pages.arrive(LENDS, dropped).is_ok());
        assert!(pages.arrive(LENDS + 1, Heard::default()).is_err());
        pages.take(0, HOME).unwrap();
        assert!(!arrive(&[0], &[], &[], 0, &[]));
        let mut contents = Vec::new();
        let mut give =
            |first, count, step| pages.give(LENDS, Run::new(first, count, step), &mut contents);
        assert!(give(1, 4, 1).is_ok());
        assert!(give(4, 2, -4).is_ok());
        assert!(give(4, 3, -4).is_err());
        assert!(give(1, 2, i32::MAX).is_err());
        assert!(give(2 * PER_CHUNK, 1, 1).is_err());
        assert!(give(pages.total - 1, 16, 1).is_err());
        assert!(give(u32::MAX, 16, 1).is_err());
    }
}
