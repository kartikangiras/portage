//! Where each page of a machine that lives on two servers is.
//!
//! The machine's memory is laid out whole on both servers, and each 2 MiB of it (a chunk) belongs to one of them: to
//! the first the machine touched it on, while that one has room. A page of the other server's is brought here when
//! something here needs it, and from then on lies on both. The machine's processors run on one server at a time, all
//! of them, so a page on both is only ever changed on one: as they leave, what changed since they came goes with
//! them, and nothing else has to be kept the same.
//!
//! What touches a page that is not here waits in the host's kernel (userfaultfd) until it is.

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex};

use anyhow::Context;
use vm_memory::{GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};

use crate::vm::bus::lock;

pub const PAGE: usize = 4096;
/// What goes along of a page that changed: the lines of it that did.
const LINE: usize = 64;
pub const CHUNK: usize = 2 << 20;
pub const PER_CHUNK: u32 = (CHUNK / PAGE) as u32;
/// The most pages brought here at once.
pub const MOST: u32 = 128;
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
/// What this vmm takes by itself, and what is noted of each page of the machine, in bytes: here, and by the kernel in its
/// tables for the two places that have it, for KVM and for the file that it lies in.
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
/// the other server's pages that are kept here, of which twice as many are until the processors leave.
pub fn beside(memory: u64) -> u64 {
    let pages = u32::try_from(memory / PAGE as u64).unwrap_or(u32::MAX);
    let kept = 2 * u64::from(most_kept(pages)) + u64::from(most_sealed(pages));
    OWN + u64::from(pages) * NOTED + kept * PAGE as u64
}

/// One of the two servers a machine lives on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Who {
    /// The one that has the machine's devices, and where it starts.
    Home = 1,
    /// The one that lends its memory and its processors.
    Away = 2,
}

impl Who {
    pub fn other(self) -> Self {
        match self {
            Self::Home => Self::Away,
            Self::Away => Self::Home,
        }
    }
}

/// Pages that are as far from each other each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub first: u32,
    pub count: u32,
    pub step: i32,
}

impl Run {
    pub fn pages(self) -> impl Iterator<Item = u32> {
        (0..self.count.cast_signed())
            .map(move |at| self.first.wrapping_add_signed(at.wrapping_mul(self.step)))
    }

    /// The page that would come next.
    fn after(self) -> u32 {
        let far = self.count.cast_signed().wrapping_mul(self.step);
        self.first.wrapping_add_signed(far)
    }
}

/// How one thread goes through memory of the other server's.
#[derive(Clone, Copy, Default)]
struct Stream {
    /// The page it last asked for, and how far that was from the one before.
    last: u32,
    step: i32,
    /// How far from each other the pages were that it was brought then, and the one it asks for next if it goes on.
    by: i32,
    next: u32,
    /// How often in a row it went on.
    run: u32,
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

/// What the memory here does about a page something here waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// It is here, or may be made here: whoever waits goes on.
    Wake,
    /// Its chunk belonged to nobody: this server's from now on.
    Take,
    /// It is the other server's: it is brought here, and the rest of `run` with it, or the processors go there. `new`
    /// when its chunk belonged to nobody and becomes the other's; `much` when the machine works through the chunk.
    Bring { run: Run, new: bool, much: bool },
}

/// What was seen of a chunk of the other server's.
#[derive(Clone, Copy)]
struct Seen {
    /// How many pages were brought for asks in it, each soon after the one before, which was the `asked`th of all.
    fresh: u32,
    asked: u32,
    /// Whether the machine works through it, as far as is known, and how often it was in vain to go to it for that.
    much: bool,
    vain: u8,
}

const NOTHING_SEEN: Seen = Seen {
    fresh: 0,
    asked: 0,
    much: false,
    vain: 0,
};

struct Both {
    page: u32,
    /// The crossing at which it goes back, for one of the other server's.
    until: u64,
    /// At how many crossings in a row it had not changed here.
    still: u16,
}

struct Table {
    me: Who,
    owner: Vec<Option<Who>>,
    held: [u32; 3],
    room: [u32; 3],
    /// Each page's place in `both`, or in `sealed` and marked SEALED, and one: 0 for a page that is on one server only.
    at: Vec<u32>,
    both: Vec<Both>,
    /// Those of the pages on both that the host watches: they went into it at the crossing `until`.
    sealed: Vec<Both>,
    /// The other server's of each.
    guests: [usize; 2],
    /// How often each page was written into after it was sealed.
    broke: Vec<u8>,
    /// Whether the host watches for writes into each chunk of this server's.
    watched: Vec<bool>,
    /// How long each page was last kept, as KEPT doubled so many times, and the crossing at which it went back.
    kept: Vec<u8>,
    went: Vec<u32>,
    seen: Vec<Seen>,
    /// By thread, since the processors came here.
    streams: HashMap<i32, Stream>,
    /// The chunks this server took since the processors last left it, which the other does not know of yet.
    took: Vec<u32>,
    /// How often something here asked for pages of the other server's.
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

    fn page(&self, page: u32) -> *mut u8 {
        debug_assert!((page as usize) < self.size / PAGE);
        // SAFETY: the page lies inside the mapping.
        unsafe { self.at.add(page as usize * PAGE) }
    }

    fn forget(&self, page: u32, count: usize) {
        // SAFETY: the pages lie inside this private mapping, and nothing holds a reference into them.
        unsafe { libc::madvise(self.page(page).cast(), count * PAGE, libc::MADV_DONTNEED) };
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

/// What travels with the processors of the machine's memory.
pub struct Changes {
    pub took: Vec<u32>,
    pub changed: Changed,
    pub dropped: Vec<u32>,
}

const SEALED: u32 = 1 << 31;

/// A page something here waits for, and the thread that does: for the page to be here, or to write into it, `sealed`.
pub struct Fault {
    pub page: u32,
    pub sealed: bool,
    pub thread: i32,
}

pub struct Pages {
    me: Who,
    total: u32,
    file: Arc<File>,
    /// The machine's memory as the machine itself reaches it: an access of a page that is not here waits.
    stretches: Vec<Stretch>,
    faults: Mutex<Option<Arc<OwnedFd>>>,
    /// The same memory as this module reaches it: never waits, and touches only what is here.
    plain: Area,
    /// Each page on both as it was when the processors last crossed.
    was: Area,
    /// Whether the host tells of writes into pages that are here.
    seals: bool,
    table: Mutex<Table>,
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

fn order<T>(fd: RawFd, what: libc::c_ulong, argument: &mut T) -> io::Result<()> {
    // SAFETY: each of this module's calls passes the structure the named ioctl reads and writes, alive for the call.
    match unsafe { libc::ioctl(fd, what, std::ptr::from_mut(argument)) } {
        result if result < 0 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

impl Table {
    fn theirs(&self, page: u32) -> bool {
        self.owner[(page / PER_CHUNK) as usize] == Some(self.me.other())
    }

    /// The page of `both` is on both servers from now on, `sealed` or not.
    fn add(&mut self, both: Both, sealed: bool) {
        self.guests[usize::from(sealed)] += usize::from(self.theirs(both.page));
        let (list, mark) = match sealed {
            true => (&mut self.sealed, SEALED),
            false => (&mut self.both, 0),
        };
        self.at[both.page as usize] = (list.len() as u32 + 1) | mark;
        list.push(both);
    }

    /// `page` is on both no more, if it was.
    fn remove(&mut self, page: u32) -> Option<Both> {
        let at = std::mem::take(self.at.get_mut(page as usize)?);
        let place = (at & !SEALED).checked_sub(1)?;
        let sealed = at & SEALED != 0;
        self.guests[usize::from(sealed)] -= usize::from(self.theirs(page));
        let list = match sealed {
            true => &mut self.sealed,
            false => &mut self.both,
        };
        let both = list.swap_remove(place as usize);
        if let Some(moved) = list.get(place as usize) {
            self.at[moved.page as usize] = at;
        }
        Some(both)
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

    /// Takes the other server's pages out of `both`, or `sealed`, that go back now: those whose time has come, and the
    /// next ones until at most `most` are left.
    fn go_back(&mut self, sealed: bool, most: u32) -> Vec<u32> {
        let list = if sealed { &self.sealed } else { &self.both };
        let theirs = list.iter().filter(|both| self.theirs(both.page));
        let mut order: Vec<(u64, u32)> = theirs.map(|both| (both.until, both.page)).collect();
        let over = order.len().saturating_sub(most as usize);
        if over > 0 {
            order.select_nth_unstable(over - 1);
        }
        let time = self.time();
        let now = if sealed { 0 } else { time };
        let goes = order.iter().enumerate();
        let pages: Vec<u32> = goes
            .filter(|(at, (until, _))| *at < over || *until <= now)
            .map(|(_, (_, page))| *page)
            .collect();
        for &page in &pages {
            self.remove(page);
            self.went[page as usize] = time as u32;
        }
        pages
    }
}

impl Pages {
    /// The memory of a machine that starts now, all of it nobody's: `home` and `away` are what each server gives it.
    pub fn new(me: Who, guest: &GuestMemoryMmap, home: u64, away: u64) -> anyhow::Result<Self> {
        let mut stretches = Vec::new();
        let mut file = None;
        for region in guest.iter() {
            let place = region
                .file_offset()
                .context("the machine's memory is no file, and cannot lie on two servers")?;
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
        let chunks = size.div_ceil(CHUNK);
        let room = [
            0,
            u32::try_from(usize::try_from(home)? / CHUNK)?,
            u32::try_from(usize::try_from(away)? / CHUNK)?,
        ];
        anyhow::ensure!(
            (room[1] + room[2]) as usize >= chunks,
            "the two servers give {} MiB, less than the machine's {}",
            (room[1] + room[2]) * 2,
            size >> 20
        );
        anyhow::ensure!(total < SEALED, "the machine is too large to spread");
        let (faults, seals) = watch(&stretches)?;
        Ok(Self {
            me,
            total,
            plain: Area::new(size, Some(&file)).context("cannot map the machine's memory")?,
            was: Area::new(size, None).context("cannot map what the memory was")?,
            file,
            stretches,
            faults: Mutex::new(Some(Arc::new(faults))),
            seals,
            table: Mutex::new(Table {
                me,
                owner: vec![None; chunks],
                held: [0; 3],
                room,
                at: vec![0; total as usize],
                both: Vec::new(),
                sealed: Vec::new(),
                guests: [0; 2],
                broke: vec![0; total as usize],
                watched: vec![false; chunks],
                kept: vec![0; total as usize],
                went: vec![0; total as usize],
                seen: vec![NOTHING_SEEN; chunks],
                streams: HashMap::new(),
                took: Vec::new(),
                asks: 0,
                crossings: 0,
                brought: 0,
                for_one: u64::from(most_kept(total)) / KEPT,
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

    fn fd(&self) -> Option<RawFd> {
        lock(&self.faults).as_ref().map(|faults| faults.as_raw_fd())
    }

    pub fn wake(&self, page: u32, count: u32) {
        if let Some(fd) = self.fd() {
            let _ = order(fd, UFFDIO_WAKE, &mut self.host(page, count));
        }
    }

    /// What to do about `page`, which `thread` waits for here, that of a `processor` or of a device.
    pub fn choose(&self, page: u32, thread: i32, processor: bool) -> Choice {
        let mut table = lock(&self.table);
        let chunk = (page / PER_CHUNK) as usize;
        let table = &mut *table;
        let mut new = false;
        match table.owner[chunk] {
            Some(who) if who == self.me => return Choice::Wake,
            _ if table.at[page as usize] != 0 => return Choice::Wake,
            None if table.held[self.me as usize] < table.room[self.me as usize] => {
                return Choice::Take;
            }
            None => new = true,
            Some(_) => {}
        }
        let other = self.me.other();
        table.asks = table.asks.wrapping_add(1);
        let stream = table.streams.entry(thread).or_default();
        let (step, likely) = stream.asks(page);
        let through = step == 1 && stream.run >= 4;
        let beside = [chunk.wrapping_sub(1), chunk + 1].iter().any(|at| {
            let owner = table.owner.get(*at).copied().flatten();
            owner == Some(other) && table.seen[*at].much
        });
        let seen = &mut table.seen[chunk];
        if table.asks.wrapping_sub(seen.asked) > SOON {
            seen.fresh = 0;
        }
        seen.asked = table.asks;
        if processor && !new {
            let fresh = seen.fresh >> seen.vain;
            seen.much |= through || fresh >= 96 || (beside && fresh >= 8);
        }
        let likely = likely.max(if seen.fresh >= 64 { 16 } else { 1 });
        let mut run = Run {
            first: page,
            count: likely,
            step,
        };
        let there = |page: u32| {
            let at = (page / PER_CHUNK) as usize;
            let theirs = match new {
                true => at == chunk,
                false => table.owner.get(at).copied().flatten() == Some(other),
            };
            theirs && table.at.get(page as usize) == Some(&0)
        };
        run.count = run.pages().take_while(|page| there(*page)).count() as u32;
        table.streams.entry(thread).or_default().next = run.after();
        let seen = &mut table.seen[chunk];
        seen.fresh += run.count;
        Choice::Bring {
            run,
            new,
            much: seen.much,
        }
    }

    /// Whether twice as many of the other server's pages are here as are kept when the processors next leave.
    pub fn full(&self) -> bool {
        lock(&self.table).guests[0] > 2 * self.most() as usize
    }

    /// How many of the other server's pages are kept here at most.
    fn most(&self) -> u32 {
        most_kept(self.total)
    }

    /// It was in vain that the processors went to the chunk of `page`: next time more has to speak for it. What they
    /// worked through before they do not work through now.
    pub fn in_vain(&self, page: u32) {
        let mut table = lock(&self.table);
        for seen in &mut table.seen {
            seen.much = false;
        }
        if let Some(seen) = table.seen.get_mut((page / PER_CHUNK) as usize) {
            seen.vain = (seen.vain + 1).min(3);
        }
    }

    /// Makes the chunk of `page` this server's: the host gives its pages as they are touched. `told` when the other
    /// server knows.
    pub fn take(&self, page: u32, told: bool) -> io::Result<()> {
        let chunk = page / PER_CHUNK;
        {
            let mut table = lock(&self.table);
            if table.owner[chunk as usize].is_some() {
                return Ok(());
            }
            table.owner[chunk as usize] = Some(self.me);
            table.held[self.me as usize] += 1;
            if !told {
                table.took.push(chunk);
            }
        }
        match self.fd() {
            Some(fd) => order(
                fd,
                UFFDIO_UNREGISTER,
                &mut self.host(chunk * PER_CHUNK, PER_CHUNK),
            ),
            None => Ok(()),
        }
    }

    /// The chunk of `page`, nobody's until now, is the other server's.
    pub fn leave_to_other(&self, page: u32) {
        let mut table = lock(&self.table);
        let chunk = (page / PER_CHUNK) as usize;
        if table.owner[chunk].is_none() {
            let other = self.me.other();
            table.owner[chunk] = Some(other);
            table.held[other as usize] += 1;
        }
    }

    /// Puts `contents` where the pages from `page` on lie, as far as they are not here: each is here whole or not at
    /// all to whatever touches it. What waits for them is not told.
    fn copy(&self, page: u32, contents: &[u8]) -> io::Result<()> {
        let Some(fd) = self.fd() else {
            return Ok(());
        };
        let mut left = contents;
        while !left.is_empty() {
            let page = page + ((contents.len() - left.len()) / PAGE) as u32;
            let [to, size] = self.host(page, (left.len() / PAGE) as u32);
            let mut copy = [to, left.as_ptr().addr() as u64, size, DONT_WAKE, 0];
            let done = match order(fd, UFFDIO_COPY, &mut copy) {
                Ok(()) => size,
                Err(error) if error.raw_os_error() == Some(libc::EAGAIN) => {
                    copy[4].cast_signed().max(0).cast_unsigned()
                }
                Err(error) if error.raw_os_error() == Some(libc::EEXIST) => PAGE as u64,
                Err(error) => return Err(error),
            };
            left = &left[done as usize..];
        }
        Ok(())
    }

    /// Puts `contents`, the other server's pages of `run`, here: on both from now on. `processor` when one waits for
    /// them, and not a device.
    pub fn put(&self, run: Run, contents: &[u8], processor: bool) -> io::Result<()> {
        if run.step == 1 {
            self.copy(run.first, contents)?;
        } else {
            for (page, contents) in run.pages().zip(contents.as_chunks::<PAGE>().0) {
                self.copy(page, contents)?;
            }
        }
        // What many are brought of at a time the machine works through.
        let once = !processor || (run.count >= 16 && run.step == 1);
        {
            let mut table = lock(&self.table);
            for (page, contents) in run.pages().zip(contents.as_chunks::<PAGE>().0) {
                if table.at[page as usize] != 0 {
                    continue;
                }
                let until = table.keep(page, once);
                self.share(&mut table, page, until, contents);
            }
        }
        // Whoever waits for another of them asked for it, and is told then.
        self.wake(run.first, 1);
        Ok(())
    }

    /// `page` is on both servers from now on, and was `contents` as the processors last crossed: it may be another by
    /// now, for one that runs did not wait. `until` is the crossing at which it goes back to the other server, for one
    /// of that server's.
    fn share(&self, table: &mut Table, page: u32, until: u64, contents: &[u8; PAGE]) {
        // SAFETY: a whole page of a mapping of the machine's size, which nobody reads before it is on both.
        unsafe { std::ptr::copy_nonoverlapping(contents.as_ptr(), self.was.page(page), PAGE) };
        let still = 0;
        table.add(Both { page, until, still }, false);
    }

    /// Gives the other server this one's pages of `run`: on both from now on.
    pub fn give(&self, run: Run, into: &mut Vec<u8>) -> anyhow::Result<()> {
        let mut table = lock(&self.table);
        into.clear();
        for page in run.pages() {
            let owner = table.owner.get((page / PER_CHUNK) as usize);
            anyhow::ensure!(
                page < self.total && owner == Some(&Some(self.me)),
                "the other server asks for the page {page:#x}, which is not here"
            );
            // SAFETY: a whole page of this server's own memory, which stays as it is while the processors are away.
            let contents = unsafe { &*self.plain.page(page).cast::<[u8; PAGE]>() };
            into.extend_from_slice(contents);
            if table.at[page as usize] == 0 {
                self.share(&mut table, page, u64::MAX, contents);
            }
        }
        Ok(())
    }

    /// What of the memory goes with the processors as they leave: once nothing here changes it any more.
    pub fn leave(&self) -> Changes {
        let mut table = lock(&self.table);
        let table = &mut *table;
        table.crossings += 1;
        table.asks = table.asks.wrapping_add(SOON);
        table.streams.clear();
        let changed = self.changed(&mut table.both);
        let mut dropped = table.go_back(false, self.most());
        dropped.extend(table.go_back(true, most_sealed(self.total)));
        Changes {
            took: std::mem::take(&mut table.took),
            changed,
            dropped,
        }
    }

    /// Seals the pages that did not change here for long, once the processors are away: nothing writes into them then.
    pub fn seal(&self) {
        let (true, Some(fd)) = (self.seals, self.fd()) else {
            return;
        };
        let mut table = lock(&self.table);
        let table = &mut *table;
        let still = table.both.iter().filter(|both| {
            let broke = table.broke[both.page as usize];
            both.still >= STILL << broke
        });
        let mut still: Vec<u32> = still.take(SEALS).map(|both| both.page).collect();
        still.sort_unstable();
        for run in still.chunk_by(|page, next| *next == page + 1 && next % PER_CHUNK != 0) {
            let (first, count) = (run[0], run.len());
            let chunk = first / PER_CHUNK;
            if !table.theirs(first) && !table.watched[chunk as usize] {
                let [at, size] = self.host(chunk * PER_CHUNK, PER_CHUNK);
                if order(fd, UFFDIO_REGISTER, &mut [at, size, WRITES, 0]).is_err() {
                    continue;
                }
                table.watched[chunk as usize] = true;
            }
            let [at, size] = self.host(first, count as u32);
            if order(fd, UFFDIO_WRITEPROTECT, &mut [at, size, SEAL]).is_err() {
                continue;
            }
            for &page in run {
                if let Some(both) = table.remove(page) {
                    let until = table.crossings;
                    table.add(Both { until, ..both }, true);
                }
            }
            self.was.forget(first, count);
        }
    }

    /// Lets who writes into `page`, which was sealed, go on: it is looked at again from now on.
    pub fn unseal(&self, page: u32) {
        let mut table = lock(&self.table);
        let table = &mut *table;
        if table
            .at
            .get(page as usize)
            .is_some_and(|at| at & SEALED != 0)
            && let Some(both) = table.remove(page)
        {
            // SAFETY: whole pages of mappings of the machine's size: the first is here, and sealed still.
            unsafe {
                std::ptr::copy_nonoverlapping(self.plain.page(page), self.was.page(page), PAGE);
            }
            let until = match table.theirs(page) {
                true => table.keep(page, false),
                false => u64::MAX,
            };
            table.add(
                Both {
                    until,
                    still: 0,
                    ..both
                },
                false,
            );
            let broke = &mut table.broke[page as usize];
            *broke = (*broke + 1).min(BROKE_MOST);
        }
        if let Some(fd) = self.fd() {
            let [at, size] = self.host(page, 1);
            let _ = order(fd, UFFDIO_WRITEPROTECT, &mut [at, size, UNSEAL]);
        }
    }

    /// What changed of the pages of `both` since the processors last crossed: what they are now is what they were from
    /// here on.
    fn changed(&self, both: &mut [Both]) -> Changed {
        let look = |part: &Mutex<&mut [Both]>| {
            let mut changed = Changed::default();
            for both in lock(part).iter_mut() {
                let lines = self.lines(both.page, &mut changed.contents);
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
                let name = String::from("virtax-wide-look");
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

    /// Which lines of `page`, on both, are others than they were, a bit for each: they are added to `into`, and were
    /// what they are now from here on.
    fn lines(&self, page: u32, into: &mut Vec<u8>) -> u64 {
        // SAFETY: both are whole pages of mappings of the machine's size; nothing changes the first now, and nobody
        // else has the second.
        let (now, was) = unsafe {
            (
                &*self.plain.page(page).cast::<[u8; PAGE]>(),
                &mut *self.was.page(page).cast::<[u8; PAGE]>(),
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

    /// Gives back to the host the pages that went to the other server for good.
    pub fn forget(&self, dropped: &[u32]) {
        for (from, count) in runs(&mut dropped.to_vec()) {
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
                tracing::error!(error = %io::Error::last_os_error(), "a page that went to the other server stays here");
            }
            self.was.forget(from, count);
        }
    }

    /// Takes in what came with the processors.
    pub fn arrive(
        &self,
        took: &[u32],
        pages: &[u32],
        lines: &[u64],
        contents: &[u8],
        dropped: &[u32],
    ) -> anyhow::Result<()> {
        let mut table = lock(&self.table);
        let table = &mut *table;
        let other = self.me.other();
        for &chunk in took {
            let owner = table
                .owner
                .get_mut(chunk as usize)
                .context("the other server took memory the machine does not have")?;
            anyhow::ensure!(
                owner.is_none(),
                "both servers took the chunk {chunk} of the machine's memory"
            );
            *owner = Some(other);
            table.held[other as usize] += 1;
        }
        let count: usize = lines.iter().map(|lines| lines.count_ones() as usize).sum();
        anyhow::ensure!(
            lines.len() == pages.len() && contents.len() == count * LINE,
            "what came with the processors is cut short"
        );
        let mut contents = contents.as_chunks::<LINE>().0.iter();
        for (&page, lines) in pages.iter().zip(lines) {
            let at = table.at.get(page as usize).copied().unwrap_or(0);
            anyhow::ensure!(
                at != 0,
                "the page {page:#x} came, and is not on both servers"
            );
            // What a sealed page was is not kept: it is what it is now.
            let keeps = at & SEALED == 0;
            // SAFETY: whole pages of mappings of the machine's size, and nothing here touches them until the processors run.
            let (now, was) = unsafe {
                (
                    &mut *self.plain.page(page).cast::<[u8; PAGE]>(),
                    &mut *self.was.page(page).cast::<[u8; PAGE]>(),
                )
            };
            let both = now
                .as_chunks_mut::<LINE>()
                .0
                .iter_mut()
                .zip(was.as_chunks_mut::<LINE>().0);
            let which = both.enumerate().filter(|(at, _)| lines >> at & 1 != 0);
            for ((_, (now, was)), line) in which.zip(&mut contents) {
                *now = *line;
                if keeps {
                    *was = *line;
                }
            }
        }
        let mut gone = dropped.to_vec();
        gone.retain(|page| table.remove(*page).is_some());
        for (from, count) in runs(&mut gone) {
            self.was.forget(from, count);
        }
        Ok(())
    }

    /// Whether pages that do not change are sealed here: a host whose kernel cannot tell of writes has them all looked at.
    pub fn seals(&self) -> bool {
        self.seals
    }

    /// How many of the pages on both are sealed here.
    pub fn sealed(&self) -> usize {
        lock(&self.table).sealed.len()
    }

    /// The chunks of each server, of the machine's, and the pages on both.
    pub fn counts(&self) -> (u32, u32, u32, u32) {
        let table = lock(&self.table);
        (
            table.held[Who::Home as usize],
            table.held[Who::Away as usize],
            table.owner.len() as u32,
            (table.both.len() + table.sealed.len()) as u32,
        )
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
        order(faults.as_raw_fd(), UFFDIO_API, &mut [UFFD_API, wants, 0])?;
        Ok(faults)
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
        order(faults.as_raw_fd(), UFFDIO_REGISTER, &mut register)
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
    use super::*;
    use crate::vm::memory::{self, Backing};

    const MIB: u64 = 1 << 20;

    /// A machine's memory on two servers, both in this process, and beside it what the machine wrote.
    struct Machine {
        pages: [Pages; 2],
        _guests: [GuestMemoryMmap; 2],
        /// The server the processors are on, how much they did there, and what they last left each for.
        at: usize,
        did: u32,
        went_for: [Option<u32>; 2],
        crossings: u32,
        wrote: Vec<u8>,
        random: u64,
    }

    impl Machine {
        fn new(size: u64, home: u64, away: u64, seed: u64) -> Self {
            let guests = [(); 2].map(|()| {
                let made = memory::make(&Backing::Plain, size, 0).unwrap();
                made.guest
            });
            let pages = [
                Pages::new(Who::Home, &guests[0], home, away).unwrap(),
                Pages::new(Who::Away, &guests[1], home, away).unwrap(),
            ];
            Self {
                pages,
                _guests: guests,
                at: 0,
                did: 0,
                went_for: [None; 2],
                crossings: 0,
                wrote: vec![0; size as usize],
                random: seed | 1,
            }
        }

        fn any(&mut self, below: u64) -> u64 {
            self.random ^= self.random << 13;
            self.random ^= self.random >> 7;
            self.random ^= self.random << 17;
            self.random % below
        }

        fn cross(&mut self, page: Option<u32>) {
            let (here, there) = (&self.pages[self.at], &self.pages[1 - self.at]);
            let changes = here.leave();
            let changed = &changes.changed;
            there
                .arrive(
                    &changes.took,
                    &changed.pages,
                    &changed.lines,
                    &changed.contents,
                    &changes.dropped,
                )
                .unwrap();
            here.forget(&changes.dropped);
            here.seal();
            assert!(lock(&here.table).guests[0] <= here.most() as usize);
            if let (Some(page), 0..20) = (self.went_for[1 - self.at], self.did) {
                there.in_vain(page);
            }
            self.went_for[self.at] = page;
            self.at = 1 - self.at;
            self.did = 0;
            self.crossings += 1;
        }

        /// Has `page` here, as the fault of a processor or a device does it.
        fn reach(&mut self, page: u32, processor: bool) {
            loop {
                let (here, there) = (&self.pages[self.at], &self.pages[1 - self.at]);
                match here.choose(page, i32::from(processor), processor) {
                    Choice::Wake => return,
                    Choice::Take => here.take(page, false).unwrap(),
                    Choice::Bring { much, .. }
                        if processor && self.did > 2 && (much || here.full()) =>
                    {
                        self.cross(Some(page));
                    }
                    Choice::Bring { run, new, .. } => {
                        if new {
                            there.take(page, true).unwrap();
                        }
                        let mut contents = Vec::new();
                        there.give(run, &mut contents).unwrap();
                        if new {
                            here.leave_to_other(page);
                        }
                        here.put(run, &contents, processor).unwrap();
                    }
                }
            }
        }

        /// The page as it lies on the server `on`.
        fn lies(&self, on: usize, page: u32) -> &[u8] {
            // SAFETY: a whole page of a mapping that lives as long as the machine, which nothing else touches.
            unsafe { std::slice::from_raw_parts(self.pages[on].plain.page(page), PAGE) }
        }

        fn work(&mut self, page: u32, processor: bool) {
            self.reach(page, processor);
            self.did += 1;
            let at = page as usize * PAGE;
            assert!(
                self.lies(self.at, page) == &self.wrote[at..at + PAGE],
                "the page {page:#x} is not what was written, after {} crossings",
                self.crossings
            );
            if self.any(2) == 0 {
                let here = &self.pages[self.at];
                let sealed = lock(&here.table).at[page as usize] & SEALED != 0;
                if sealed {
                    here.unseal(page);
                }
                let (word, value) = (self.any(512) as usize, self.random.to_le_bytes());
                self.wrote[at + word * 8..at + word * 8 + 8].copy_from_slice(&value);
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
    }

    /// What a server's part of the machine takes of its memory.
    fn held(pages: &Pages) -> u64 {
        use std::os::unix::fs::MetadataExt;
        pages.file.metadata().unwrap().blocks() * 512
    }

    #[test]
    fn a_machine_reads_what_it_wrote_wherever_it_runs() {
        for (seed, home, away) in [(1, 40, 40), (2, 12, 60), (3, 64, 16), (4, 34, 32)] {
            let mut machine = Machine::new(64 * MIB, home * MIB, away * MIB, seed * 7919);
            let total = machine.pages[0].total;
            let mut sweep = 0;
            for _ in 0..400_000 {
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
                            machine.work(from + at * step, true);
                        }
                    }
                    // looks something up,
                    14 => {
                        let page = machine.any(u64::from(total)) as u32;
                        machine.work(page, true);
                    }
                    // and has a device do something, or something comes in for it.
                    _ => {
                        if machine.at == 1 || machine.any(8) == 0 {
                            machine.cross(None);
                        }
                        let page = machine.any(u64::from(total)) as u32;
                        machine.work(page, machine.at == 1);
                    }
                }
            }
            assert!(machine.crossings > 1000, "{} crossings", machine.crossings);
            for page in 0..total {
                let on = {
                    let table = lock(&machine.pages[machine.at].table);
                    match table.owner[(page / PER_CHUNK) as usize] {
                        None => continue,
                        Some(_) if table.at[page as usize] != 0 => machine.at,
                        Some(owner) => owner as usize - 1,
                    }
                };
                let at = page as usize * PAGE;
                assert!(machine.lies(on, page) == &machine.wrote[at..at + PAGE]);
            }
            for (side, room) in [(0, home), (1, away)] {
                let (here, there) = (&machine.pages[side], &machine.pages[1 - side]);
                assert_eq!(here.counts(), there.counts());
                let own = lock(&here.table).held[side + 1];
                assert!(u64::from(own) * 2 <= room);
                let most = u64::from(own * PER_CHUNK + here.counts().3) * PAGE as u64;
                assert!(held(here) <= most, "{} of {most} bytes", held(here));
            }
        }
    }

    #[test]
    fn who_goes_on_in_steps_is_brought_the_more_the_longer() {
        let mut stream = Stream::default();
        let mut asks = |page| {
            let (step, count) = stream.asks(page);
            stream.next = Run {
                first: page,
                count,
                step,
            }
            .after();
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
    fn a_chunk_is_worked_through_when_it_is_asked_for_again_and_again() {
        let mut machine = Machine::new(2048 * MIB, 1024 * MIB, 1024 * MIB, 3);
        let total = machine.pages[0].total;
        lock(&machine.pages[0].table).owner.fill(Some(Who::Away));
        let much = |machine: &Machine, page| match machine.pages[0].choose(page, 7, true) {
            Choice::Bring { much, .. } => much,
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
            page = lock(&machine.pages[0].table).streams[&7].next;
        }
        assert!(much(&machine, 900 * PER_CHUNK) && much(&machine, 77 * PER_CHUNK));
        // until it was in vain to go for one of them.
        machine.pages[0].in_vain(77 * PER_CHUNK);
        assert!(!much(&machine, 900 * PER_CHUNK) && !much(&machine, 78 * PER_CHUNK));
    }

    #[test]
    fn a_page_needed_again_stays_longer_and_one_needed_once_goes() {
        let machine = Machine::new(8 * MIB, 4 * MIB, 4 * MIB, 1);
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

    #[test]
    fn what_is_brought_counts_as_crossings_do_where_there_are_few() {
        let machine = Machine::new(8 * MIB, 4 * MIB, 4 * MIB, 1);
        let mut table = lock(&machine.pages[0].table);
        table.owner.fill(Some(Who::Away));
        let bring = |table: &mut Table, page: u32| {
            let until = table.keep(page, false);
            table.add(
                Both {
                    page,
                    until,
                    still: 0,
                },
                false,
            );
        };
        // Needed again and again, some time ago.
        for _ in 0..4 {
            bring(&mut table, 5);
            table.crossings += 1;
            table.go_back(false, 0);
        }
        bring(&mut table, 5);
        let most = most_kept(KEPT_LEAST_PAGES);
        for page in 6..6 + most {
            bring(&mut table, page);
        }
        // It is still worth more than the first of those that were brought since,
        let gone = table.go_back(false, most);
        assert!(gone.contains(&6) && !gone.contains(&5) && !gone.contains(&(5 + most)));
        // and stays no longer than many times as many as are kept.
        for page in 0..(most << 4) {
            table.keep(1500 + page % 500, false);
        }
        assert!(table.go_back(false, most).contains(&5));
    }

    #[test]
    fn what_is_needed_once_goes_back_and_what_is_needed_again_stays() {
        let machine = Machine::new(8 * MIB, 4 * MIB, 4 * MIB, 1);
        let mut table = lock(&machine.pages[0].table);
        table.crossings = 100;
        assert_eq!(table.keep(5, true), 0);
        table.went[5] = 101;
        table.crossings = 102;
        assert_eq!(table.keep(5, true), 102 + 2 * KEPT);
    }

    #[test]
    fn no_more_go_back_early_than_have_to() {
        let machine = Machine::new(8 * MIB, 4 * MIB, 4 * MIB, 1);
        let mut table = lock(&machine.pages[0].table);
        table.owner[0] = Some(Who::Away);
        table.crossings = 60;
        for (page, until) in [70, 65, 80, 71, 55, 90].into_iter().enumerate() {
            let (page, still) = (page as u32, 0);
            table.add(Both { page, until, still }, false);
        }
        assert_eq!(table.go_back(false, 6), [4]);
        assert!(table.go_back(false, 5).is_empty());
        assert_eq!(table.go_back(false, 4), [1]);
        let mut both = table.go_back(false, 2);
        both.sort_unstable();
        assert_eq!((both, table.guests), (vec![0, 3], [2, 0]));
    }

    #[test]
    fn a_page_written_as_soon_as_it_is_here_goes_along_as_it_was_written() {
        let machine = Machine::new(8 * MIB, 4 * MIB, 4 * MIB, 1);
        let [here, there] = &machine.pages;
        there.take(3, false).unwrap();
        here.leave_to_other(3);
        let mut contents = Vec::new();
        let one = |page| Run {
            first: page,
            count: 1,
            step: 1,
        };
        there.give(one(3), &mut contents).unwrap();
        // One processor waited for the page, and another writes into it before the first is told that it is here.
        here.copy(3, &contents).unwrap();
        // SAFETY: a byte of a page that is here, of a mapping only this thread touches.
        unsafe { *here.plain.page(3) = 7 };
        here.put(one(3), &contents, true).unwrap();
        let changed = here.leave().changed;
        assert_eq!(
            (&changed.pages[..], &changed.lines[..]),
            (&[3][..], &[1][..])
        );
        assert_eq!((changed.contents[0], changed.contents.len()), (7, LINE));
    }

    /// Has `page`, the other server's, on both for good, and the processors cross so often that it is sealed on both.
    fn sealed(machine: &mut Machine, page: u32) {
        machine.reach(page, true);
        lock(&machine.pages[0].table).both[0].until = u64::MAX;
        for _ in 0..2 * (u32::from(STILL) + 1) {
            machine.cross(None);
        }
        for pages in &machine.pages {
            assert_eq!(lock(&pages.table).at[page as usize], 1 | SEALED);
        }
    }

    #[test]
    fn a_write_into_a_sealed_page_is_told_and_goes_along() {
        let mut machine = Machine::new(8 * MIB, 4 * MIB, 4 * MIB, 1);
        machine.pages[1].take(3, true).unwrap();
        machine.pages[0].leave_to_other(3);
        sealed(&mut machine, 3);
        let [here, there] = &machine.pages;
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
        machine.cross(None);
        let [here, there] = &machine.pages;
        assert_eq!((read(here), read(there)), (7, 7));
        assert_eq!(lock(&there.table).at[3], 1 | SEALED);
        assert_eq!(lock(&here.table).at[3], 1);
    }

    #[test]
    fn a_sealed_page_that_goes_back_is_brought_anew_and_can_be_written() {
        let mut machine = Machine::new(8 * MIB, 4 * MIB, 4 * MIB, 1);
        machine.pages[1].take(3, true).unwrap();
        machine.pages[0].leave_to_other(3);
        sealed(&mut machine, 3);
        let gone = lock(&machine.pages[0].table).go_back(true, 0);
        assert_eq!(gone, [3]);
        machine.pages[0].forget(&gone);
        machine.pages[1].arrive(&[], &[], &[], &[], &gone).unwrap();
        assert_eq!(
            (machine.pages[0].counts().3, machine.pages[1].counts().3),
            (0, 0)
        );
        machine.reach(3, true);
        let here = &machine.pages[0];
        assert_eq!(lock(&here.table).at[3], 1);
        // SAFETY: a byte of a page that is here and not sealed, as the machine writes it.
        unsafe { (here.host(3, 1)[0] as *mut u8).write_volatile(9) };
        machine.cross(None);
        // SAFETY: a byte of a page that is there, as the machine reads it.
        let read = unsafe { (machine.pages[1].host(3, 1)[0] as *const u8).read_volatile() };
        assert_eq!(read, 9);
    }

    #[test]
    fn what_the_other_server_says_is_not_taken_on_trust() {
        let machine = Machine::new(8 * MIB, 4 * MIB, 4 * MIB, 1);
        let pages = &machine.pages[0];
        assert!(pages.arrive(&[4], &[], &[], &[], &[]).is_err());
        assert!(pages.arrive(&[], &[3], &[1], &[0; LINE], &[]).is_err());
        assert!(pages.arrive(&[], &[3], &[3], &[0; LINE], &[]).is_err());
        assert!(pages.arrive(&[], &[3], &[], &[], &[]).is_err());
        assert!(pages.arrive(&[], &[3], &[1], &[0; 63], &[]).is_err());
        assert!(
            pages
                .arrive(&[], &[u32::MAX], &[1], &[0; LINE], &[])
                .is_err()
        );
        assert!(pages.arrive(&[], &[], &[], &[], &[u32::MAX]).is_ok());
        pages.take(0, false).unwrap();
        assert!(pages.arrive(&[0], &[], &[], &[], &[]).is_err());
        let mut contents = Vec::new();
        let mut give = |first, count, step| pages.give(Run { first, count, step }, &mut contents);
        assert!(give(1, 4, 1).is_ok());
        assert!(give(4, 2, -4).is_ok());
        assert!(give(4, 3, -4).is_err());
        assert!(give(1, 2, i32::MAX).is_err());
        assert!(give(PER_CHUNK, 1, 1).is_err());
        assert!(give(pages.total - 1, 16, 1).is_err());
        assert!(give(u32::MAX, 16, 1).is_err());
    }
}
