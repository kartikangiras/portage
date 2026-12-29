//! What two servers prove to each other before one lends its memory to a machine of the other's: that both belong to
//! one cluster.
//!
//! Both know a key that their workers make of the cluster's node key. Neither sends it. Each sends a number that it made
//! for this once, and answers the other's with what only the key makes of the two.

use std::io::{Read, Write};

use anyhow::Context;
use sha2::{Digest, Sha256};

use crate::vm::comeback::random;

/// The variable that tells a vmm its key, in hexadecimal digits: whoever is on the server can read a program's words,
/// and nobody but its own user its environment.
pub const TOLD: &str = "VIRTAX_LEND_KEY";

const SIZE: usize = 32;

/// All zeros where the cluster has no node key: its nodes let everybody in then, and so do its servers.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Key([u8; SIZE]);

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key(..)")
    }
}

impl Key {
    /// The key that a cluster's node key makes: no vmm is told the node key itself.
    pub fn of(node: &str) -> Self {
        Self(Self::default().makes([b"memory for another server's machines", node.as_bytes()]))
    }

    /// The key that an order says; it says nothing where there is none.
    pub fn read(said: &[u8]) -> Option<Self> {
        match said {
            [] => Some(Self::default()),
            said => said.try_into().ok().map(Self),
        }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.0
    }

    /// The key as [`TOLD`] says it.
    pub fn digits(&self) -> String {
        let digit = |half: u8| char::from(b"0123456789abcdef"[usize::from(half)]);
        let digits = self.0.iter();
        digits
            .flat_map(|byte| [digit(byte >> 4), digit(byte & 15)])
            .collect()
    }

    /// What [`TOLD`] says; it may be unset where there is none.
    pub fn told() -> anyhow::Result<Self> {
        let said = std::env::var(TOLD).unwrap_or_default();
        Self::from_digits(&said).with_context(|| format!("{TOLD} is no key"))
    }

    fn from_digits(said: &str) -> Option<Self> {
        let (pairs, []) = said.as_bytes().as_chunks::<2>() else {
            return None;
        };
        let bytes = pairs
            .iter()
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok());
        Self::read(&bytes.collect::<Option<Vec<_>>>()?)
    }

    /// HMAC-SHA-256 (RFC 2104) of `parts`, one after the other.
    fn makes<const N: usize>(&self, parts: [&[u8]; N]) -> [u8; SIZE] {
        let hash = |pad: u8, parts: &[&[u8]]| {
            let mut block = [pad; 64];
            for (byte, key) in block.iter_mut().zip(self.0) {
                *byte ^= key;
            }
            let start = Sha256::new_with_prefix(block);
            let hash = parts
                .iter()
                .fold(start, |hash, part| hash.chain_update(part));
            <[u8; SIZE]>::from(hash.finalize())
        };
        hash(0x5c, &[&hash(0x36, &parts)])
    }

    /// Has the server that lends prove that it knows the key, and proves it to that one, over a new connection to it.
    pub fn asks(&self, mut with: impl Read + Write) -> anyhow::Result<()> {
        let mine: [u8; SIZE] = random()?;
        with.write_all(&mine)?;
        let theirs = heard(&mut with)?;
        check(heard(&mut with)?, self.makes([b"lends", &mine, &theirs]))?;
        with.write_all(&self.makes([b"asks", &mine, &theirs]))?;
        Ok(())
    }

    /// The other end of [`Key::asks`], at the server that lends.
    pub fn lends(&self, mut with: impl Read + Write) -> anyhow::Result<()> {
        let mine: [u8; SIZE] = random()?;
        let theirs = heard(&mut with)?;
        with.write_all(&mine)?;
        with.write_all(&self.makes([b"lends", &theirs, &mine]))?;
        check(heard(&mut with)?, self.makes([b"asks", &theirs, &mine]))
    }
}

fn heard(with: &mut impl Read) -> anyhow::Result<[u8; SIZE]> {
    let mut bytes = [0; SIZE];
    with.read_exact(&mut bytes)
        .context("the other server proves nothing")?;
    Ok(bytes)
}

/// Looks at every byte, so that the time it takes says nothing of where the two differ.
fn check(said: [u8; SIZE], right: [u8; SIZE]) -> anyhow::Result<()> {
    let both = said.iter().zip(right);
    let differs = both.fold(0, |differs, (said, right)| differs | (said ^ right));
    anyhow::ensure!(
        differs == 0,
        "the other server does not know this cluster's key"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;

    use super::*;

    #[test]
    fn what_a_key_makes_is_hmac_sha_256() {
        // The first two cases of RFC 4231.
        for (key, said, made) in [
            (
                &[0x0b; 20][..],
                "Hi There",
                "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
            ),
            (
                b"Jefe",
                "what do ya want for nothing?",
                "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
            ),
        ] {
            let mut padded = [0; SIZE];
            padded[..key.len()].copy_from_slice(key);
            let (one, two) = said.as_bytes().split_at(3);
            assert_eq!(Key(Key(padded).makes([one, two])).digits(), made);
        }
    }

    /// Whether the one that asks lets the one that lends in, and the other way round.
    fn meet(asks: Key, lends: Key) -> (bool, bool) {
        let (one, other) = UnixStream::pair().unwrap();
        let lender = std::thread::spawn(move || lends.lends(&other).is_ok());
        let asked = asks.asks(&one).is_ok();
        drop(one);
        (asked, lender.join().unwrap())
    }

    #[test]
    fn servers_of_one_cluster_let_each_other_in_and_no_others() {
        let (ours, theirs, none) = (Key::of("ours"), Key::of("theirs"), Key::default());
        assert_eq!(meet(ours, ours), (true, true));
        assert_eq!(meet(none, none), (true, true));
        for (asks, lends) in [(ours, theirs), (ours, none), (none, ours)] {
            assert_eq!(meet(asks, lends), (false, false));
        }
    }

    /// A connection that keeps what was said over it.
    struct Kept<'a>(&'a UnixStream, Vec<u8>);

    impl Read for Kept<'_> {
        fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
            self.0.read(into)
        }
    }

    impl Write for Kept<'_> {
        fn write(&mut self, said: &[u8]) -> std::io::Result<usize> {
            self.1.extend_from_slice(said);
            self.0.write(said)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn what_let_a_server_in_once_lets_nobody_in_again() {
        let key = Key::of("ours");
        let lends = |other: UnixStream| std::thread::spawn(move || key.lends(&other).is_ok());
        let (one, other) = UnixStream::pair().unwrap();
        let lender = lends(other);
        let mut kept = Kept(&one, Vec::new());
        key.asks(&mut kept).unwrap();
        assert!(lender.join().unwrap());

        let (mut one, other) = UnixStream::pair().unwrap();
        let lender = lends(other);
        one.write_all(&kept.1).unwrap();
        assert!(!lender.join().unwrap());
    }

    #[test]
    fn a_key_is_told_in_digits_and_never_shown() {
        let key = Key::of("ours");
        assert_eq!(Key::from_digits(&key.digits()), Some(key));
        assert_eq!(Key::read(key.bytes()), Some(key));
        assert_eq!(Key::from_digits(""), Some(Key::default()));
        for wrong in ["0", "00", "zz", &key.digits()[1..]] {
            assert_eq!(Key::from_digits(wrong), None, "{wrong}");
        }
        assert!(!format!("{key:?}").contains(&key.digits()[..4]));
    }
}
