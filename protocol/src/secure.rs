//! Password-authenticated key exchange and the encrypted channel built on it.
//!
//! Both sides run SPAKE2 (Ed25519) with the password. A peer that knows the
//! password ends up with the same 32-byte secret; anyone else, including
//! someone recording the traffic, learns nothing that lets them test password
//! guesses offline. An active attacker gets one guess per connection.
//!
//! From that secret each side derives a proof (exchanged in the clear, so each
//! knows the other has the password) and one ChaCha20-Poly1305 key per
//! direction. Every message after the handshake is sealed with a 64-bit
//! message counter as its nonce, so tampered, replayed, reordered or dropped
//! messages fail to open and end the connection.

use std::io::{self, Read, Write};

use chacha20poly1305::aead::AeadInOut;
use chacha20poly1305::{ChaCha20Poly1305, Key, KeyInit, Nonce, Tag};
use hmac::{Hmac, Mac};
use serde::{Serialize, de::DeserializeOwned};
use sha2::Sha256;
use spake2::{Ed25519Group, Identity, Password, Spake2};

use crate::MAX_MESSAGE_BYTES;

const TAG_LEN: usize = 16;
const VIEWER_ID: &[u8] = b"deskbridge viewer";
const HOST_ID: &[u8] = b"deskbridge host";

/// Which end of the connection this is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Host,
    Viewer,
}

impl Role {
    fn peer(self) -> Role {
        match self {
            Role::Host => Role::Viewer,
            Role::Viewer => Role::Host,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Role::Host => "host",
            Role::Viewer => "viewer",
        }
    }
}

/// One side of the password-authenticated key exchange, waiting for the
/// other side's message.
pub struct KeyExchange {
    spake: Spake2<Ed25519Group>,
    role: Role,
}

impl KeyExchange {
    /// Start the exchange. Send the returned message to the peer.
    pub fn start(role: Role, password: &str) -> (Self, [u8; 32]) {
        let (password, viewer, host) = (Password::new(password), Identity::new(VIEWER_ID), Identity::new(HOST_ID));
        let (spake, msg) = match role {
            Role::Viewer => Spake2::<Ed25519Group>::start_a(&password, &viewer, &host),
            Role::Host => Spake2::<Ed25519Group>::start_b(&password, &viewer, &host),
        };
        // spake2 puts a side marker before the 32-byte point. The protocol
        // knows the sides already, so only the point goes on the wire.
        let point = msg[1..].try_into().expect("Ed25519 SPAKE2 messages are 33 bytes");
        (Self { spake, role }, point)
    }

    /// Combine the peer's message with ours. This succeeds even when the
    /// passwords differ: compare proofs to find out.
    pub fn finish(self, peer_msg: &[u8; 32]) -> io::Result<SessionKeys> {
        let side = match self.role.peer() {
            Role::Viewer => b'A',
            Role::Host => b'B',
        };
        let mut msg = Vec::with_capacity(33);
        msg.push(side);
        msg.extend_from_slice(peer_msg);
        let secret = self
            .spake
            .finish(&msg)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("bad key exchange message: {e:?}")))?;
        let secret = secret.try_into().expect("SPAKE2 keys are 32 bytes");
        Ok(SessionKeys { secret, role: self.role })
    }
}

/// The shared secret of a finished key exchange.
#[cfg_attr(test, derive(Clone))]
pub struct SessionKeys {
    secret: [u8; 32],
    role: Role,
}

impl SessionKeys {
    fn mac(&self, label: &str) -> Hmac<Sha256> {
        let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(&self.secret)
            .expect("HMAC accepts keys of any length");
        mac.update(b"deskbridge v3 ");
        mac.update(label.as_bytes());
        mac
    }

    fn derive(&self, label: &str) -> [u8; 32] {
        self.mac(label).finalize().into_bytes().into()
    }

    /// Our proof that we know the password, to send to the peer.
    pub fn proof(&self) -> [u8; 32] {
        self.derive(&format!("proof from {}", self.role.name()))
    }

    /// Whether the peer's proof matches, so it knows the password too
    /// (constant time).
    pub fn verify_peer_proof(&self, proof: &[u8; 32]) -> bool {
        self.mac(&format!("proof from {}", self.role.peer().name())).verify_slice(proof).is_ok()
    }

    /// Wrap the connection's two halves; everything sent from here on is encrypted.
    pub fn into_channel<R: Read, W: Write>(self, reader: R, writer: W) -> (SecureReader<R>, SecureWriter<W>) {
        let key_for = |from: Role| {
            let key = Key::from(self.derive(&format!("key {} to {}", from.name(), from.peer().name())));
            ChaCha20Poly1305::new(&key)
        };
        let reader = SecureReader { inner: reader, cipher: key_for(self.role.peer()), counter: 0, buf: Vec::new() };
        let writer = SecureWriter { inner: writer, cipher: key_for(self.role), counter: 0 };
        (reader, writer)
    }
}

/// The nonce for message number `counter`, advancing the counter.
fn next_nonce(counter: &mut u64) -> io::Result<Nonce> {
    let n = *counter;
    *counter = n.checked_add(1).ok_or_else(|| io::Error::other("message counter exhausted"))?;
    let mut nonce = [0u8; 12];
    nonce[..8].copy_from_slice(&n.to_le_bytes());
    Ok(Nonce::from(nonce))
}

/// Sends encrypted messages: a little-endian `u32` length, then the
/// encrypted postcard bytes and a 16-byte tag. The length is authenticated too.
pub struct SecureWriter<W: Write> {
    inner: W,
    cipher: ChaCha20Poly1305,
    counter: u64,
}

impl<W: Write> SecureWriter<W> {
    /// Encrypt and write one message. Does not flush.
    pub fn send<T: Serialize>(&mut self, msg: &T) -> io::Result<()> {
        let mut bytes = postcard::to_allocvec(msg).map_err(io::Error::other)?;
        if bytes.len() > MAX_MESSAGE_BYTES {
            return Err(io::Error::other("message too large"));
        }
        let len = ((bytes.len() + TAG_LEN) as u32).to_le_bytes();
        let nonce = next_nonce(&mut self.counter)?;
        let tag = self
            .cipher
            .encrypt_inout_detached(&nonce, &len, bytes.as_mut_slice().into())
            .map_err(|_| io::Error::other("encryption failed"))?;
        self.inner.write_all(&len)?;
        self.inner.write_all(&bytes)?;
        self.inner.write_all(&tag)
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }

    pub fn get_ref(&self) -> &W {
        &self.inner
    }
}

/// Receives messages sent by a [`SecureWriter`].
pub struct SecureReader<R: Read> {
    inner: R,
    cipher: ChaCha20Poly1305,
    counter: u64,
    buf: Vec<u8>,
}

impl<R: Read> SecureReader<R> {
    /// Read, authenticate and decrypt one message.
    pub fn recv<T: DeserializeOwned>(&mut self) -> io::Result<T> {
        let mut len = [0u8; 4];
        self.inner.read_exact(&mut len)?;
        let n = u32::from_le_bytes(len) as usize;
        if !(TAG_LEN..=MAX_MESSAGE_BYTES + TAG_LEN).contains(&n) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("peer sent a {n}-byte message")));
        }
        self.buf.resize(n, 0);
        self.inner.read_exact(&mut self.buf)?;
        let nonce = next_nonce(&mut self.counter)?;
        let (body, tag) = self.buf.split_at_mut(n - TAG_LEN);
        let tag = Tag::try_from(&*tag).expect("tag is 16 bytes");
        self.cipher.decrypt_inout_detached(&nonce, &len, body.into(), &tag).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "a message failed its integrity check (corrupted or tampered with)")
        })?;
        postcard::from_bytes(body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    /// Bytes the last message took on the wire.
    pub fn last_len(&self) -> usize {
        4 + self.buf.len()
    }

    /// What the messages are read from: to set a socket's timeout, say.
    pub fn get_ref(&self) -> &R {
        &self.inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(host_password: &str, viewer_password: &str) -> (SessionKeys, SessionKeys) {
        let (host, host_msg) = KeyExchange::start(Role::Host, host_password);
        let (viewer, viewer_msg) = KeyExchange::start(Role::Viewer, viewer_password);
        (host.finish(&viewer_msg).unwrap(), viewer.finish(&host_msg).unwrap())
    }

    #[test]
    fn same_password_proves_both_ways() {
        let (host, viewer) = keys("correct horse", "correct horse");
        assert!(host.verify_peer_proof(&viewer.proof()));
        assert!(viewer.verify_peer_proof(&host.proof()));
        assert_ne!(host.proof(), viewer.proof(), "a proof must not be reflected back");
        assert!(!host.verify_peer_proof(&host.proof()));
    }

    #[test]
    fn wrong_password_fails_both_ways() {
        let (host, viewer) = keys("correct horse", "battery staple");
        assert!(!host.verify_peer_proof(&viewer.proof()));
        assert!(!viewer.verify_peer_proof(&host.proof()));
    }

    #[test]
    fn every_exchange_is_fresh() {
        let (_, a) = KeyExchange::start(Role::Host, "pw");
        let (_, b) = KeyExchange::start(Role::Host, "pw");
        assert_ne!(a, b);
    }

    #[test]
    fn invalid_points_are_rejected() {
        // About half of all y coordinates have no point on the curve.
        let rejected = (2u8..40)
            .filter(|&y| {
                let (host, _) = KeyExchange::start(Role::Host, "pw");
                let mut msg = [0u8; 32];
                msg[0] = y;
                host.finish(&msg).is_err()
            })
            .count();
        assert!(rejected > 5, "only {rejected} invalid encodings were rejected");
    }

    /// Viewer-to-host channel over an in-memory "wire".
    fn channel() -> (SecureWriter<Vec<u8>>, SessionKeys) {
        let (host, viewer) = keys("pw", "pw");
        let (_, writer) = viewer.into_channel(io::empty(), Vec::new());
        (writer, host)
    }

    fn reader(host: SessionKeys, wire: &[u8]) -> SecureReader<&[u8]> {
        host.into_channel(wire, io::sink()).0
    }

    #[test]
    fn messages_arrive_encrypted_and_in_order() {
        let (mut writer, host) = channel();
        writer.send(&"secret clipboard text".to_string()).unwrap();
        writer.send(&42u64).unwrap();
        let wire = writer.get_ref().clone();
        assert!(!wire.windows(6).any(|w| w == b"secret"), "plaintext must not appear on the wire");

        let mut r = reader(host, &wire);
        assert_eq!(r.recv::<String>().unwrap(), "secret clipboard text");
        assert_eq!(r.recv::<u64>().unwrap(), 42);
    }

    #[test]
    fn tampering_is_detected() {
        let (mut writer, host) = channel();
        writer.send(&"hello".to_string()).unwrap();
        let mut wire = writer.get_ref().clone();
        wire[6] ^= 1;
        let err = reader(host, &wire).recv::<String>().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn replayed_and_dropped_messages_are_rejected() {
        let (mut writer, host) = channel();
        writer.send(&1u32).unwrap();
        let one = writer.get_ref().clone();
        writer.send(&2u32).unwrap();
        let two = writer.get_ref()[one.len()..].to_vec();

        let replayed = [one.as_slice(), one.as_slice()].concat();
        let mut r = reader(host.clone(), &replayed);
        assert_eq!(r.recv::<u32>().unwrap(), 1);
        assert!(r.recv::<u32>().is_err(), "a replayed message must not open");

        assert!(reader(host, &two).recv::<u32>().is_err(), "a message after a dropped one must not open");
    }

    #[test]
    fn keys_are_per_direction_and_per_session() {
        let (host, viewer) = keys("pw", "pw");
        let (_, mut writer) = viewer.clone().into_channel(io::empty(), Vec::new());
        writer.send(&7u8).unwrap();
        let wire = writer.get_ref().clone();

        assert!(reader(viewer, &wire).recv::<u8>().is_err(), "the sender's receive key must not open it");
        let (other_session_host, _) = keys("pw", "pw");
        assert!(reader(other_session_host, &wire).recv::<u8>().is_err(), "another session must not open it");
        assert_eq!(reader(host, &wire).recv::<u8>().unwrap(), 7);
    }
}
