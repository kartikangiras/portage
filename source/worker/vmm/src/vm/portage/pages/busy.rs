//! What the machine uses is kept at its home, and what it does not use is had by the servers that lend.
//!
//! A page of another place's that a processor needed here again and again becomes the home's own, and a page of the home's
//! that nothing used for much longer than that goes to that place in exchange: neither has more or less than before. So it
//! does not matter where the machine touched its memory first. What it uses comes home, page by page, while it runs. What it
//! needed once stays that place's, and goes back when there are too many of these, while the machine runs, too.
//!
//! It is the same the other way round. A page of the home's that a server that lends asks for again, although it had it
//! before, becomes that server's own as long as it has room, and is brought there no more.
//!
//! What nothing used for long is found by going round. Chunk by chunk, this process's own tables of the machine's memory are
//! emptied, and looked at again later. The memory stays where it is, and the host fills the tables in again as the machine
//! reaches for it, without telling anybody: what is not in them by then was not used since. Filling in a page takes a
//! microsecond or two, but near a hundred where the host is a machine itself. So only a part of the tables is empty at a time.

use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};

use super::*;
use crate::vm::portage::keeper::Piece;

/// How many pages change places at once, and how many go back at once.
pub const AT_ONCE: usize = 64;
pub const BACK_AT_ONCE: usize = 512;
/// How long nothing may have used a page before it may go, at least.
const REST: Duration = Duration::from_secs(2);
/// Of how many chunks one waits with empty tables until it is looked at again.
const PART: u32 = 16;
/// How many chunks are looked at at most for one exchange: more is done the next time.
const LOOKS: usize = 32;
/// What is noted of when a page of the home's was asked for says with this that it had been before.
pub(super) const AGAIN: u32 = 1 << 31;
/// Who goes through memory began so many pages before at most, and so many milliseconds ago, when that shows.
const BEFORE: u32 = MOST;
const JUST_NOW: u32 = 1000;
/// What a page's word in the host's tables says of it: that it is there.
const THERE: u64 = 1 << 63;

/// Goes round the home's own memory.
pub struct Hand {
    /// The tables of this process, as the host shows them: a word for each page.
    tables: File,
    /// The chunks whose tables were emptied and that are not looked at again yet, and when that was, the first one first.
    emptied: VecDeque<(u32, Instant)>,
    /// How many of them there are to be, and the chunk that comes next.
    ahead: usize,
    chunk: u32,
    /// What was found and has not gone yet, and since when nothing used it.
    found: Vec<u32>,
    since: Instant,
}

impl Hand {
    pub fn new(pages: &Pages) -> io::Result<Self> {
        Ok(Self {
            tables: File::open("/proc/self/pagemap")?,
            emptied: VecDeque::new(),
            ahead: pages.total.div_ceil(PER_CHUNK).div_ceil(PART) as usize,
            chunk: 0,
            found: Vec::new(),
            since: Instant::now(),
        })
    }

    /// Whether a page that was needed `ago` too had better be at home than what would go for it: nothing used that for
    /// much longer. As long as that is not known, whatever is needed has it looked for.
    pub fn better(&self, ago: Duration) -> bool {
        let since = match self.found.is_empty() {
            true if self.emptied.len() < self.ahead => None,
            true => self.emptied.front().map(|(_, at)| *at),
            false => Some(self.since),
        };
        since.is_none_or(|since| ago * 2 < since.elapsed())
    }

    /// Pages of the home's own that nothing used for long, at most `most` of them and as many as are found soon, sorted.
    pub fn finds(&mut self, pages: &Pages, most: usize) -> io::Result<Vec<u32>> {
        let mut unused = Vec::new();
        for _ in 0..LOOKS {
            let next = self.found.len().min(most - unused.len());
            let next = self.found.drain(..next).collect::<Vec<_>>();
            // One that was used since it was found stays.
            unused.extend(self.unused(pages, &next)?);
            if unused.len() == most {
                break;
            }
            if self.found.is_empty() && !self.goes_on(pages)? {
                break;
            }
        }
        unused.sort_unstable();
        Ok(unused)
    }

    /// Looks at the chunk whose tables were emptied first, and empties those of another; that alone as long as few are empty.
    /// False when it is too early for that.
    fn goes_on(&mut self, pages: &Pages) -> io::Result<bool> {
        if self.emptied.len() < self.ahead && self.empties(pages)? {
            return Ok(true);
        }
        let Some((chunk, at)) = self.emptied.front().copied() else {
            return Ok(false);
        };
        if at.elapsed() < REST {
            return Ok(false);
        }
        self.emptied.pop_front();
        (self.found, self.since) = (self.unused(pages, &pages.own(chunk))?, at);
        self.empties(pages)?;
        Ok(true)
    }

    /// Empties the tables of the next chunk that the home has something of. False when it is the first of those again.
    fn empties(&mut self, pages: &Pages) -> io::Result<bool> {
        let chunks = pages.total.div_ceil(PER_CHUNK);
        let first = self.emptied.front().map(|(chunk, _)| *chunk);
        for _ in 0..chunks {
            let chunk = self.chunk;
            if first == Some(chunk) {
                break;
            }
            self.chunk = (chunk + 1) % chunks;
            if !pages.own(chunk).is_empty() {
                pages.empties(chunk)?;
                self.emptied.push_back((chunk, Instant::now()));
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Those of `of` that are not in this process's tables: nothing used them since these were emptied. Those that have
    /// no memory either, for nothing was ever written into them, are not among them: they take none.
    fn unused(&self, pages: &Pages, of: &[u32]) -> io::Result<Vec<u32>> {
        let mut unused = Vec::new();
        for run in of.chunk_by(|page, next| *next == page + 1 && next % PER_CHUNK != 0) {
            let [at, size] = pages.host(run[0], run.len() as u32);
            let count = size as usize / PAGE;
            let mut words = vec![0; count * 8];
            self.tables
                .read_exact_at(&mut words, at / PAGE as u64 * 8)?;
            let mut held = vec![0u8; count];
            // SAFETY: the pages lie inside the mapping, and the vector has a byte for each.
            let done = unsafe {
                libc::mincore(
                    pages.plain.page(run[0]).cast(),
                    size as usize,
                    held.as_mut_ptr(),
                )
            };
            if done != 0 {
                return Err(io::Error::last_os_error());
            }
            let words = words.as_chunks::<8>().0.iter();
            let words = words.map(|word| u64::from_ne_bytes(*word));
            for ((page, word), held) in run.iter().zip(words).zip(held) {
                if word & THERE == 0 && held & 1 != 0 {
                    unused.push(*page);
                }
            }
        }
        Ok(unused)
    }
}

impl Pages {
    /// Whether pages can change places here while the machine runs: the host has to tell of writes for that.
    pub fn exchanges(&self) -> bool {
        self.seals
    }

    /// The pages of `chunk` that are this server's, and are nowhere else.
    fn own(&self, chunk: u32) -> Vec<u32> {
        let table = lock(&self.table);
        let first = chunk * PER_CHUNK;
        let pages = first..(first + PER_CHUNK).min(self.total);
        pages.filter(|page| table.alone(*page)).collect()
    }

    /// Empties this process's tables of `chunk`: the memory stays, and the host fills them in again for whatever is used.
    /// From here on it is told what is missing there, and what is written into if that is asked for.
    fn empties(&self, chunk: u32) -> io::Result<()> {
        self.watches(&mut lock(&self.table), chunk, MISSING | WRITES)?;
        self.unmaps(chunk * PER_CHUNK, PER_CHUNK)
    }

    fn unmaps(&self, first: u32, count: u32) -> io::Result<()> {
        let [at, size] = self.host(first, count);
        // SAFETY: the pages lie inside a mapping of a file: they are read from there again.
        match unsafe { libc::madvise(at as *mut _, size as usize, libc::MADV_DONTNEED) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    /// The pages of `run` are needed here now: how long ago the first of them was, too, if ever.
    pub fn needed(&self, run: Run) -> Option<Duration> {
        let mut table = lock(&self.table);
        let now = self.milliseconds();
        let mut ago = None;
        for page in run.pages() {
            let was = std::mem::replace(&mut table.needed[page as usize], now);
            if page == run.first && was != 0 {
                let ago_ms = now.wrapping_sub(was) & !AGAIN;
                ago = Some(Duration::from_millis(ago_ms.into()));
            }
        }
        ago
    }

    /// How long the machine is here, from one on, for none is never.
    pub(super) fn milliseconds(&self) -> u32 {
        self.began.elapsed().as_millis() as u32 & !AGAIN | 1
    }

    /// A server that lends asked for the pages of `run`: those of the home's own that it had asked for before are noted.
    pub fn asked_there(&self, run: Run) {
        let mut table = lock(&self.table);
        let now = self.milliseconds();
        for page in run.pages() {
            if table.owner.get(page as usize) == Some(&self.me) {
                let was = &mut table.needed[page as usize];
                *was = if *was == 0 { now } else { now | AGAIN };
            }
        }
    }

    /// Something goes through memory in a row and was brought `run` for that, and what was needed just before it, little by
    /// little, was for the same: none of that counts. For who goes through memory it is best where all the rest of it is.
    pub fn gone_through(&self, run: Run) {
        let mut table = lock(&self.table);
        let now = self.milliseconds();
        let first = run.first.saturating_sub(BEFORE) as usize;
        let end = (run.first + run.length()).min(self.total) as usize;
        for was in &mut table.needed[first..end] {
            if now.wrapping_sub(*was) & !AGAIN < JUST_NOW {
                *was = 0;
            }
        }
    }

    /// Those of `pages`, which a server that lends has here no longer, that it had better have for good: the home's own
    /// that nobody else has, and that it had asked for again and again.
    pub fn wished(&self, pages: &[u32]) -> Vec<u32> {
        let table = lock(&self.table);
        let wished = |page: &u32| table.needed[*page as usize] & AGAIN != 0 && table.alone(*page);
        pages.iter().copied().filter(wished).collect()
    }

    /// How many more pages the server `place` has room for as its own.
    pub fn spare(&self, place: Place) -> usize {
        let table = lock(&self.table);
        let place = usize::from(place);
        table.room[place].saturating_sub(table.held[place]) as usize
    }

    /// Has `pages`, which nothing used for long, stay as they are from here on: whoever writes into one waits until
    /// [`Pages::go`] or [`Pages::stay`]. What they are, but for those that are not this server's alone any more.
    pub fn shut(&self, pages: &[u32]) -> io::Result<Piece> {
        let Some(fd) = self.faults() else {
            return Ok(Piece::of(&[], &[]));
        };
        let pages: Vec<u32> = {
            let mut table = lock(&self.table);
            let pages = pages.iter().copied().filter(|page| table.alone(*page));
            let pages: Vec<u32> = pages.collect();
            for page in &pages {
                self.watches(&mut table, page / PER_CHUNK, MISSING | WRITES)?;
            }
            table.going.extend(&pages);
            pages
        };
        for run in pages.chunk_by(|page, next| *next == page + 1) {
            let [at, size] = self.host(run[0], run.len() as u32);
            if let Err(error) = order(&fd, UFFDIO_WRITEPROTECT, &mut [at, size, SEAL]) {
                self.stay(&pages);
                return Err(error);
            }
        }
        Ok(Piece::of(&pages, &self.pieces(&pages)))
    }

    /// `pages`, which are shut, are the place `to`'s from now on, which has them, and here no longer.
    pub fn go(&self, to: Place, pages: &[u32]) {
        if let Some(first) = pages.iter().min() {
            self.notes("go", *first, pages.len());
        }
        {
            let mut table = lock(&self.table);
            for page in pages {
                table.gives(*page, to);
                table.needed[*page as usize] = 0;
            }
        }
        self.forget(pages);
        self.stay(pages);
    }

    /// Whoever waits to write into one of `pages`, which are shut, goes on.
    pub fn stay(&self, pages: &[u32]) {
        {
            let mut table = lock(&self.table);
            for page in pages {
                table.going.remove(page);
            }
        }
        for run in pages.chunk_by(|page, next| *next == page + 1) {
            self.unseals(run[0], run.len() as u32);
        }
    }

    /// Those of `pages` that are the place `of`'s, are here too, and are at no third place, each once.
    pub fn guests(&self, of: Place, pages: &[u32]) -> Vec<u32> {
        let table = lock(&self.table);
        let Some(share) = table.share(of) else {
            return Vec::new();
        };
        let guest = |page: &u32| {
            let mut others = table.shares.iter().enumerate();
            table.owner.get(*page as usize) == Some(&of)
                && table.shares[share].has(*page)
                && !others.any(|(at, other)| at != share && other.has(*page))
        };
        let mut guests: Vec<u32> = pages.iter().copied().filter(guest).collect();
        guests.sort_unstable();
        guests.dedup();
        guests
    }

    /// Those of the guests from the place `of` that are the first to go back, when more are here than are kept: at most
    /// `most` of them, sorted.
    pub fn leaving(&self, of: Place, most: usize) -> Vec<u32> {
        let table = lock(&self.table);
        let Some(at) = table.share(of) else {
            return Vec::new();
        };
        let share = &table.shares[at];
        let over = share.going().saturating_sub(self.most() as usize);
        let over = over.min(most);
        let goes = |page: u32| {
            let mut others = table.shares.iter().enumerate();
            table.owner[page as usize] == of
                && !table.going.contains(&page)
                && !others.any(|(other, share)| other != at && share.has(page))
        };
        let guests = share.both.iter().filter(|both| goes(both.page));
        let mut order: Vec<(u64, u32)> = guests.map(|both| (both.until, both.page)).collect();
        if 0 < over && over < order.len() {
            order.select_nth_unstable(over - 1);
        }
        order.truncate(over);
        let mut pages: Vec<u32> = order.into_iter().map(|(_, page)| page).collect();
        pages.sort_unstable();
        pages
    }

    /// Has the guests `pages` stay as they are from here on, as [`Pages::shut`] does, and takes them out of this process's
    /// tables. The processors stand still meanwhile: each of them would have to be told of each page otherwise.
    pub fn shut_guests(&self, pages: &[u32]) -> io::Result<()> {
        let Some(fd) = self.faults() else {
            return Ok(());
        };
        {
            let mut table = lock(&self.table);
            for page in pages {
                self.watches(&mut table, page / PER_CHUNK, MISSING | WRITES)?;
            }
            table.going.extend(pages);
        }
        for run in pages.chunk_by(|page, next| *next == page + 1) {
            let (first, count) = (run[0], run.len() as u32);
            let [at, size] = self.host(first, count);
            let sealed = order(&fd, UFFDIO_WRITEPROTECT, &mut [at, size, SEAL]);
            if let Err(error) = sealed.and_then(|()| self.unmaps(first, count)) {
                self.stay(pages);
                return Err(error);
            }
        }
        Ok(())
    }

    /// Of `pages`, guests from `of` that are shut: those that are otherwise here than there, those that are not, and those
    /// that the home's disk does not have as they are.
    pub fn changed_guests(&self, of: Place, pages: &[u32]) -> [Vec<u32>; 3] {
        let mut table = lock(&self.table);
        let table = &mut *table;
        let Some(share) = table.share(of) else {
            return Default::default();
        };
        let was = |page: u32| table.shares[share].was(page);
        let differs = |page: &&u32| {
            // SAFETY: whole pages, of the machine's memory and of what is kept of it, which nothing writes into now.
            was(**page).is_some_and(|was| unsafe {
                *self.plain.page(**page).cast::<[u8; PAGE]>() != *was.cast::<[u8; PAGE]>()
            })
        };
        let (changed, same): (Vec<u32>, Vec<u32>) = pages.iter().partition(differs);
        for page in &changed {
            table.stale[*page as usize] = true;
        }
        let unkept = pages.iter().copied();
        let unkept = unkept.filter(|page| std::mem::take(&mut table.stale[*page as usize]));
        let unkept = unkept.collect();
        [changed, same, unkept]
    }

    /// The guests `pages`, from `of` and shut, are here no longer.
    pub fn went_back(&self, of: Place, pages: &[u32]) {
        {
            let mut table = lock(&self.table);
            let time = table.time() as u32;
            if let Some(share) = table.share(of) {
                for page in pages {
                    table.remove(share, *page);
                    table.went[*page as usize] = time;
                }
            }
        }
        self.forget(pages);
        self.stay(pages);
    }

    /// Pages of this server's own that were at `home` too are not any more: those that `changed` there, as they are now,
    /// and those that are the `same`.
    pub fn back(&self, home: Place, changed: &Piece, same: &[u32]) -> anyhow::Result<()> {
        let mut table = lock(&self.table);
        let table = &mut *table;
        let share = table.share(home).context("a stranger gives pages back")?;
        for &page in changed.pages.iter().chain(same) {
            anyhow::ensure!(
                table.owner.get(page as usize) == Some(&self.me) && table.shares[share].has(page),
                "the page {page:#x} came back, and was not away"
            );
            table.remove(share, page);
        }
        for (page, contents) in changed
            .pages
            .iter()
            .zip(changed.contents.as_chunks::<PAGE>().0)
        {
            // SAFETY: a whole page of the machine's memory, which no processor touches while they are at home.
            unsafe {
                std::ptr::copy_nonoverlapping(contents.as_ptr(), self.plain.page(*page), PAGE);
            }
        }
        Ok(())
    }

    /// `pages`, guests here of the place `of`, are this server's own from now on.
    pub fn adopt(&self, of: Place, pages: &[u32]) {
        if let Some(first) = pages.iter().min() {
            self.notes("adopt", *first, pages.len());
        }
        let mut sealed = Vec::new();
        {
            let mut table = lock(&self.table);
            let table = &mut *table;
            let Some(share) = table.share(of) else {
                return;
            };
            for &page in pages {
                if table.shares[share].seals(page) {
                    sealed.push(page);
                }
                table.remove(share, page);
                table.gives(page, self.me);
                table.needed[page as usize] = 0;
                table.stale[page as usize] = false;
            }
        }
        for page in sealed {
            self.unseals(page, 1);
        }
    }

    /// `pages`, this server's until now, are the machine's home's own again.
    pub fn returned(&self, home: Place, pages: &[u32]) -> anyhow::Result<()> {
        if let Some(first) = pages.iter().min() {
            self.notes("returned", *first, pages.len());
        }
        {
            let mut table = lock(&self.table);
            let table = &mut *table;
            let share = table.share(home).context("a stranger takes pages")?;
            for &page in pages {
                let whose = table.owner.get(page as usize);
                anyhow::ensure!(
                    whose == Some(&self.me),
                    "the page {page:#x} was taken, and is not this server's"
                );
                // The host would make another page in its place, and tell nobody.
                self.watches(table, page / PER_CHUNK, MISSING)?;
                table.remove(share, page);
                table.gives(page, home);
            }
        }
        self.forget(pages);
        Ok(())
    }

    fn unseals(&self, first: u32, count: u32) {
        if let Some(fd) = self.faults() {
            let [at, size] = self.host(first, count);
            let _ = order(&fd, UFFDIO_WRITEPROTECT, &mut [at, size, UNSEAL]);
        }
    }
}

impl Table {
    /// Whether `page` is this server's, and nowhere else.
    fn alone(&self, page: u32) -> bool {
        self.owner.get(page as usize) == Some(&self.me)
            && !self.shares.iter().any(|share| share.has(page))
            && !self.going.contains(&page)
    }

    fn gives(&mut self, page: u32, to: Place) {
        let from = std::mem::replace(&mut self.owner[page as usize], to);
        let held = &mut self.held[usize::from(from)];
        *held = held.saturating_sub(1);
        self.held[usize::from(to)] += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::memory::{self, Backing};

    /// Four chunks of a machine's memory at its home, each page with its number in it, and where they lie as the machine
    /// reaches them.
    fn home() -> (Pages, GuestMemoryMmap, usize) {
        let size = 4 * CHUNK as u64;
        let made = memory::make(&Backing::Plain, size, 0).unwrap();
        let pages = Pages::new(HOME, &made.guest, size, &[(LENDS, size)], 1).unwrap();
        let at = pages.stretches[0].host;
        for page in 0..pages.total {
            pages.take(page, HOME).unwrap();
            write(at, page, page);
        }
        (pages, made.guest, at)
    }

    fn write(at: usize, page: u32, word: u32) {
        // SAFETY: a page of the machine's memory, which lives as long as the test, and only this thread writes into it.
        unsafe { ((at + page as usize * PAGE) as *mut u32).write_volatile(word) };
    }

    fn read(at: usize, page: u32) -> u32 {
        // SAFETY: as above.
        unsafe { ((at + page as usize * PAGE) as *const u32).read_volatile() }
    }

    #[test]
    fn what_nothing_used_for_long_is_found_and_what_is_used_stays() {
        let (pages, _guest, at) = home();
        let mut hand = Hand::new(&pages).unwrap();
        // Nothing is known yet, and it is not long until something is.
        assert!(hand.better(Duration::from_secs(1000)));
        assert!(hand.finds(&pages, 10).unwrap().is_empty());
        assert!(hand.finds(&pages, 10).unwrap().is_empty());
        let used = |page: &u32| page.is_multiple_of(7) || *page > 3 * PER_CHUNK;
        let uses = |hand: &mut Hand| {
            for page in (0..pages.total).filter(used) {
                assert_eq!(read(at, page), page);
            }
            let [(_, emptied)] = hand.emptied.make_contiguous() else {
                panic!("one chunk of these few is enough at a time");
            };
            *emptied = emptied.checked_sub(REST).unwrap();
        };
        // Every page is what it was, and that it was read counts.
        uses(&mut hand);
        let some = hand.finds(&pages, 10).unwrap();
        assert_eq!(some, [1, 2, 3, 4, 5, 6, 8, 9, 10, 11]);
        assert!(hand.better(REST * 2 / 5) && !hand.better(REST * 4 / 5));
        let needed = |first| pages.needed(Run::new(first, 3, 1));
        assert_eq!(needed(9), None);
        assert!(needed(11).is_some_and(|ago| ago < REST));
        assert_eq!(needed(14), None);
        // One that is used after it was found stays, too.
        write(at, 12, 12);
        let unused = |chunk: u32| {
            let pages = (chunk * PER_CHUNK..(chunk + 1) * PER_CHUNK).filter(|page| !used(page));
            pages.collect::<Vec<_>>()
        };
        assert_eq!(hand.finds(&pages, 2000).unwrap(), unused(0)[11..]);
        // It goes on where nothing was looked at yet, and then from the beginning.
        for chunk in [1, 2, 3, 0] {
            assert!(hand.finds(&pages, 2000).unwrap().is_empty());
            uses(&mut hand);
            assert_eq!(hand.finds(&pages, 2000).unwrap(), unused(chunk));
        }
        for page in 0..pages.total {
            assert_eq!(read(at, page), page);
        }
    }

    #[test]
    fn what_a_server_that_lends_asks_for_again_is_better_its_own() {
        let (pages, _guest, _) = home();
        let _faults = pages.faults().unwrap();
        let asks = |first, count| pages.asked_there(Run::new(first, count, 1));
        asks(5, 3);
        assert!(pages.wished(&[5, 6, 7, 8]).is_empty());
        asks(6, 4);
        assert_eq!(pages.wished(&[9, 8, 7, 6, 5]), [7, 6]);
        // Not as long as it has it anyway.
        pages
            .give(LENDS, Run::new(6, 1, 1), &mut Vec::new())
            .unwrap();
        assert_eq!(pages.wished(&[6, 7]), [7]);
        // Once it went there, and once it came back, everything begins anew.
        pages.go(LENDS, &pages.shut(&[7]).unwrap().pages);
        asks(7, 2);
        assert!(pages.wished(&[7]).is_empty());
        let run = Run::new(7, 1, 1);
        pages.asked(LENDS, run, false);
        assert_eq!(pages.needed(run), None);
        pages.put(LENDS, run, &[7; PAGE], true).unwrap();
        pages.adopt(LENDS, &[7]);
        assert_eq!(pages.whose(7), HOME);
        asks(7, 1);
        assert!(pages.wished(&[7]).is_empty());
        asks(7, 1);
        assert_eq!(pages.wished(&[7]), [7]);
    }

    #[test]
    fn who_writes_into_a_page_that_is_about_to_go_waits_until_it_went_or_stays() {
        let (pages, _guest, at) = home();
        let faults = pages.faults().unwrap();
        let piece = pages.shut(&[5, 6, 900]).unwrap();
        assert_eq!(piece.pages, [5, 6, 900]);
        assert_eq!(piece.contents[2 * PAGE..][..4], 900u32.to_le_bytes());
        // It is still read,
        assert_eq!((read(at, 5), read(at, 6), read(at, 900)), (5, 6, 900));
        let writes = std::thread::spawn(move || write(at, 6, 66));
        let mut waiting = Vec::new();
        while waiting.is_empty() {
            pages.waiting(&faults, &mut waiting);
        }
        assert!(waiting[0].sealed && waiting[0].page == 6);
        pages.unseal(6);
        std::thread::sleep(Duration::from_millis(50));
        assert!(!writes.is_finished());
        pages.stay(&piece.pages);
        writes.join().unwrap();
        assert_eq!(read(at, 6), 66);
        // One that went has to be brought: whoever writes into it now waits for that.
        let gone = pages.shut(&[6, 7]).unwrap();
        pages.go(LENDS, &gone.pages);
        assert_eq!((pages.whose(6), pages.counts().lent[0].1), (LENDS, 2));
        let writes = std::thread::spawn(move || write(at, 7, 77));
        waiting.clear();
        while waiting.is_empty() {
            pages.waiting(&faults, &mut waiting);
        }
        assert!(!waiting[0].sealed && waiting[0].page == 7);
        // It is not asked for before it is gone from here, for itself or beside another.
        let run = Run::new(6, 2, 1);
        lock(&pages.table).going.insert(6);
        assert_eq!(pages.choose(6, 1, true), Choice::Coming);
        let alone = Run::new(7, 1, 1);
        assert!(matches!(pages.choose(7, 1, true), Choice::Bring { run, .. } if run == alone));
        lock(&pages.table).going.remove(&6);
        assert!(matches!(pages.choose(6, 2, true), Choice::Bring { run: both, .. } if both == run));
        pages.asked(LENDS, run, false);
        pages.put(LENDS, run, &gone.contents, true).unwrap();
        writes.join().unwrap();
        assert_eq!((read(at, 6), read(at, 7)), (66, 77));
        // It is the home's again once it is wanted there, and what was written into it is kept.
        assert_eq!(pages.guests(LENDS, &[7, 8, 7]), [7]);
        pages.adopt(LENDS, &[7]);
        assert_eq!((pages.whose(7), read(at, 7)), (HOME, 77));
        assert!(pages.guests(LENDS, &[7]).is_empty());
    }
}
