//! What the two servers a machine lives on say to each other, and over what.

use std::io::{self, IoSlice, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Context;

use crate::proof::Key;

/// What both servers' vmms speak: one of another build is refused as the machine starts.
pub const SPOKEN: u32 = 3;
/// How long the lending server may take to answer as a machine starts.
const PATIENCE: Duration = Duration::from_secs(60);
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

/// Sends one message, whole: what was written of it, and `rest` as it lies.
pub fn send(mut to: &TcpStream, message: &Out, rest: &[u8]) -> io::Result<()> {
    let length = ((message.0.len() + rest.len()) as u64).to_le_bytes();
    let mut left = &mut [&length[..], &message.0, rest].map(IoSlice::new)[..];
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

/// The next message, whole, read into `into`, which only ever grows.
pub fn receive<'a>(mut from: &TcpStream, into: &'a mut Vec<u8>) -> io::Result<&'a [u8]> {
    let mut length = [0; 8];
    from.read_exact(&mut length)?;
    let length = usize::try_from(u64::from_le_bytes(length)).map_err(io::Error::other)?;
    if into.len() < length {
        into.resize(length, 0);
    }
    let message = &mut into[..length];
    from.read_exact(message)?;
    Ok(message)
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

fn ready(stream: TcpStream) -> io::Result<TcpStream> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(PATIENCE))?;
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

fn connect(at: SocketAddr, key: Key) -> anyhow::Result<TcpStream> {
    let began = Instant::now();
    loop {
        match TcpStream::connect_timeout(&at, Duration::from_secs(5)) {
            Ok(stream) => {
                let stream = ready(stream)?;
                key.asks(&stream)
                    .with_context(|| format!("cannot borrow memory at {at}"))?;
                return Ok(stream);
            }
            Err(error) if began.elapsed() < PATIENCE => {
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
            let stream = ready(stream)?;
            stream.set_read_timeout(Some(PROVES))?;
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
    pub fn ask(at: SocketAddr, key: Key, hello: &Out) -> anyhow::Result<(Self, Vec<u8>)> {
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
        link.settle()?;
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
        link.settle()?;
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

    /// From now on each connection waits as long as the machine lives.
    fn settle(&self) -> io::Result<()> {
        for stream in self.all() {
            stream?.set_read_timeout(None)?;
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
        let refused = connect(at, Key::of("theirs")).unwrap_err();
        assert!(format!("{refused:#}").contains("does not know this cluster's key"));
        let ours = connect(at, Key::of("ours")).unwrap();
        send(&ours, &said(), &[]).unwrap();
        let accepted = accepts.join().unwrap();
        assert_eq!(receive(&accepted, &mut Vec::new()).unwrap(), said().0);
    }

    #[test]
    fn two_servers_agree_how_far_their_clocks_are_apart() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let one = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let other = listener.accept().unwrap().0;
        let answers = std::thread::spawn(move || ahead(&other, false).unwrap());
        let (mine, sure) = ahead(&one, true).unwrap();
        let (theirs, _) = answers.join().unwrap();
        // Both are this host's clock.
        assert!(mine.abs() <= sure);
        assert_eq!(mine, -theirs);
    }
}
