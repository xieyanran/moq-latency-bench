//! Shared pieces for the probe publisher and subscriber: the frame header
//! that carries the send timestamp, and the wall clock both sides read.
//!
//! Publisher and subscriber run on the same host, so they share one clock
//! and latency is simply `recv_us - send_us`.

use std::time::{SystemTime, UNIX_EPOCH};

/// Marks a probe frame, so a stray object is rejected instead of misread.
pub const MAGIC: [u8; 4] = *b"MQPB";

/// magic (4) + group (8) + object (8) + send_us (8) + kind (1)
pub const HEADER_LEN: usize = 29;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameKind {
    Key,
    Delta,
}

impl FrameKind {
    pub fn as_char(self) -> char {
        match self {
            FrameKind::Key => 'I',
            FrameKind::Delta => 'P',
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameHeader {
    pub group: u64,
    pub object: u64,
    pub send_us: u64,
    pub kind: FrameKind,
}

impl FrameHeader {
    /// Encode the header and pad the frame to `size` bytes.
    pub fn encode(&self, size: usize) -> Vec<u8> {
        let mut buf = Vec::with_capacity(size.max(HEADER_LEN));
        buf.extend_from_slice(&MAGIC);
        buf.extend_from_slice(&self.group.to_be_bytes());
        buf.extend_from_slice(&self.object.to_be_bytes());
        buf.extend_from_slice(&self.send_us.to_be_bytes());
        buf.push(match self.kind {
            FrameKind::Key => 1,
            FrameKind::Delta => 0,
        });
        buf.resize(size.max(HEADER_LEN), 0);
        buf
    }

    pub fn decode(buf: &[u8]) -> anyhow::Result<Self> {
        anyhow::ensure!(buf.len() >= HEADER_LEN, "frame shorter than header");
        anyhow::ensure!(buf[..4] == MAGIC, "not a probe frame");
        let u64_at = |i: usize| u64::from_be_bytes(buf[i..i + 8].try_into().unwrap());
        Ok(Self {
            group: u64_at(4),
            object: u64_at(12),
            send_us: u64_at(20),
            kind: if buf[28] == 1 {
                FrameKind::Key
            } else {
                FrameKind::Delta
            },
        })
    }
}

/// Microseconds since the Unix epoch.
pub fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock before 1970")
        .as_micros() as u64
}

pub fn init_tracing() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,quinn=warn")),
        )
        .init();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_round_trip_and_padding() {
        let h = FrameHeader {
            group: 7,
            object: 29,
            send_us: 1_764_600_000_123_456,
            kind: FrameKind::Key,
        };
        let buf = h.encode(30_000);
        assert_eq!(buf.len(), 30_000);
        assert_eq!(FrameHeader::decode(&buf).unwrap(), h);
    }

    #[test]
    fn rejects_foreign_payload() {
        assert!(FrameHeader::decode(b"2026-12-01 16:00:").is_err());
        assert!(FrameHeader::decode(&[0u8; 10]).is_err());
    }
}
