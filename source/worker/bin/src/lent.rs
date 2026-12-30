//! Memory that workers lend to another's machines: a machine that does not fit
//! into what its own worker has left lives on them too then, its processors on
//! one of them all at a time (`virtax_vmm::vm::portage`).

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use anyhow::Context;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use virtax_cluster::configuration::NodeKey;
use virtax_vmm::Spread;
use virtax_vmm::proof::{self, Key};

use crate::MachineId;

/// How often a worker that lends looks whether its vmm for that is there.
const LOOKS: Duration = Duration::from_secs(1);

/// Memory that one worker lends to another's machines, in bytes, and where
/// they ask for it. It is said as `10.0.0.3:7404,16384`, in MiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lent {
    pub at: SocketAddr,
    pub memory: u64,
}

impl std::str::FromStr for Lent {
    type Err = String;

    fn from_str(said: &str) -> Result<Self, String> {
        let read = || {
            let (at, mib) = said.split_once(',')?;
            let mib = mib.parse::<u64>().ok().filter(|mib| *mib > 0)?;
            Some(Self {
                at: at.parse().ok()?,
                memory: mib.checked_mul(1 << 20)?,
            })
        };
        read().ok_or_else(|| format!("it is ADDRESS:PORT,MIB, not {said:?}"))
    }
}

/// What other workers lend to this one, where its disk has what they hold of
/// its machines, and what their vmms prove to each other that they know.
#[derive(Debug, Clone)]
pub struct Borrowed {
    pub lent: Vec<Lent>,
    pub keep: PathBuf,
    pub key: Key,
}

impl Borrowed {
    /// The same as a machine's vmm is told of it.
    pub fn to_a_machine(&self) -> virtax_vmm::Wide {
        let lends = self.lent.iter().map(|lent| virtax_vmm::Lends {
            at: lent.at.to_string(),
            memory: lent.memory,
        });
        virtax_vmm::Wide {
            lends: lends.collect(),
            home: None,
            keep: self.keep.display().to_string(),
            key: self.key.bytes().to_vec(),
        }
    }
}

/// What the vmms of all workers prove to each other that they know, made of
/// the cluster's node key, which no vmm is told.
pub fn key(node: Option<&NodeKey>) -> Key {
    node.map_or_else(Key::default, |node| Key::of(node.expose()))
}

/// What this worker lends and what it borrows, in bytes, and whether it borrows
/// from several.
#[derive(Debug, Clone, Copy, Default)]
struct Shared {
    lent: u64,
    borrowed: u64,
    several: bool,
}

/// Set once, as the worker starts.
static SHARED: OnceLock<Shared> = OnceLock::new();

/// The machines of this worker that may live on others too, and where the
/// memory of each lies.
static SPREAD: Mutex<BTreeMap<MachineId, Spread>> = Mutex::new(BTreeMap::new());

/// The process that lends, 0 while none does.
static LENDER: AtomicI32 = AtomicI32::new(0);

/// Takes what the worker was told that it lends and borrows.
pub fn told(lend: Option<Lent>, borrow: &[Lent]) -> anyhow::Result<()> {
    anyhow::ensure!(
        cfg!(target_arch = "x86_64") || (lend.is_none() && borrow.is_empty()),
        "only x86-64 workers lend memory to each other or borrow it"
    );
    let _ = SHARED.set(Shared {
        lent: lend.map_or(0, |lent| lent.memory),
        borrowed: borrow.iter().map(|lent| lent.memory).sum(),
        several: borrow.len() > 1,
    });
    Ok(())
}

/// Notes where the memory of machine `id` lies, as its vmm says of one that may
/// live on several servers.
pub fn note(id: &MachineId, spread: Option<Spread>) {
    let mut noted = SPREAD.lock().unwrap_or_else(PoisonError::into_inner);
    match spread {
        Some(spread) => noted.insert(id.clone(), spread),
        None => noted.remove(id),
    };
}

fn shared() -> Shared {
    SHARED.get().copied().unwrap_or_default()
}

/// Where the memory of all machines of this worker lies that may live on others
/// too, if there are any.
fn spread() -> Option<Spread> {
    let noted = SPREAD.lock().unwrap_or_else(PoisonError::into_inner);
    noted.values().copied().reduce(|all, one| Spread {
        has: all.has + one.has,
        here: all.here + one.here,
        elsewhere: all.elsewhere + one.elsewhere,
    })
}

/// What such machines were promised and never touched yet, in bytes.
fn untouched(spread: Spread) -> u64 {
    spread.has.saturating_sub(spread.here + spread.elsewhere)
}

/// How much memory the process that lends has.
fn lending() -> u64 {
    resident(LENDER.load(Ordering::SeqCst))
}

/// The memory this worker's machines may have and how much of it is in use, of
/// the `total` its host has and what of that is `in_use`.
pub fn of_machines(total: u64, in_use: Option<u64>) -> (u64, Option<u64>) {
    shared().of_machines(total, in_use, spread(), lending())
}

/// What this worker's machines could still get, of the `available` bytes the
/// host's kernel could hand out.
pub fn left(available: u64) -> u64 {
    shared().left(
        crate::measure::host_memory(),
        available,
        spread(),
        lending(),
    )
}

/// What the host must have left for a machine of `memory` bytes that starts
/// here anew: all of that, or no more than the others do not hold.
pub fn needs(memory: u64) -> u64 {
    let shared = shared();
    match crate::measure::memory_available() {
        Some(available) if shared.borrowed > 0 => {
            shared.needs(memory, crate::measure::host_memory(), available)
        }
        _ => memory,
    }
}

impl Shared {
    /// What is lent is not this worker's machines', and what is borrowed is:
    /// but for what the vmms of a machine on several need beside its memory.
    fn of_machines(
        self,
        total: u64,
        in_use: Option<u64>,
        spread: Option<Spread>,
        lending: u64,
    ) -> (u64, Option<u64>) {
        let kept = match self.lent + self.borrowed {
            0 => 0,
            shared => kept(total, total + shared, self.several),
        };
        let own = total.saturating_sub(self.lent + kept);
        let theirs = own + self.borrowed;
        // What a machine on several servers has elsewhere is in use, too, and
        // so is what it was promised, whether it has touched it yet or not.
        let more = spread.map_or(0, |spread| spread.elsewhere + untouched(spread));
        let in_use = in_use.map(|used| used.saturating_sub(lending) + more);
        (theirs, in_use.map(|used| used.min(theirs)))
    }

    /// What is lent and not asked for yet is not this worker's machines', nor is
    /// what a machine on several servers was promised and has not touched yet,
    /// and what its vmm needs beside that.
    fn left(self, total: u64, available: u64, spread: Option<Spread>, lending: u64) -> u64 {
        let promised = spread.map_or(0, |spread| {
            untouched(spread) + kept(total, total + self.borrowed, self.several)
        });
        available.saturating_sub(self.lent.saturating_sub(lending) + promised)
    }

    fn needs(self, memory: u64, total: u64, available: u64) -> u64 {
        match memory <= available {
            true => memory,
            false => memory.saturating_sub(self.borrowed) + kept(total, memory, self.several),
        }
    }
}

#[cfg(target_arch = "x86_64")]
fn kept(total: u64, memory: u64, several: bool) -> u64 {
    virtax_vmm::vm::portage::kept(total, memory, several)
}

#[cfg(not(target_arch = "x86_64"))]
fn kept(_total: u64, _memory: u64, _several: bool) -> u64 {
    0
}

/// How much memory the vmm that lends has, in bytes. The machine's memory is
/// shared memory to Linux, and Linux counts it twice, for such a vmm has it at
/// two places: the machine's own, and one to write a page at before it is seen.
fn resident(pid: i32) -> u64 {
    let status = match pid {
        0 => return 0,
        pid => std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default(),
    };
    let kib = |name: &str| -> u64 {
        let line = status.lines().find_map(|line| line.strip_prefix(name));
        let kib = line.and_then(|rest| rest.split_whitespace().next()?.parse().ok());
        kib.unwrap_or(0)
    };
    (kib("RssAnon:") + kib("RssFile:") + kib("RssShmem:") / 2) << 10
}

/// Lends this worker's memory and processors to another worker's machines for
/// as long as the worker runs, by a vmm that runs none of this worker's. Like
/// every vmm it outlives the worker, since a machine may live on it: one that
/// an earlier run of the worker left ends once it lends to nobody, and one of
/// today's program and settings takes its place. `beside` is where it notes its
/// process and has its log.
pub async fn lend(
    program: PathBuf,
    beside: PathBuf,
    lent: Lent,
    key: Key,
    stop: tokio_util::sync::CancellationToken,
) {
    if let Some(pid) = left_over(&beside) {
        LENDER.store(pid, Ordering::SeqCst);
        let _ = kill(Pid::from_raw(pid), Signal::SIGUSR1);
    }
    let mut said = None;
    loop {
        // Where nothing listens, nobody lends.
        let started = match std::net::TcpListener::bind(lent.at) {
            Ok(free) => {
                drop(free);
                start(&program, &beside, lent, key)
            }
            Err(error) if error.kind() == ErrorKind::AddrInUse => Ok(()),
            Err(error) => Err(error).with_context(|| format!("cannot listen at {}", lent.at)),
        };
        let error = started.err().map(|error| format!("{error:#}"));
        if error != said
            && let Some(error) = &error
        {
            tracing::error!(error, "this worker cannot lend its memory; it tries again");
        }
        said = error;
        tokio::select! {
            () = tokio::time::sleep(LOOKS) => {}
            () = stop.cancelled() => return,
        }
    }
}

/// The vmm that lends which an earlier run of this worker started, if it still
/// runs.
fn left_over(beside: &Path) -> Option<i32> {
    let noted = std::fs::read_to_string(beside.join("lend.pid")).ok()?;
    let pid: i32 = noted.trim().parse().ok()?;
    let command = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let lends = command
        .split(|byte| *byte == 0)
        .any(|word| word == b"--lend");
    lends.then_some(pid)
}

fn start(program: &Path, beside: &Path, lent: Lent, key: Key) -> anyhow::Result<()> {
    let log = std::fs::File::create(beside.join("lend.log"))?;
    let mut command = tokio::process::Command::new(program);
    command
        .arg("--lend")
        .arg(lent.at.to_string())
        .arg("--lend-mib")
        .arg((lent.memory >> 20).to_string())
        .env(proof::TOLD, key.digits())
        .env(
            "VIRTAX_LOG",
            std::env::var("VIRTAX_LOG").unwrap_or_else(|_| "info".into()),
        )
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // SAFETY: setsid and crate::oom::set_own are async-signal-safe and touch
    // nothing of the parent's memory.
    unsafe {
        command.pre_exec(|| {
            nix::unistd::setsid()?;
            crate::oom::set_own(crate::oom::VMM);
            Ok(())
        });
    }
    let mut lending = command
        .spawn()
        .with_context(|| format!("{} does not start", program.display()))?;
    let pid = lending.id().and_then(|pid| i32::try_from(pid).ok());
    let pid = pid.context("the vmm that lends ended at once")?;
    LENDER.store(pid, Ordering::SeqCst);
    std::fs::write(beside.join("lend.pid"), pid.to_string())?;
    tracing::info!(at = %lent.at, memory = lent.memory, pid, "this worker lends memory to another's machines");
    tokio::spawn(async move {
        let ended = lending.wait().await;
        let _ = LENDER.compare_exchange(pid, 0, Ordering::SeqCst, Ordering::SeqCst);
        tracing::warn!(?ended, pid, "the vmm that lends ended");
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    #[test]
    fn what_is_lent_is_said_with_its_address_in_mib() {
        let lent = "10.0.0.3:7404,16384".parse::<Lent>().unwrap();
        assert_eq!(lent.at, "10.0.0.3:7404".parse().unwrap());
        assert_eq!(lent.memory, 16 * GIB);
        for wrong in ["10.0.0.3:7404", "10.0.0.3,16384", "10.0.0.3:7404,0", ""] {
            assert!(wrong.parse::<Lent>().is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_machine_s_vmm_is_told_of_all_that_lend_and_where_to_keep_it() {
        let lent = ["10.0.0.3:7404,16384", "10.0.0.4:7404,8192"];
        let borrowed = Borrowed {
            lent: lent.map(|lent| lent.parse().unwrap()).to_vec(),
            keep: PathBuf::from("/var/lib/virtax/worker/lent"),
            key: Key::default(),
        };
        let told = borrowed.to_a_machine();
        let memory: Vec<_> = told.lends.iter().map(|lends| lends.memory / GIB).collect();
        assert_eq!((memory, told.home), (vec![16, 8], None));
        assert_eq!(told.lends[1].at, "10.0.0.4:7404");
        assert_eq!(told.keep, "/var/lib/virtax/worker/lent");
    }

    #[test]
    fn a_worker_that_shares_nothing_has_all_of_its_host() {
        let none = Shared::default();
        assert_eq!(
            none.of_machines(32 * GIB, Some(3 * GIB), None, 0),
            (32 * GIB, Some(3 * GIB))
        );
    }

    #[test]
    fn what_a_worker_lends_is_not_its_machines() {
        let lends = Shared {
            lent: 4 * GIB,
            ..Shared::default()
        };
        let kept = kept(16 * GIB, 20 * GIB, false);
        let (theirs, in_use) = lends.of_machines(16 * GIB, Some(5 * GIB), None, 3 * GIB);
        assert_eq!(theirs, 12 * GIB - kept);
        assert_eq!(in_use, Some(2 * GIB), "a lent page counts once");
    }

    #[test]
    fn what_a_worker_borrows_is_its_machines_but_for_what_one_was_promised() {
        let borrows = Shared {
            borrowed: 4 * GIB,
            ..Shared::default()
        };
        let theirs = 20 * GIB - kept(16 * GIB, 20 * GIB, false);
        assert_eq!(
            borrows.of_machines(16 * GIB, Some(GIB), None, 0),
            (theirs, Some(GIB))
        );
        let one = |has: u64, here: u64, elsewhere: u64| {
            let gib = |gib: u64| gib * GIB;
            let (has, here, elsewhere) = (gib(has), gib(here), gib(elsewhere));
            Some(Spread {
                has,
                here,
                elsewhere,
            })
        };
        // It has 6 GiB so far, 5 of them here, and may still grow.
        assert_eq!(
            borrows.of_machines(16 * GIB, Some(6 * GIB), one(8, 5, 1), 0),
            (theirs, Some(9 * GIB))
        );
        assert_eq!(
            borrows.of_machines(16 * GIB, Some(16 * GIB), one(19, 15, 4), 0),
            (theirs, Some(theirs)),
            "nothing is left beside one that has all of both"
        );
        let beside = kept(16 * GIB, 20 * GIB, false);
        assert_eq!(borrows.left(16 * GIB, 9 * GIB, None, 0), 9 * GIB);
        assert_eq!(
            borrows.left(16 * GIB, 9 * GIB, one(8, 5, 1), 0),
            7 * GIB - beside
        );
    }

    #[test]
    fn a_machine_starts_where_the_other_worker_holds_what_does_not_fit() {
        let borrows = Shared {
            borrowed: 4 * GIB,
            ..Shared::default()
        };
        let needs = |memory| borrows.needs(memory, 16 * GIB, 10 * GIB);
        assert_eq!(needs(9 * GIB), 9 * GIB, "it fits here");
        let beside = kept(16 * GIB, 12 * GIB, false);
        assert_eq!(needs(12 * GIB), 8 * GIB + beside);
        assert!(needs(14 * GIB) > 10 * GIB, "it fits on both no more");
        let lends = Shared {
            lent: 4 * GIB,
            ..Shared::default()
        };
        assert_eq!(lends.left(16 * GIB, 10 * GIB, None, GIB), 7 * GIB);
    }

    #[test]
    fn a_process_that_is_not_there_has_no_memory() {
        assert_eq!(resident(0), 0);
        assert!(resident(std::process::id() as i32) > 0);
    }

    #[test]
    fn only_a_vmm_that_lends_is_left_over() {
        let beside = tempfile::tempdir().unwrap();
        assert_eq!(left_over(beside.path()), None);
        let noted = |pid: u32| std::fs::write(beside.path().join("lend.pid"), pid.to_string());
        noted(std::process::id()).unwrap();
        assert_eq!(
            left_over(beside.path()),
            None,
            "another program has that pid"
        );
        let mut lends = std::process::Command::new("sh")
            .args(["-c", "read _", "--lend"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        noted(lends.id()).unwrap();
        assert_eq!(left_over(beside.path()), i32::try_from(lends.id()).ok());
        lends.kill().unwrap();
        lends.wait().unwrap();
        assert_eq!(left_over(beside.path()), None);
    }
}
