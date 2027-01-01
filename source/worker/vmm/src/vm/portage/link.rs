//! What a machine's home and a server that lends to it say to each other, and over what.

use std::io::{self, IoSlice, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Context;

use super::keeper::{self, Contents, Piece};
use super::pages::{PAGE, Run};
use crate::proof::Key;

/// What both servers' vmms speak: one of another build is refused as the machine starts.
pub const SPOKEN: u32 = 11;
/// How long the lending server may take to answer as a machine starts, and one that was lost and is asked again.
pub const PATIENCE: Duration = Duration::from_secs(60);
pub const AGAIN: Duration = Duration::from_secs(4);
/// How long whoever connects to the lending server may take to prove that it is of the same cluster.
const PROVES: Duration = Duration::from_secs(5);

/// A message as it is written: numbers little end first, lists after their length.
#[derive(Default)]
pub struct Out(pub Vec<u8>);

impl Out {
    pub fn word(&mut self, value: u32) -> &mut Self {
        self.0.extend_from_slice(&value.to_le_bytes());
        self
    }

    pub fn long(&mut self, value: u64) -> &mut Self {
        self.0.extend_from_slice(&value.to_le_bytes());
        self
    }

    pub fn time(&mut self, value: f64) -> &mut Self {
        self.long(value.to_bits())
    }

    pub fn words(&mut self, values: &[u32]) -> &mut Self {
        self.word(values.len() as u32);
        for value in values {
            self.word(*value);
        }
        self
    }

    pub fn bytes(&mut self, bytes: &[u8]) -> &mut Self {
        self.long(bytes.len() as u64);
        self.0.extend_from_slice(bytes);
        self
    }
}

/// A message as it is read.
pub struct In<'a>(pub &'a [u8]);

impl<'a> In<'a> {
    fn take(&mut self, count: usize) -> anyhow::Result<&'a [u8]> {
        let (taken, rest) = self
            .0
            .split_at_checked(count)
            .context("a message of the other server's is cut short")?;
        self.0 = rest;
        Ok(taken)
    }

    pub fn word(&mut self) -> anyhow::Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into()?))
    }

    pub fn long(&mut self) -> anyhow::Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into()?))
    }

    pub fn time(&mut self) -> anyhow::Result<f64> {
        Ok(f64::from_bits(self.long()?))
    }

    pub fn words(&mut self) -> anyhow::Result<Vec<u32>> {
        let count = self.word()? as usize;
        let bytes = self.take(count.checked_mul(4).context("a list too long")?)?;
        Ok(bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_le_bytes(*word))
            .collect())
    }

    pub fn bytes(&mut self) -> anyhow::Result<&'a [u8]> {
        let count = usize::try_from(self.long()?)?;
        self.take(count)
    }
}

fn write_all(mut to: &TcpStream, mut left: &mut [IoSlice<'_>]) -> io::Result<()> {
    while !left.is_empty() {
        match to.write_vectored(left) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(sent) => IoSlice::advance_slices(&mut left, sent),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Sends one message, whole: what was written of it, and `rest` as it lies.
pub fn send(to: &TcpStream, message: &Out, rest: &[u8]) -> io::Result<()> {
    let length = ((message.0.len() + rest.len()) as u64).to_le_bytes();
    let said = &mut [&length[..], &message.0, rest].map(IoSlice::new)[..];
    write_all(to, said)
}

/// The next message, whole, read into `into`, which only ever grows.
pub fn receive<'a>(mut from: &TcpStream, into: &'a mut Vec<u8>) -> io::Result<&'a [u8]> {
    let mut length = [0; 8];
    from.read_exact(&mut length)?;
    receive_rest(from, u64::from_le_bytes(length), into)
}

fn receive_rest<'a>(
    mut from: &TcpStream,
    length: u64,
    into: &'a mut Vec<u8>,
) -> io::Result<&'a [u8]> {
    let length = usize::try_from(length).map_err(io::Error::other)?;
    if into.len() < length {
        into.resize(length, 0);
    }
    let message = &mut into[..length];
    from.read_exact(message)?;
    Ok(message)
}

/// Marks what is no message but pages: more than any message is long.
const PAGES: u64 = 1 << 63;

/// Sends `pages`, which lie in `pieces`, each whole.
pub fn send_pages(to: &TcpStream, pages: &[u32], pieces: &[IoSlice<'_>]) -> io::Result<()> {
    let mut head = Vec::with_capacity(8 + pages.len() * 4);
    head.extend_from_slice(&(PAGES | pages.len() as u64).to_le_bytes());
    for page in pages {
        head.extend_from_slice(&page.to_le_bytes());
    }
    let mut said = vec![IoSlice::new(&head)];
    said.extend_from_slice(pieces);
    write_all(to, &mut said)
}

fn receive_numbers(mut from: &TcpStream, count: usize) -> io::Result<Vec<u32>> {
    if count > keeper::PIECE {
        return Err(io::Error::other(format!("{count} pages come at once")));
    }
    let mut words = vec![0; count * 4];
    from.read_exact(&mut words)?;
    let words = words.as_chunks::<4>().0.iter();
    Ok(words.map(|word| u32::from_le_bytes(*word)).collect())
}

fn receive_pages(mut from: &TcpStream, count: usize) -> io::Result<Piece> {
    let pages = receive_numbers(from, count)?;
    let mut contents = Contents::new(count);
    from.read_exact(&mut contents)?;
    Ok(Piece { pages, contents })
}

/// What comes over the connection that the processors take.
pub enum Came<'a> {
    /// Pages of the lending server's own, as they are: its home keeps them once the processors are there.
    Own(Piece),
    Processors(&'a [u8]),
}

pub fn comes<'a>(mut from: &TcpStream, into: &'a mut Vec<u8>) -> io::Result<Came<'a>> {
    let mut length = [0; 8];
    from.read_exact(&mut length)?;
    let length = u64::from_le_bytes(length);
    match length & PAGES {
        0 => receive_rest(from, length, into).map(Came::Processors),
        _ => receive_pages(from, (length & !PAGES) as usize).map(Came::Own),
    }
}

/// What one server asks of the other's memory.
#[derive(Debug)]
pub enum Asked {
    /// Pages: `new` when their chunk belongs to nobody yet.
    Give { run: Run, new: bool },
    /// To know that the asking one has these too, which are the other's own: from its disk.
    Took { run: Run },
    /// To have these for its own from now on, which the asking one may have too.
    Have { piece: Piece, both: bool },
    /// To have these no longer: they are the asking one's.
    Back { pages: Vec<u32> },
    /// That the asking one does not have these any more, which are the other's own: some `changed`, and some did not.
    Gone { changed: Piece, same: Vec<u32> },
}

impl std::fmt::Debug for Piece {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Piece({} pages)", self.pages.len())
    }
}

const GIVE: u32 = 0;
const GIVE_NEW: u32 = 1;
const HAVE: u32 = 2;
const HAVE_TOO: u32 = 3;
const BACK: u32 = 4;
const GONE: u32 = 5;
const TOOK: u32 = 6;

/// How long what is asked is, but for the pages that it tells of.
const ASKED: usize = 28;

fn ask(kind: u32, run: Run) -> [u8; ASKED] {
    let mut request = [0; ASKED];
    request[..4].copy_from_slice(&kind.to_le_bytes());
    request[4..8].copy_from_slice(&run.first.to_le_bytes());
    request[8..12].copy_from_slice(&run.step.to_le_bytes());
    request[12..].copy_from_slice(&run.which.to_le_bytes());
    request
}

/// Asks for the pages of `run`. They come in the order that they were asked for, each asking answered by itself.
pub fn ask_for(mut with: &TcpStream, run: Run, new: bool) -> io::Result<()> {
    with.write_all(&ask(if new { GIVE_NEW } else { GIVE }, run))
}

/// Tells the other server that the pages of `run`, its own, are here too: it says when it knows.
pub fn took(mut with: &TcpStream, run: Run) -> io::Result<()> {
    with.write_all(&ask(TOOK, run))
}

/// Answers the next that was asked for with `contents`, whole pages; with none when it was to have pages, and does.
pub fn answer(to: &TcpStream, contents: &[u8]) -> io::Result<()> {
    let count = (contents.len() / PAGE) as u32;
    let count = count.to_le_bytes();
    write_all(to, &mut [IoSlice::new(&count), IoSlice::new(contents)])
}

/// The next answer: its pages, one after another, are at the start of `into`.
pub fn answered(mut from: &TcpStream, into: &mut Contents) -> io::Result<usize> {
    let mut count = [0; 4];
    from.read_exact(&mut count)?;
    let count = u32::from_le_bytes(count) as usize;
    match into.get_mut(..count * PAGE) {
        Some(into) => from.read_exact(into).map(|()| count),
        None => Err(io::Error::other(format!("{count} pages came at once"))),
    }
}

/// Has the other server have the pages of `piece` for its own, `both` when they stay here too: it says when it does.
pub fn give_away(with: &TcpStream, piece: &Piece, both: bool) -> io::Result<()> {
    let kind = if both { HAVE_TOO } else { HAVE };
    let mut head = ask(kind, Run::new(piece.pages.len() as u32, 0, 0)).to_vec();
    for page in &piece.pages {
        head.extend_from_slice(&page.to_le_bytes());
    }
    let said = &mut [IoSlice::new(&head), IoSlice::new(&piece.contents)];
    write_all(with, said)
}

/// Has the other server have `pages`, its own until now, no longer: it says when it does not.
pub fn take_back(mut with: &TcpStream, pages: &[u32]) -> io::Result<()> {
    let mut said = ask(BACK, Run::new(pages.len() as u32, 0, 0)).to_vec();
    said.extend(pages.iter().flat_map(|page| page.to_le_bytes()));
    with.write_all(&said)
}

/// Tells the other server that pages of its own are not here any more, and what those are now that `changed`; it says when
/// it knows.
pub fn give_back(with: &TcpStream, changed: &Piece, same: &[u32]) -> io::Result<()> {
    let counts = Run {
        step: same.len() as i32,
        ..Run::new(changed.pages.len() as u32, 0, 0)
    };
    let mut head = ask(GONE, counts).to_vec();
    let pages = changed.pages.iter().chain(same);
    head.extend(pages.flat_map(|page| page.to_le_bytes()));
    let said = &mut [IoSlice::new(&head), IoSlice::new(&changed.contents)];
    write_all(with, said)
}

/// The next that the other server asks.
pub fn asked(mut from: &TcpStream) -> anyhow::Result<Asked> {
    let mut request = [0; ASKED];
    from.read_exact(&mut request)
        .context("the other server is gone")?;
    let mut words = In(&request);
    let kind = words.word()?;
    let run = Run {
        first: words.word()?,
        step: words.word()?.cast_signed(),
        which: u128::from(words.long()?) | u128::from(words.long()?) << 64,
    };
    let new = match kind {
        GIVE | TOOK => false,
        GIVE_NEW => true,
        HAVE | HAVE_TOO => {
            let piece = receive_pages(from, run.first as usize)?;
            let both = kind == HAVE_TOO;
            return Ok(Asked::Have { piece, both });
        }
        BACK => {
            let pages = receive_numbers(from, run.first as usize)?;
            return Ok(Asked::Back { pages });
        }
        GONE => {
            let (changed, same) = (run.first as usize, run.step as usize);
            let mut pages = receive_numbers(from, changed.saturating_add(same))?;
            let same = pages.split_off(changed);
            let mut contents = Contents::new(changed);
            from.read_exact(&mut contents)?;
            let changed = Piece { pages, contents };
            return Ok(Asked::Gone { changed, same });
        }
        other => anyhow::bail!("the other server asks for something unknown ({other})"),
    };
    anyhow::ensure!(run.which & 1 != 0, "the other server asks for no page");
    Ok(match kind {
        TOOK => Asked::Took { run },
        _ => Asked::Give { run, new },
    })
}

/// The connections between the two servers.
pub struct Link {
    /// The processors, as they cross.
    pub cross: TcpStream,
    /// Pages this server asks the other for.
    pub ask: Mutex<TcpStream>,
    /// Pages the other asks this one for.
    pub give: TcpStream,
    /// What the machine asks of its devices while its processors are away, and its end there.
    pub touch: Mutex<TcpStream>,
    /// The devices' calls for the processors.
    pub call: Mutex<TcpStream>,
}

/// How long the other server may say nothing, asked, before it is taken for gone: the machine has ended then.
const SILENCE: u32 = 10;

fn ready(stream: TcpStream, patience: Duration) -> io::Result<TcpStream> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(patience))?;
    // A server that is switched off closes nothing: it is asked every two seconds whether it is still there.
    for (level, name, value) in [
        (libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1),
        (libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 2),
        (libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 2),
        (libc::IPPROTO_TCP, libc::TCP_KEEPCNT, SILENCE / 2),
        (libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT, SILENCE * 1000),
    ] {
        // SAFETY: each of these options reads one int through the pointer, which outlives the call.
        let set = unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                level,
                name,
                (&raw const value).cast(),
                size_of::<u32>() as libc::socklen_t,
            )
        };
        if set != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(stream)
}

/// How long whoever waits for pages, or for somebody to ask for some, looks at the network by itself before it sleeps,
/// in microseconds. A thread that sleeps is woken a quarter of a millisecond after its packet came, on a virtual server,
/// and that was most of what a page cost. The next one is seldom further off than this where pages are asked for at all.
const LOOKS: libc::c_int = 2000;
/// How many processors a host has to have for the thread that takes the pages in to look, too.
const SPARE: usize = 4;

/// Has whoever waits on `stream` look for what comes, where the host lets it: it is as quick as it was where not.
fn looks(stream: &TcpStream) {
    let long = LOOKS;
    // SAFETY: the option reads one int through the pointer, which outlives the call.
    let _ = unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_BUSY_POLL,
            (&raw const long).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
}

fn connect(at: SocketAddr, key: Key, patience: Duration) -> anyhow::Result<TcpStream> {
    let began = Instant::now();
    loop {
        match TcpStream::connect_timeout(&at, patience.min(Duration::from_secs(5))) {
            Ok(stream) => {
                let stream = ready(stream, patience)?;
                key.asks(&stream)
                    .with_context(|| format!("cannot borrow memory at {at}"))?;
                return Ok(stream);
            }
            Err(error) if patience == PATIENCE && began.elapsed() < patience => {
                tracing::debug!(%at, %error, "the lending server does not answer yet");
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("cannot reach the lending server at {at}"));
            }
        }
    }
}

/// The next connection of a server that knows `key`. Whoever does not is turned away, and nothing else comes of it.
pub fn accept(listener: &TcpListener, key: Key) -> anyhow::Result<TcpStream> {
    loop {
        let (stream, from) = listener.accept()?;
        let proven = || -> anyhow::Result<TcpStream> {
            let stream = ready(stream, PROVES)?;
            key.lends(&stream)?;
            stream.set_read_timeout(Some(PATIENCE))?;
            Ok(stream)
        };
        match proven() {
            Ok(stream) => return Ok(stream),
            Err(error) => {
                tracing::warn!(%from, error = format!("{error:#}"), "turned away from this server's memory");
            }
        }
    }
}

impl Link {
    /// Asks the server at `at` to lend what `hello` says: the connections, once it agreed, and what it answered.
    pub fn ask(
        at: SocketAddr,
        key: Key,
        hello: &Out,
        patience: Duration,
    ) -> anyhow::Result<(Self, Vec<u8>)> {
        let connect = |at, key| connect(at, key, patience);
        let cross = connect(at, key)?;
        send(&cross, hello, &[])?;
        let mut answer = Vec::new();
        let answer = receive(&cross, &mut answer).context("the lending server does not answer")?;
        let mut read = In(answer);
        if read.word()? != 0 {
            anyhow::bail!(
                "the lending server refused: {}",
                String::from_utf8_lossy(read.bytes()?)
            );
        }
        let rest = read.bytes()?.to_vec();
        let link = Self {
            cross,
            ask: Mutex::new(connect(at, key)?),
            give: connect(at, key)?,
            touch: Mutex::new(connect(at, key)?),
            call: Mutex::new(connect(at, key)?),
        };
        Ok((link, rest))
    }

    /// The other end of [`Link::ask`], once `cross` was answered yes.
    pub fn answer(cross: TcpStream, listener: &TcpListener, key: Key) -> anyhow::Result<Self> {
        let give = accept(listener, key)?;
        let ask = accept(listener, key)?;
        let touch = accept(listener, key)?;
        let call = accept(listener, key)?;
        let link = Self {
            cross,
            ask: Mutex::new(ask),
            give,
            touch: Mutex::new(touch),
            call: Mutex::new(call),
        };
        Ok(link)
    }

    fn all(&self) -> [io::Result<TcpStream>; 5] {
        [
            self.cross.try_clone(),
            super::lock(&self.ask).try_clone(),
            self.give.try_clone(),
            super::lock(&self.touch).try_clone(),
            super::lock(&self.call).try_clone(),
        ]
    }

    /// From now on each connection waits as long as the machine lives, and whoever waits for pages looks for them.
    pub fn settle(&self) -> io::Result<()> {
        for stream in self.all() {
            stream?.set_read_timeout(None)?;
        }
        // Whoever gives pages waits while the processors are elsewhere, and this server's own are idle then. Whoever asks
        // for pages has the machine's processors beside it: it looks only where the host has some to spare.
        looks(&self.give);
        if std::thread::available_parallelism().is_ok_and(|has| has.get() >= SPARE) {
            looks(&super::lock(&self.ask));
        }
        Ok(())
    }

    /// What ends every wait on the other server, from any thread and with no lock held then.
    pub fn cutter(&self) -> anyhow::Result<impl Fn() + Send + Sync + 'static> {
        let streams = self.all().into_iter().collect::<io::Result<Vec<_>>>()?;
        Ok(move || {
            for stream in &streams {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        })
    }
}

/// Seconds of this host's clock as its processors count them: it never goes back, and nobody corrects it.
pub fn now() -> f64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the timespec outlives the call, which writes it.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &raw mut time) };
    time.tv_sec as f64 + time.tv_nsec as f64 * 1e-9
}

const PINGS: usize = 200;

/// How far the other server's clock is ahead of this one's, from the quickest of many answers, and how quick it was.
pub fn ahead(mut with: &TcpStream, asks: bool) -> anyhow::Result<(f64, f64)> {
    let mut best = (0.0, f64::MAX);
    let mut bytes = [0; 8];
    for _ in 0..PINGS {
        if asks {
            let sent = now();
            with.write_all(&sent.to_le_bytes())?;
            with.read_exact(&mut bytes)?;
            let back = now();
            if back - sent < best.1 {
                best = (f64::from_le_bytes(bytes) - (sent + back) / 2.0, back - sent);
            }
        } else {
            with.read_exact(&mut bytes)?;
            with.write_all(&now().to_le_bytes())?;
        }
    }
    if asks {
        with.write_all(&best.0.to_le_bytes())?;
        with.write_all(&best.1.to_le_bytes())?;
        return Ok(best);
    }
    with.read_exact(&mut bytes)?;
    let ahead = -f64::from_le_bytes(bytes);
    with.read_exact(&mut bytes)?;
    Ok((ahead, f64::from_le_bytes(bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said() -> Out {
        let mut said = Out::default();
        said.word(7)
            .long(1 << 40)
            .time(-2.5)
            .words(&[1, u32::MAX, 3])
            .bytes(b"virtax");
        said
    }

    type Heard = (u32, u64, f64, Vec<u32>, Vec<u8>);

    fn heard(bytes: &[u8]) -> anyhow::Result<Heard> {
        let mut read = In(bytes);
        Ok((
            read.word()?,
            read.long()?,
            read.time()?,
            read.words()?,
            read.bytes()?.to_vec(),
        ))
    }

    #[test]
    fn a_message_is_heard_as_it_was_said_and_a_cut_one_is_refused() {
        let said = said().0;
        let whole = (7, 1 << 40, -2.5, vec![1, u32::MAX, 3], b"virtax".to_vec());
        assert_eq!(heard(&said).unwrap(), whole);
        for cut in 0..said.len() {
            assert!(heard(&said[..cut]).is_err(), "cut after {cut} bytes");
        }
    }

    #[test]
    fn a_list_longer_than_its_message_is_refused() {
        let mut said = Out::default();
        said.word(u32::MAX);
        assert!(In(&said.0).words().is_err());
        let mut said = Out::default();
        said.long(u64::MAX);
        assert!(In(&said.0).bytes().is_err());
    }

    #[test]
    fn a_stranger_is_turned_away_and_the_next_server_is_heard() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = listener.local_addr().unwrap();
        let accepts = std::thread::spawn(move || accept(&listener, Key::of("ours")).unwrap());
        drop(TcpStream::connect(at).unwrap());
        let refused = connect(at, Key::of("theirs"), PATIENCE).unwrap_err();
        assert!(format!("{refused:#}").contains("does not know this cluster's key"));
        let ours = connect(at, Key::of("ours"), PATIENCE).unwrap();
        send(&ours, &said(), &[]).unwrap();
        let accepted = accepts.join().unwrap();
        assert_eq!(receive(&accepted, &mut Vec::new()).unwrap(), said().0);
    }

    fn cable() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let one = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        (one, listener.accept().unwrap().0)
    }

    #[test]
    fn pages_come_before_the_processors_and_are_what_they_were() {
        let (one, other) = cable();
        let lies: Vec<Vec<u8>> = (1..4).map(|byte| vec![byte; PAGE * 2]).collect();
        let pages = [4, 5, 9, 10, 700, 701];
        let hears = std::thread::spawn(move || {
            let mut into = Vec::new();
            let Came::Own(piece) = comes(&other, &mut into).unwrap() else {
                panic!("no pages");
            };
            assert_eq!(piece.pages, pages);
            for (at, page) in piece.contents.as_chunks::<PAGE>().0.iter().enumerate() {
                assert!(page.iter().all(|byte| *byte == at as u8 / 2 + 1));
            }
            let Came::Processors(message) = comes(&other, &mut into).unwrap() else {
                panic!("no processors");
            };
            assert_eq!(message, said().0);
            let too_many = (PAGES | u64::from(u32::MAX)).to_le_bytes();
            (&other).write_all(&too_many).unwrap();
        });
        let slices: Vec<_> = lies.iter().map(|lie| IoSlice::new(lie)).collect();
        send_pages(&one, &pages, &slices).unwrap();
        send(&one, &said(), &[]).unwrap();
        hears.join().unwrap();
        assert!(comes(&one, &mut Vec::new()).is_err());
    }

    #[test]
    fn what_is_asked_of_the_memory_is_heard_as_it_was_asked() {
        let (one, other) = cable();
        let run = Run {
            which: 1 | 1 << 127,
            ..Run::new(700, 1, -3)
        };
        let hears = std::thread::spawn(move || {
            match asked(&other).unwrap() {
                Asked::Give { run: heard, new } => assert_eq!((heard, new), (run, true)),
                other => panic!("{other:?}"),
            }
            answer(&other, &[7; 2 * PAGE]).unwrap();
            match asked(&other).unwrap() {
                Asked::Took { run: heard } => assert_eq!(heard, run),
                other => panic!("{other:?}"),
            }
            answer(&other, &[]).unwrap();
            for sent in [false, true] {
                let Asked::Have { piece, both } = asked(&other).unwrap() else {
                    panic!("something else");
                };
                assert_eq!((&piece.pages[..], piece.contents[5]), (&[3][..], 9));
                assert_eq!(both, sent);
                answer(&other, &[]).unwrap();
            }
            match asked(&other).unwrap() {
                Asked::Back { pages } => assert_eq!(pages, [9, 4, 1 << 30]),
                other => panic!("{other:?}"),
            }
            answer(&other, &[]).unwrap();
            match asked(&other).unwrap() {
                Asked::Gone { changed, same } => {
                    assert_eq!((&changed.pages[..], changed.contents[5]), (&[3][..], 9));
                    assert_eq!(same, [8, 6]);
                }
                other => panic!("{other:?}"),
            }
            answer(&other, &[]).unwrap();
            assert!(asked(&other).is_err());
        });
        let mut into = Contents::new(2);
        ask_for(&one, run, true).unwrap();
        assert_eq!(answered(&one, &mut into).unwrap(), 2);
        assert!(into.iter().all(|byte| *byte == 7));
        took(&one, run).unwrap();
        assert_eq!(answered(&one, &mut into).unwrap(), 0);
        let mut piece = Piece {
            pages: vec![3],
            contents: Contents::new(1),
        };
        piece.contents.fill(9);
        for both in [false, true] {
            give_away(&one, &piece, both).unwrap();
            assert_eq!(answered(&one, &mut into).unwrap(), 0);
        }
        take_back(&one, &[9, 4, 1 << 30]).unwrap();
        assert_eq!(answered(&one, &mut into).unwrap(), 0);
        give_back(&one, &piece, &[8, 6]).unwrap();
        assert_eq!(answered(&one, &mut into).unwrap(), 0);
        // The first is always one of them.
        let _ = ask_for(&one, Run { which: 2, ..run }, false);
        hears.join().unwrap();
    }

    #[test]
    fn two_servers_agree_how_far_their_clocks_are_apart() {
        let (one, other) = cable();
        let answers = std::thread::spawn(move || ahead(&other, false).unwrap());
        let (mine, sure) = ahead(&one, true).unwrap();
        let (theirs, _) = answers.join().unwrap();
        // Both are this host's clock.
        assert!(mine.abs() <= sure);
        assert_eq!(mine, -theirs);
    }
}
