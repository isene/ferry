//! What device and relay say to each other. Each WebSocket message is a
//! JSON header, then bytes: the length of the header (4 bytes), the
//! header, and for files the sealed bytes.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One change to one file, as the relay records it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Rec {
    /// The folder's change counter when this was recorded.
    pub seq: u64,
    pub file: String,
    pub version: u64,
    pub deleted: bool,
    pub hmac: String,
    pub size: u64,
    pub device: String,
    pub time: u64,
}

pub fn pack(h: &Value, payload: &[u8]) -> Vec<u8> {
    let head = h.to_string();
    let mut out = Vec::with_capacity(4 + head.len() + payload.len());
    out.extend_from_slice(&(head.len() as u32).to_be_bytes());
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn unpack(b: &[u8]) -> Option<(Value, &[u8])> {
    let n = u32::from_be_bytes(b.get(..4)?.try_into().ok()?) as usize;
    let head = b.get(4..4 + n)?;
    let v: Value = serde_json::from_slice(head).ok()?;
    Some((v, &b[4 + n..]))
}

pub fn s<'a>(h: &'a Value, k: &str) -> &'a str {
    h.get(k).and_then(Value::as_str).unwrap_or("")
}

pub fn n(h: &Value, k: &str) -> u64 {
    h.get(k).and_then(Value::as_u64).unwrap_or(0)
}

pub fn rec(h: &Value, k: &str) -> Option<Rec> {
    serde_json::from_value(h.get(k)?.clone()).ok()
}

/// A relay name for a folder or file: 32 hex characters, nothing else,
/// so it is safe as a file name on the relay.
pub fn good_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// Inside a sealed file: the path, the time it was last changed (in
/// nanoseconds) and its permission bits, then the bytes.
#[derive(Serialize, Deserialize)]
pub struct Head {
    pub path: String,
    pub mtime: i64,
    pub mode: u32,
}

pub fn plain(head: &Head, data: &[u8]) -> Vec<u8> {
    pack(&serde_json::to_value(head).expect("a head is always JSON"), data)
}

pub fn split_plain(b: &[u8]) -> Option<(Head, &[u8])> {
    let (v, data) = unpack(b)?;
    Some((serde_json::from_value(v).ok()?, data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pack_round_trip() {
        let b = pack(&json!({"t": "put", "base": 3}), b"xyz");
        let (h, p) = unpack(&b).unwrap();
        assert_eq!(s(&h, "t"), "put");
        assert_eq!(n(&h, "base"), 3);
        assert_eq!(p, b"xyz");
        assert!(unpack(&b[..5]).is_none());
    }

    #[test]
    fn ids_are_checked() {
        assert!(good_id(&"0a".repeat(16)));
        assert!(!good_id("../../etc"));
        assert!(!good_id(&"0A".repeat(16)));
    }

    #[test]
    fn plain_round_trip() {
        let b = plain(&Head { path: "a/b.md".into(), mtime: 5, mode: 0o644 }, b"text");
        let (h, d) = split_plain(&b).unwrap();
        assert_eq!((h.path.as_str(), h.mtime, h.mode, d), ("a/b.md", 5, 0o644, &b"text"[..]));
    }
}
