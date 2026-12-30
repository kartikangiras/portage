//! What the lending servers have of the machine, once more, in a file on its home's disk: with it the machine goes on when
//! one of them is lost.
//!
//! The file has each page that belongs to a server which lends, as it was when the machine's processors last left that
//! server or the page last left the home. It is brought up to date before the processors run again, as far as whoever reads
//! it can tell: what is not written yet waits in memory, and is read from there. The file has no name, so it is gone with
//! the vmm, and the host's own memory keeps nothing of it (O_DIRECT), for there is none to spare.

use std::alloc::{Layout, alloc_zeroed, dealloc, handle_alloc_error};
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use anyhow::Context;

use super::lock;
use super::pages::{PAGE, Run};

/// The most pages in one piece.
pub const PIECE: usize = 2048;
/// How much may wait to be written before whoever has more waits itself: so many pieces.
const WAITING: usize = 8;
/// So many pages have memory of their own from the host and give it back to it: the rest comes from what this process has.
const LARGE: usize = 256;
/// How many threads write the pages of one piece that do not lie together.
const HANDS: usize = 8;

/// Whole pages, where a disk can be read into and written from.
pub struct Contents {
    at: NonNull<u8>,
    pages: usize,
}

// SAFETY: it owns its memory, as a Box does.
unsafe impl Send for Contents {}
// SAFETY: as above: whoever has it shared only reads.
unsafe impl Sync for Contents {}

impl Contents {
    fn layout(pages: usize) -> Layout {
        // SAFETY: the alignment is a power of two, and no piece is anywhere near as large as the address space.
        unsafe { Layout::from_size_align_unchecked(pages.max(1) * PAGE, PAGE) }
    }

    pub fn new(pages: usize) -> Self {
        let layout = Self::layout(pages);
        let at = match pages >= LARGE {
            // SAFETY: the layout's size is not zero.
            false => unsafe { alloc_zeroed(layout) },
            // SAFETY: a new private mapping at an address the kernel chooses.
            true => match unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    layout.size(),
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_POPULATE,
                    -1,
                    0,
                )
            } {
                libc::MAP_FAILED => std::ptr::null_mut(),
                at => at.cast(),
            },
        };
        match NonNull::new(at) {
            Some(at) => Self { at, pages },
            None => handle_alloc_error(layout),
        }
    }
}

impl Drop for Contents {
    fn drop(&mut self) {
        let layout = Self::layout(self.pages);
        // SAFETY: it was allocated with this layout, or mapped with its size, and nothing else has it.
        unsafe {
            match self.pages >= LARGE {
                false => dealloc(self.at.as_ptr(), layout),
                true => _ = libc::munmap(self.at.as_ptr().cast(), layout.size()),
            }
        }
    }
}

impl std::ops::Deref for Contents {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: so many bytes were allocated, and all of them written.
        unsafe { std::slice::from_raw_parts(self.at.as_ptr(), self.pages * PAGE) }
    }
}

impl std::ops::DerefMut for Contents {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as above, and nobody else has it.
        unsafe { std::slice::from_raw_parts_mut(self.at.as_ptr(), self.pages * PAGE) }
    }
}

/// Pages of the machine, sorted, and what they are, one after another.
pub struct Piece {
    pub pages: Vec<u32>,
    pub contents: Contents,
}

impl Piece {
    /// The pages `pages` as `lies` has them.
    pub fn of(pages: &[u32], lies: &[io::IoSlice<'_>]) -> Self {
        let mut contents = Contents::new(pages.len());
        let mut left = &mut contents[..];
        for lie in lies {
            let (into, rest) = left.split_at_mut(lie.len());
            into.copy_from_slice(lie);
            left = rest;
        }
        Self {
            pages: pages.to_vec(),
            contents,
        }
    }

    fn page(&self, at: usize) -> &[u8] {
        &self.contents[at * PAGE..][..PAGE]
    }
}

#[derive(Default)]
struct Queue {
    /// What is to be written, oldest first, each by a number of its own.
    pieces: VecDeque<(u64, Arc<Piece>)>,
    numbers: u64,
    /// Where each page lies that is not in the file yet as it is now.
    waits: HashMap<u32, (u64, Arc<Piece>, usize)>,
    /// Why nothing more is written, if so.
    broken: Option<String>,
    ended: bool,
}

struct Shared {
    file: File,
    queue: Mutex<Queue>,
    changed: Condvar,
    /// How many pages were written.
    written: AtomicU64,
}

pub struct Keeper {
    shared: Arc<Shared>,
    writes: Option<JoinHandle<()>>,
}

impl Keeper {
    /// A file in `beside` for a machine of `size` bytes, of which the servers that lend may have `most`.
    pub fn new(beside: &Path, size: u64, most: u64) -> anyhow::Result<Self> {
        let free = left(beside)?.0;
        anyhow::ensure!(
            free >= most,
            "{beside:?} has room for {} MiB, and {} MiB of the machine may lie on other servers",
            free >> 20,
            most >> 20
        );
        let open = |flags: libc::c_int| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_TMPFILE | flags)
                .open(beside)
        };
        // Some file systems keep everything in the host's memory first, asked or not.
        let file = open(libc::O_DIRECT).or_else(|_| open(0));
        let file = file.with_context(|| format!("cannot make a file in {beside:?}"))?;
        file.set_len(size)?;
        Self::on(file)
    }

    fn on(file: File) -> anyhow::Result<Self> {
        let shared = Arc::new(Shared {
            file,
            queue: Mutex::default(),
            changed: Condvar::new(),
            written: AtomicU64::new(0),
        });
        let writes = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("portage-keep".into())
                .spawn(move || shared.writes())?
        };
        Ok(Self {
            shared,
            writes: Some(writes),
        })
    }

    /// Has the file have `pieces` from now on, in place of what it had of their pages. Waits while too much waits to be
    /// written: the machine is no quicker than its home's disk for long.
    pub fn keep(&self, pieces: Vec<Piece>) {
        let mut queue = lock(&self.shared.queue);
        for piece in pieces {
            if queue.broken.is_some() || piece.pages.is_empty() {
                continue;
            }
            queue.numbers += 1;
            let (number, piece) = (queue.numbers, Arc::new(piece));
            for (at, page) in piece.pages.iter().enumerate() {
                queue.waits.insert(*page, (number, piece.clone(), at));
            }
            queue.pieces.push_back((number, piece));
        }
        self.shared.changed.notify_all();
        let waits = |queue: &mut Queue| queue.pieces.len() > WAITING && queue.broken.is_none();
        drop(self.shared.changed.wait_while(queue, waits));
    }

    /// Waits until little waits to be written, so that whoever has some more does not wait with it.
    pub fn catches_up(&self) {
        let queue = lock(&self.shared.queue);
        let waits = |queue: &mut Queue| queue.pieces.len() > WAITING / 2 && queue.broken.is_none();
        drop(self.shared.changed.wait_while(queue, waits));
    }

    /// How often something was kept so far: what was read before that is as good as it was.
    pub fn kept(&self) -> u64 {
        lock(&self.shared.queue).numbers
    }

    /// The pages of `run`, one after another.
    pub fn read(&self, run: Run) -> anyhow::Result<Contents> {
        self.read_all(&run.pages().collect::<Vec<_>>())
    }

    /// The pages `pages`, one after another.
    pub fn read_all(&self, pages: &[u32]) -> anyhow::Result<Contents> {
        let mut contents = Contents::new(pages.len());
        let mut missing = Vec::new();
        {
            let queue = lock(&self.shared.queue);
            if let Some(error) = &queue.broken {
                anyhow::bail!("what the disk had of the machine is lost: {error}");
            }
            for (into, &page) in pages.iter().enumerate() {
                match queue.waits.get(&page) {
                    Some((_, piece, at)) => {
                        contents[into * PAGE..][..PAGE].copy_from_slice(piece.page(*at));
                    }
                    None => missing.push((into, page)),
                }
            }
        }
        // What waited just now and is written meanwhile was copied already: the rest is in the file for good.
        for run in missing.chunk_by(|one, next| next.0 == one.0 + 1 && next.1 == one.1 + 1) {
            let (into, page) = run[0];
            let part = &mut contents[into * PAGE..][..run.len() * PAGE];
            let read = self.shared.file.read_exact_at(part, offset(page));
            read.context("the disk does not say what it has of the machine")?;
        }
        Ok(contents)
    }

    /// Why the file does not have the machine any more, if so.
    pub fn broken(&self) -> Option<String> {
        lock(&self.shared.queue).broken.clone()
    }

    /// How many pages were written so far.
    pub fn written(&self) -> u64 {
        self.shared.written.load(Ordering::Relaxed)
    }

    /// How many bytes of the disk the file takes.
    pub fn takes(&self) -> u64 {
        self.shared
            .file
            .metadata()
            .map_or(0, |of| of.blocks() * 512)
    }
}

impl Drop for Keeper {
    fn drop(&mut self) {
        lock(&self.shared.queue).ended = true;
        self.shared.changed.notify_all();
        if let Some(writes) = self.writes.take() {
            let _ = writes.join();
        }
    }
}

impl Shared {
    fn writes(&self) {
        loop {
            let (number, piece) = {
                let queue = lock(&self.queue);
                let waits = |queue: &mut Queue| queue.pieces.is_empty() && !queue.ended;
                let queue = self.changed.wait_while(queue, waits);
                let queue = queue.unwrap_or_else(std::sync::PoisonError::into_inner);
                match queue.pieces.front() {
                    Some((number, piece)) if !queue.ended => (*number, piece.clone()),
                    _ => return,
                }
            };
            let written = self.write(number, &piece);
            let mut queue = lock(&self.queue);
            match written {
                Ok(pages) => {
                    self.written.fetch_add(pages, Ordering::Relaxed);
                    for page in &piece.pages {
                        if queue.waits.get(page).is_some_and(|(of, ..)| *of == number) {
                            queue.waits.remove(page);
                        }
                    }
                    queue.pieces.pop_front();
                }
                Err(error) => {
                    tracing::error!(%error, "the disk takes no more of a machine that lives on several servers: it ends if one of them is lost");
                    queue.broken = Some(error.to_string());
                    queue.pieces.clear();
                    queue.waits.clear();
                }
            }
            self.changed.notify_all();
        }
    }

    /// Writes the pages of `piece` that none after it has; answers how many.
    fn write(&self, number: u64, piece: &Piece) -> io::Result<u64> {
        let last = {
            let queue = lock(&self.queue);
            let last = |page: &u32| queue.waits.get(page).is_some_and(|(of, ..)| *of == number);
            piece.pages.iter().map(last).collect::<Vec<_>>()
        };
        let at: Vec<usize> = (0..last.len()).filter(|at| last[*at]).collect();
        let runs = at
            .chunk_by(|one, next| *next == one + 1 && piece.pages[*next] == piece.pages[*one] + 1);
        let runs: Vec<_> = runs.map(|run| (run[0], run.len())).collect();
        let write = |part: &[(usize, usize)]| -> io::Result<()> {
            for &(at, count) in part {
                let contents = &piece.contents[at * PAGE..][..count * PAGE];
                self.file.write_all_at(contents, offset(piece.pages[at]))?;
            }
            Ok(())
        };
        let (first, rest) = runs.split_at(runs.len().div_ceil(HANDS));
        std::thread::scope(|scope| {
            let hands = rest.chunks(first.len().max(1)).map(|part| {
                let name = String::from("portage-keep");
                let write = &write;
                let hand = std::thread::Builder::new().name(name);
                (part, hand.spawn_scoped(scope, move || write(part)))
            });
            let hands: Vec<_> = hands.collect();
            write(first)?;
            for (part, hand) in hands {
                match hand.map(std::thread::ScopedJoinHandle::join) {
                    Ok(Ok(written)) => written?,
                    Ok(Err(panic)) => std::panic::resume_unwind(panic),
                    // This server gives no thread more: it is written here.
                    Err(_) => write(part)?,
                }
            }
            Ok::<_, io::Error>(())
        })?;
        Ok(at.len() as u64)
    }
}

fn offset(page: u32) -> u64 {
    u64::from(page) * PAGE as u64
}

/// Refuses a machine of which `most` bytes may lie on other servers, and so in `beside` too, when a worker's disk then
/// has less left than the worker keeps free of it: the storage server holds back what machines write until it has more.
pub fn room(beside: &Path, most: u64) -> anyhow::Result<()> {
    let (free, total) = left(beside)?;
    let spare = virtax_program::kept_free::kept_free(total);
    anyhow::ensure!(
        most.saturating_add(spare) <= free,
        "other servers may hold {} MiB of the machine, which {beside:?} needs as well, so that one of them can be lost: \
         it has {} MiB left, and the worker keeps {} MiB of its disk free",
        most >> 20,
        free >> 20,
        spare >> 20
    );
    Ok(())
}

/// How many bytes the file system of `at` has left, and how many in all.
fn left(at: &Path) -> anyhow::Result<(u64, u64)> {
    let there = File::open(at).with_context(|| format!("cannot keep anything in {at:?}"))?;
    // SAFETY: a zeroed statvfs is valid, and the call writes no more than one.
    let mut left: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: the descriptor is open and the structure outlives the call.
    if unsafe { libc::fstatvfs(there.as_raw_fd(), &raw mut left) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok((left.f_bavail * left.f_frsize, left.f_blocks * left.f_frsize))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(first: u32, count: u32) -> Run {
        Run::new(first, count, 1)
    }

    /// Pages that are all `byte`.
    fn piece(pages: &[u32], byte: u8) -> Piece {
        let mut contents = Contents::new(pages.len());
        contents.fill(byte);
        Piece {
            pages: pages.to_vec(),
            contents,
        }
    }

    fn settled(keeper: &Keeper) {
        let queue = lock(&keeper.shared.queue);
        let waits = |queue: &mut Queue| !queue.pieces.is_empty();
        drop(keeper.shared.changed.wait_while(queue, waits));
    }

    #[test]
    fn what_was_kept_last_is_read_whether_it_is_written_yet_or_not() {
        let beside = tempfile::tempdir().unwrap();
        let keeper = Keeper::new(beside.path(), 64 << 20, 1 << 20).unwrap();
        let mut random = 7u64;
        let mut any = |below: u64| {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            random % below
        };
        let mut kept = HashMap::new();
        for round in 0..400 {
            let mut pages: Vec<u32> = (0..1 + any(300)).map(|_| any(2000) as u32).collect();
            if any(3) == 0 {
                pages = (any(1000) as u32..).take(700).collect();
            }
            pages.sort_unstable();
            pages.dedup();
            let byte = 1 + any(255) as u8;
            kept.extend(pages.iter().map(|page| (*page, byte)));
            keeper.keep(vec![piece(&pages, byte)]);
            if round % 50 == 0 {
                settled(&keeper);
            }
            for _ in 0..20 {
                let asked = run(any(1950) as u32, 1 + any(50) as u32);
                let read = keeper.read(asked).unwrap();
                for (page, contents) in asked.pages().zip(read.as_chunks::<PAGE>().0) {
                    // What nobody kept is empty.
                    let byte = kept.get(&page).copied().unwrap_or(0);
                    assert!(contents.iter().all(|one| *one == byte), "{page}");
                }
            }
        }
        settled(&keeper);
        assert!(lock(&keeper.shared.queue).waits.is_empty());
        assert!(keeper.written() > 0 && keeper.takes() <= (2000 + 64) * PAGE as u64);
        // It has no name.
        assert_eq!(std::fs::read_dir(beside.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_disk_without_the_room_is_refused_and_one_that_fails_says_so() {
        let beside = tempfile::tempdir().unwrap();
        let refused = Keeper::new(beside.path(), 1 << 20, u64::MAX).err().unwrap();
        assert!(refused.to_string().contains("has room for"), "{refused}");
        let (free, _) = left(beside.path()).unwrap();
        // It is there, but the worker keeps some of it free.
        let refused = room(beside.path(), free.saturating_sub(1 << 30)).unwrap_err();
        assert!(refused.to_string().contains("keeps"), "{refused}");
        assert!(Keeper::new(Path::new("/proc/self"), 1 << 20, 0).is_err());
        let path = beside.path().join("read-only");
        std::fs::write(&path, vec![0; 1 << 20]).unwrap();
        let keeper = Keeper::on(File::open(path).unwrap()).unwrap();
        assert!(keeper.read(run(0, 4)).is_ok());
        keeper.keep(vec![piece(&[1], 1)]);
        settled(&keeper);
        assert!(keeper.broken().is_some());
        assert!(keeper.read(run(0, 4)).is_err());
        // Nobody waits for it from now on.
        keeper.keep((0..100).map(|page| piece(&[page], 1)).collect());
    }
}
