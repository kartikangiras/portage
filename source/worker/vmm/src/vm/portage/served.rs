//! A disk of virtax's storage server, for a machine on two servers.
//!
//! The storage server reads and writes a machine's memory by itself, and would take a page that lies on the other
//! server for an empty one. So it never sees the memory of a machine on two servers: it is given a little memory of
//! this disk's own, and what the machine reads and writes is carried through that, where the monitor's own reach into
//! the machine's memory brings what is not here.

use std::fs::File;
use std::io;
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use vhost::vhost_user::message::VhostUserConfigFlags;
use vhost::vhost_user::{
    Frontend, VhostUserFrontend, VhostUserProtocolFeatures, VhostUserVirtioFeatures,
};
use vhost::{VhostBackend, VringConfigData};
use virtax_machine::{BlockName, VolumeName};
use vm_memory::{
    Bytes, FileOffset, GuestAddress, GuestMemoryBackend, GuestMemoryMmap, VolatileSlice,
};
use vmm_sys_util::eventfd::{EFD_CLOEXEC, EventFd};

use crate::storage::{Lease, Storage};
use crate::vm::bus::lock;
use crate::vm::memory;
use crate::vm::virtio::VERSION_1;
use crate::vm::virtio::block::{SECTOR, Store};

/// The most that a request carries.
const ROOM: usize = 1 << 20;
/// Where each part of a lane lies in the lane's memory: its ring's three parts, a request's header and its status, and
/// what the request carries.
const TABLE: u64 = 0;
const AVAILABLE: u64 = 0x100;
const USED: u64 = 0x200;
const HEADER: u64 = 0x300;
const STATUS: u64 = 0x340;
const CARRIED: u64 = 0x1000;
const LANE: u64 = CARRIED + ROOM as u64;
/// The places of a lane's ring: a request takes three, and a lane has one request at a time.
const PLACES: u16 = 4;

const NEXT: u16 = 1;
const WRITES: u16 = 2;

const READ: u32 = 0;
const WRITE: u32 = 1;
const FLUSH: u32 = 4;
const FLUSHES: u64 = 1 << 9;
const PROTOCOL: u64 = VhostUserVirtioFeatures::PROTOCOL_FEATURES.bits();

/// The pauses between two tries to join the storage server again after it went away: the first, and the longest.
const FIRST_PAUSE: Duration = Duration::from_millis(20);
const MOST_PAUSE: Duration = Duration::from_secs(1);
/// How often whoever waits for an answer looks whether its queue was let go, in milliseconds.
const LOOK: i32 = 200;

/// A way to the storage server's disk: a socket, and what keeps the disk attached for as long as it is held.
type Way = (UnixStream, Option<Lease>);

pub struct Served {
    volume: VolumeName,
    way: Box<dyn Fn() -> anyhow::Result<Way> + Send + Sync>,
    session: Mutex<Arc<Session>>,
    lanes: u16,
    size: u64,
    /// For each lane, whether its queue is let go.
    gone: Vec<AtomicBool>,
}

/// What the storage server did not do.
enum Undone {
    /// It said so: the disk has an error there.
    Failed,
    /// It is gone: what was asked may have been done or not.
    Gone(String),
    /// Nobody waits for it any more.
    LetGo,
}

/// One lane: a ring with one request at a time.
struct Lane {
    asked: u16,
    kick: EventFd,
    answered: EventFd,
}

/// The storage server as one connection has it. Each has memory of its own, so that nothing an earlier one still does
/// comes into a later one.
struct Session {
    memory: GuestMemoryMmap,
    lanes: Vec<Mutex<Lane>>,
    link: UnixStream,
    flushes: bool,
    size: u64,
    _frontend: Frontend,
    _lease: Option<Lease>,
}

impl Served {
    /// The disk `volume` as `storage` serves it, with as many lanes as it has queues for `cpus` processors.
    pub fn attach(
        storage: &Storage,
        volume: &VolumeName,
        block: &BlockName,
        cpus: u16,
    ) -> anyhow::Result<Self> {
        let (storage, name, block) = (storage.clone(), volume.clone(), block.clone());
        Self::over(volume.clone(), cpus, move || {
            let lease = storage.attach(&name, &block)?;
            Ok((UnixStream::connect(lease.socket())?, Some(lease)))
        })
    }

    fn over(
        volume: VolumeName,
        cpus: u16,
        way: impl Fn() -> anyhow::Result<Way> + Send + Sync + 'static,
    ) -> anyhow::Result<Self> {
        let (stream, lease) = way()?;
        let session = Session::open(stream, lease, cpus)?;
        Ok(Self {
            volume,
            way: Box::new(way),
            lanes: u16::try_from(session.lanes.len())?,
            size: session.size,
            gone: session
                .lanes
                .iter()
                .map(|_| AtomicBool::new(false))
                .collect(),
            session: Mutex::new(Arc::new(session)),
        })
    }

    /// The disk as each of a machine's queues has it.
    pub fn lanes(self) -> Vec<Arc<dyn Store>> {
        let served = Arc::new(self);
        let lanes = 0..usize::from(served.lanes);
        lanes
            .map(|lane| {
                let served = served.clone();
                Arc::new(OnLane { served, lane }) as Arc<dyn Store>
            })
            .collect()
    }

    /// Does `act` with the storage server for `lane`, and again if it went away meanwhile: what a request does is the
    /// same twice. As any disk of the storage server, this one waits for it for as long as its queue does.
    fn with(
        &self,
        lane: usize,
        act: impl Fn(&Session, &AtomicBool) -> Result<(), Undone>,
    ) -> io::Result<()> {
        let gone = &self.gone[lane];
        let mut pause = FIRST_PAUSE;
        loop {
            let session = lock(&self.session).clone();
            let why = match act(&session, gone) {
                Ok(()) => return Ok(()),
                Err(Undone::Failed) => return Err(io::Error::from_raw_os_error(libc::EIO)),
                Err(Undone::LetGo) => return Err(io::ErrorKind::Interrupted.into()),
                Err(Undone::Gone(why)) => why,
            };
            tracing::warn!(volume = %self.volume, why, "the storage server is gone from a disk of a machine on two servers: it is asked again");
            while let Err(error) = self.again(&session) {
                if gone.load(Ordering::Acquire) {
                    return Err(io::Error::other(error));
                }
                tracing::debug!(volume = %self.volume, error = format!("{error:#}"), "the storage server does not serve the disk yet");
                std::thread::sleep(pause);
                pause = (pause * 2).min(MOST_PAUSE);
            }
        }
    }

    /// Joins the storage server anew, unless another lane already did since `last`.
    fn again(&self, last: &Arc<Session>) -> anyhow::Result<()> {
        let mut session = lock(&self.session);
        if Arc::ptr_eq(&session, last) {
            let _ = last.link.shutdown(Shutdown::Both);
            let (stream, lease) = (self.way)()?;
            let next = Session::open(stream, lease, self.lanes)?;
            anyhow::ensure!(
                next.lanes.len() == usize::from(self.lanes) && next.size >= self.size,
                "the disk came back with {} lanes and {} bytes",
                next.lanes.len(),
                next.size
            );
            *session = Arc::new(next);
        }
        Ok(())
    }
}

/// The disk as one of the machine's queues has it.
struct OnLane {
    served: Arc<Served>,
    lane: usize,
}

impl Store for OnLane {
    fn size(&self) -> io::Result<u64> {
        Ok(self.served.size)
    }

    fn read(&self, at: u64, into: &VolatileSlice<'_>) -> io::Result<usize> {
        let length = into.len().min(ROOM);
        self.served.with(self.lane, |session, gone| {
            session.carry((self.lane, gone), READ, at, into, length)
        })?;
        Ok(length)
    }

    fn write(&self, at: u64, from: &VolatileSlice<'_>) -> io::Result<usize> {
        let length = from.len().min(ROOM);
        self.served.with(self.lane, |session, gone| {
            session.carry((self.lane, gone), WRITE, at, from, length)
        })?;
        Ok(length)
    }

    fn flush(&self) -> io::Result<()> {
        self.served.with(self.lane, |session, gone| {
            let mut lane = lock(&session.lanes[self.lane]);
            match session.flushes {
                true => session.ask(&mut lane, (self.lane, gone), FLUSH, 0, 0),
                false => Ok(()),
            }
        })
    }

    fn let_go(&self, gone: bool) {
        self.served.gone[self.lane].store(gone, Ordering::Release);
    }
}

impl Session {
    fn open(link: UnixStream, lease: Option<Lease>, cpus: u16) -> anyhow::Result<Self> {
        let mut frontend = Frontend::from_stream(link.try_clone()?, 1);
        frontend.set_owner()?;
        let offered = frontend.get_features()?;
        let protocol = frontend.get_protocol_features()?;
        anyhow::ensure!(
            offered & (VERSION_1 | PROTOCOL) == VERSION_1 | PROTOCOL
                && protocol.contains(VhostUserProtocolFeatures::CONFIG),
            "the storage server's disk is not one this machine can have"
        );
        let taken = protocol & (VhostUserProtocolFeatures::MQ | VhostUserProtocolFeatures::CONFIG);
        frontend.set_protocol_features(taken)?;
        let most = match taken.contains(VhostUserProtocolFeatures::MQ) {
            true => frontend.get_queue_num()?,
            false => 1,
        };
        let count = most.min(u64::from(cpus)).max(1);
        let (_, sectors) = frontend.get_config(0, 8, VhostUserConfigFlags::empty(), &[0; 8])?;
        let sectors = sectors.first_chunk().context("the disk says no size")?;
        frontend.set_features(offered & (VERSION_1 | FLUSHES | PROTOCOL))?;

        let size = count * LANE;
        let file: File = memory::plain(size)?;
        let whole = (
            GuestAddress(0),
            usize::try_from(size)?,
            Some(FileOffset::new(file, 0)),
        );
        let memory = GuestMemoryMmap::from_ranges_with_files([whole])?;
        frontend.set_mem_table(&memory::shared(&memory))?;
        let mut lanes = Vec::new();
        for index in 0..usize::try_from(count)? {
            let at = |part: u64| {
                let host = memory.get_host_address(place(index, part));
                host.map(|host| host.addr() as u64)
            };
            let lane = Lane {
                asked: 0,
                kick: EventFd::new(EFD_CLOEXEC)?,
                answered: EventFd::new(EFD_CLOEXEC)?,
            };
            frontend.set_vring_num(index, PLACES)?;
            let ring = VringConfigData {
                queue_max_size: PLACES,
                queue_size: PLACES,
                flags: 0,
                desc_table_addr: at(TABLE)?,
                used_ring_addr: at(USED)?,
                avail_ring_addr: at(AVAILABLE)?,
                log_addr: None,
            };
            frontend.set_vring_addr(index, &ring)?;
            frontend.set_vring_base(index, 0)?;
            frontend.set_vring_call(index, &lane.answered)?;
            frontend.set_vring_kick(index, &lane.kick)?;
            frontend.set_vring_enable(index, true)?;
            lanes.push(Mutex::new(lane));
        }
        Ok(Self {
            memory,
            lanes,
            link,
            flushes: offered & FLUSHES != 0,
            size: u64::from_le_bytes(*sectors) * SECTOR,
            _frontend: frontend,
            _lease: lease,
        })
    }

    /// Carries `length` bytes between the disk, `at` bytes into it, and `machine`, some of the machine's memory.
    fn carry(
        &self,
        (index, gone): (usize, &AtomicBool),
        kind: u32,
        at: u64,
        machine: &VolatileSlice<'_>,
        length: usize,
    ) -> Result<(), Undone> {
        let wrong = |error: &dyn std::fmt::Display| Undone::Gone(error.to_string());
        let mut lane = lock(&self.lanes[index]);
        let through = self
            .memory
            .get_slice(place(index, CARRIED), length)
            .map_err(|error| wrong(&error))?;
        let machine = machine.subslice(0, length).map_err(|error| wrong(&error))?;
        if kind == WRITE {
            machine.copy_to_volatile_slice(through);
        }
        self.ask(&mut lane, (index, gone), kind, at / SECTOR, length as u32)?;
        if kind == READ {
            through.copy_to_volatile_slice(machine);
        }
        Ok(())
    }

    /// Asks for one thing on the lane `index`, which carries `length` bytes, and waits until it is done.
    fn ask(
        &self,
        lane: &mut Lane,
        (index, gone): (usize, &AtomicBool),
        kind: u32,
        sector: u64,
        length: u32,
    ) -> Result<(), Undone> {
        self.say(lane, index, kind, sector, length)
            .map_err(|error| Undone::Gone(error.to_string()))?;
        self.wait(lane, index, gone)?;
        let status: Result<u8, _> = self.memory.read_obj(place(index, STATUS));
        match status {
            Ok(0) => Ok(()),
            _ => Err(Undone::Failed),
        }
    }

    fn say(
        &self,
        lane: &mut Lane,
        index: usize,
        kind: u32,
        sector: u64,
        length: u32,
    ) -> anyhow::Result<()> {
        let memory = &self.memory;
        memory.write_obj(kind, place(index, HEADER))?;
        memory.write_obj(sector, place(index, HEADER + 8))?;
        memory.write_obj(0xff_u8, place(index, STATUS))?;
        let carries = match kind {
            READ => NEXT | WRITES,
            _ => NEXT,
        };
        let mut parts = vec![(HEADER, 16, NEXT)];
        if length > 0 {
            parts.push((CARRIED, length, carries));
        }
        parts.push((STATUS, 1, WRITES));
        for (at, (part, length, flags)) in (0u16..).zip(parts) {
            let row = TABLE + u64::from(at) * 16;
            memory.write_obj(place(index, part).0, place(index, row))?;
            memory.write_obj(length, place(index, row + 8))?;
            memory.write_obj(flags, place(index, row + 12))?;
            memory.write_obj(at + 1, place(index, row + 14))?;
        }
        let slot = u64::from(lane.asked % PLACES);
        memory.write_obj(0u16, place(index, AVAILABLE + 4 + slot * 2))?;
        lane.asked = lane.asked.wrapping_add(1);
        memory.store(lane.asked, place(index, AVAILABLE + 2), Ordering::Release)?;
        lane.kick.write(1)?;
        Ok(())
    }

    /// Waits until the storage server has answered what was asked on the lane, is gone, or the lane is let go: then
    /// this link is cut, so that nothing is answered or done late.
    fn wait(&self, lane: &Lane, index: usize, gone: &AtomicBool) -> Result<(), Undone> {
        loop {
            let answered: Result<u16, _> =
                self.memory.load(place(index, USED + 2), Ordering::Acquire);
            if answered.is_ok_and(|answered| answered == lane.asked) {
                return Ok(());
            }
            if gone.load(Ordering::Acquire) {
                let _ = self.link.shutdown(Shutdown::Both);
                return Err(Undone::LetGo);
            }
            let mut polled = [
                (lane.answered.as_raw_fd(), libc::POLLIN),
                (self.link.as_raw_fd(), libc::POLLRDHUP),
            ]
            .map(|(fd, events)| libc::pollfd {
                fd,
                events,
                revents: 0,
            });
            // SAFETY: an array of two pollfd whose descriptors stay open for the call.
            unsafe { libc::poll(polled.as_mut_ptr(), 2, LOOK) };
            if polled[0].revents != 0 {
                let _ = lane.answered.read();
            } else if polled[1].revents != 0 {
                return Err(Undone::Gone("it hung up".to_owned()));
            }
        }
    }
}

fn place(index: usize, part: u64) -> GuestAddress {
    GuestAddress(index as u64 * LANE + part)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use virtax_storage::vhost;

    use super::*;

    const SIZE: usize = 8 << 20;

    /// A disk of the storage server's, kept in memory.
    struct Kept {
        bytes: Mutex<Vec<u8>>,
        flushed: AtomicUsize,
        links: Mutex<Vec<UnixStream>>,
        /// Whether what is asked waits, as when the storage server has no room.
        holds: AtomicBool,
    }

    impl vhost::Block for Kept {
        type Error = &'static str;

        fn size(&self) -> u64 {
            SIZE as u64
        }

        fn read(&self, at: u64, into: &mut [u8]) -> Result<(), Self::Error> {
            while self.holds.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            let at = at as usize;
            into.copy_from_slice(lock(&self.bytes).get(at..at + into.len()).ok_or("end")?);
            Ok(())
        }

        fn write(&self, at: u64, data: &[u8]) -> Result<(), Self::Error> {
            let at = at as usize;
            let mut bytes = lock(&self.bytes);
            let kept = bytes.get_mut(at..at + data.len()).ok_or("end")?;
            kept.copy_from_slice(data);
            Ok(())
        }

        fn write_zeroes(&self, _: u64, _: u64) -> Result<(), Self::Error> {
            Err("nobody asks for it")
        }

        fn discard(&self, _: u64, _: u64) -> Result<(), Self::Error> {
            Err("nobody asks for it")
        }

        fn flush(&self) -> Result<(), Self::Error> {
            self.flushed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct Plenty;

    impl vhost::Room for Plenty {
        fn free(&self) -> io::Result<vhost::Free> {
            let (free, total) = (1 << 40, 1 << 40);
            Ok(vhost::Free { free, total })
        }
    }

    /// The disk as virtax's own storage server serves it, by the code that serves machines.
    fn disk() -> (Arc<Kept>, Vec<Arc<dyn Store>>) {
        let kept = Arc::new(Kept {
            bytes: Mutex::new(vec![0; SIZE]),
            flushed: AtomicUsize::new(0),
            links: Mutex::default(),
            holds: AtomicBool::new(false),
        });
        let serves = kept.clone();
        let served = Served::over(VolumeName::from("root"), 3, move || {
            let (ours, theirs) = UnixStream::pair()?;
            lock(&serves.links).push(theirs.try_clone()?);
            let disk = serves.clone();
            std::thread::spawn(move || {
                let around = vhost::Around {
                    channel: &vhost::Channel::default(),
                    watcher: &vhost::Watcher::start(Arc::new(Plenty), vhost::BUDGET).unwrap(),
                    volume: "root",
                    mapped: &Arc::default(),
                };
                vhost::serve(theirs, disk, vhost::id("root"), 4, around)
            });
            Ok((ours, None))
        });
        (kept, served.unwrap().lanes())
    }

    /// Writes and reads all over the lane's third of the disk, and holds what comes against what was written.
    fn works(store: &dyn Store, lane: usize, times: u64) {
        let third = SIZE / 3 / 512 * 512;
        let mut wrote = vec![0u8; third];
        let mut random = lane as u64 + 1;
        let mut any = |below: usize| {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            random as usize % below
        };
        for time in 0..times {
            let at = any(third / 512) * 512;
            let most = (third - at).min(if time % 8 == 0 { 2 * ROOM } else { 64 << 10 });
            let length = (any(most / 512) + 1) * 512;
            let mut buffer = vec![0u8; length];
            let disk = (lane * third + at) as u64;
            if time % 3 == 0 {
                buffer.iter_mut().for_each(|byte| *byte = any(256) as u8);
                wrote[at..at + length].copy_from_slice(&buffer);
                let mut done = 0;
                while done < length {
                    let from = VolatileSlice::from(&mut buffer[done..]);
                    done += store.write(disk + done as u64, &from).unwrap();
                }
            } else {
                let mut done = 0;
                while done < length {
                    let into = VolatileSlice::from(&mut buffer[done..]);
                    done += store.read(disk + done as u64, &into).unwrap();
                }
                assert!(buffer == wrote[at..at + length], "{length} bytes at {at}");
            }
        }
        store.flush().unwrap();
    }

    #[test]
    fn a_disk_of_the_storage_server_keeps_what_each_queue_writes() {
        let (kept, stores) = disk();
        assert_eq!(stores.len(), 3);
        assert_eq!(stores[0].size().unwrap(), SIZE as u64);
        std::thread::scope(|scope| {
            for (lane, store) in stores.iter().enumerate() {
                scope.spawn(move || works(&**store, lane, 600));
            }
        });
        assert_eq!(kept.flushed.load(Ordering::SeqCst), 3);
        // What lies past the end is the disk's own error, and no reason to ask again.
        let mut buffer = [0u8; 512];
        let into = VolatileSlice::from(&mut buffer[..]);
        assert!(stores[0].read(SIZE as u64, &into).is_err());
        assert_eq!(lock(&kept.links).len(), 1);
    }

    #[test]
    fn whoever_waits_for_a_held_request_is_let_go_with_its_queue_and_asks_again_later() {
        let (kept, stores) = disk();
        works(&*stores[0], 0, 30);
        kept.holds.store(true, Ordering::SeqCst);
        std::thread::scope(|scope| {
            let store = &stores[0];
            let waits = scope.spawn(move || {
                let mut buffer = [0u8; 512];
                store.read(0, &VolatileSlice::from(&mut buffer[..]))
            });
            std::thread::sleep(Duration::from_millis(100));
            assert!(!waits.is_finished());
            store.let_go(true);
            let refused = waits.join().unwrap().unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::Interrupted);
            kept.holds.store(false, Ordering::SeqCst);
            store.let_go(false);
        });
        lock(&kept.bytes).fill(0);
        works(&*stores[0], 0, 30);
        assert_eq!(lock(&kept.links).len(), 2);
    }

    #[test]
    fn a_disk_goes_on_when_the_storage_server_went_away_and_came_back() {
        let (kept, stores) = disk();
        std::thread::scope(|scope| {
            let working: Vec<_> = stores
                .iter()
                .enumerate()
                .map(|(lane, store)| scope.spawn(move || works(&**store, lane, 900)))
                .collect();
            while !working.iter().all(|works| works.is_finished()) {
                std::thread::sleep(Duration::from_millis(15));
                let links = lock(&kept.links);
                if let Some(last) = links.last().filter(|_| links.len() < 12) {
                    let _ = last.shutdown(std::net::Shutdown::Both);
                }
            }
        });
        assert!(
            lock(&kept.links).len() > 3,
            "{} links",
            lock(&kept.links).len()
        );
    }
}
