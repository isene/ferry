//! The cipher. Files are sealed on the device with a key the relay never
//! sees; the relay stores and forwards sealed bytes and opaque names.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::path::Path;

type HmacSha = Hmac<Sha256>;

pub struct Key {
    enc: [u8; 32],
    mac: [u8; 32],
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::getrandom(&mut b).expect("no random numbers from the system");
    b
}

fn mac_of(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut m = <HmacSha as Mac>::new_from_slice(key).expect("any key length works");
    for p in parts {
        m.update(p);
    }
    m.finalize().into_bytes().into()
}

impl Key {
    fn from_master(master: &[u8; 32]) -> Key {
        Key {
            enc: mac_of(master, &[b"ferry enc"]),
            mac: mac_of(master, &[b"ferry mac"]),
        }
    }

    /// A new random key, written as 64 hex characters.
    pub fn generate() -> Master {
        Master(random::<32>())
    }

    pub fn load(path: &Path) -> Result<Key, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Key::from_hex(&text).ok_or(format!("{}: not a ferry key", path.display()))
    }

    pub fn from_hex(s: &str) -> Option<Key> {
        let b: [u8; 32] = unhex(s)?.try_into().ok()?;
        Some(Key::from_master(&b))
    }

    fn short(&self, parts: &[&[u8]]) -> String {
        hex(&mac_of(&self.mac, parts)[..16])
    }

    /// The relay's name for a folder.
    pub fn folder_id(&self, name: &str) -> String {
        self.short(&[b"folder\0", name.as_bytes()])
    }

    /// The relay's name for a file: the same path in the same folder
    /// always gives the same name, and the relay cannot read it back.
    pub fn file_id(&self, folder: &str, path: &str) -> String {
        self.short(&[b"file\0", folder.as_bytes(), b"\0", path.as_bytes()])
    }

    /// A fingerprint of a file's bytes. Two devices with the same bytes
    /// get the same fingerprint, so a file both already have is not sent.
    pub fn data_mac(&self, data: &[u8]) -> String {
        self.short(&[b"data\0", data])
    }

    /// Seal bytes: a random nonce, then the cipher text. `aad` ties the
    /// sealed bytes to one file, so the relay cannot swap two files.
    pub fn seal(&self, aad: &str, plain: &[u8]) -> Vec<u8> {
        let cipher = XChaCha20Poly1305::new((&self.enc).into());
        let nonce = random::<24>();
        let ct = cipher
            .encrypt(XNonce::from_slice(&nonce), Payload { msg: plain, aad: aad.as_bytes() })
            .expect("sealing cannot fail");
        let mut out = Vec::with_capacity(24 + ct.len());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ct);
        out
    }

    pub fn open(&self, aad: &str, sealed: &[u8]) -> Option<Vec<u8>> {
        if sealed.len() < 24 {
            return None;
        }
        let cipher = XChaCha20Poly1305::new((&self.enc).into());
        cipher
            .decrypt(XNonce::from_slice(&sealed[..24]), Payload { msg: &sealed[24..], aad: aad.as_bytes() })
            .ok()
    }
}

/// One folder's own key, made from the key `ferry init` made and the
/// folder's name. A device given only this key opens that folder and no
/// other, so a server can sync the folders it uses and read none else.
pub fn folder_secret(master_hex: &str, name: &str) -> Option<String> {
    let m: [u8; 32] = unhex(master_hex.trim())?.try_into().ok()?;
    Some(hex(&mac_of(&m, &[b"ferry folder\0", name.as_bytes()])))
}

/// The key as made by `ferry init`, before it is split in two.
pub struct Master([u8; 32]);

impl Master {
    pub fn hex(&self) -> String {
        hex(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> Key {
        Key::from_hex(&"ab".repeat(32)).unwrap()
    }

    #[test]
    fn seal_and_open() {
        let k = key();
        let s = k.seal("f1", b"hello");
        assert_eq!(k.open("f1", &s).unwrap(), b"hello");
        assert!(k.open("f2", &s).is_none(), "sealed bytes moved to another file must not open");
        let mut bad = s.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(k.open("f1", &bad).is_none(), "changed bytes must not open");
    }

    #[test]
    fn names_are_stable_and_distinct() {
        let k = key();
        assert_eq!(k.file_id("notes", "a.md"), k.file_id("notes", "a.md"));
        assert_ne!(k.file_id("notes", "a.md"), k.file_id("tasks", "a.md"));
        assert_ne!(k.file_id("notes", "a.md"), k.file_id("notes", "b.md"));
        assert_eq!(k.folder_id("notes").len(), 32);
        let other = Key::from_hex(&"cd".repeat(32)).unwrap();
        assert_ne!(k.data_mac(b"x"), other.data_mac(b"x"));
    }

    #[test]
    fn each_folder_has_its_own_key() {
        let m = "11".repeat(32);
        let a = Key::from_hex(&folder_secret(&m, "notes").unwrap()).unwrap();
        let b = Key::from_hex(&folder_secret(&m, "news").unwrap()).unwrap();
        let sealed = a.seal("x", b"secret");
        assert!(b.open("x", &sealed).is_none());
        assert_eq!(a.open("x", &sealed).unwrap(), b"secret");
        assert_ne!(a.folder_id("notes"), b.folder_id("notes"));
        assert_eq!(folder_secret(&m, "notes"), folder_secret(&m, "notes"));
        assert!(folder_secret("zz", "notes").is_none());
    }

    #[test]
    fn hex_round_trip() {
        assert_eq!(unhex(&hex(&[0, 15, 255])).unwrap(), vec![0, 15, 255]);
        assert!(unhex("abc").is_none());
        assert!(Key::from_hex("zz").is_none());
    }
}
