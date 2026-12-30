//! Cuts MAVLink frames out of a byte stream (TCP, serial), where reads split and join frames anywhere.

use crate::frame::{Crc, STX_V1, STX_V2, parse_one};

/// A frame is at most 280 bytes (v2, 255 payload, signed); more than this buffered without one is noise.
const MAX_PENDING: usize = 4096;
/// Frames read together go on as datagrams up to this size, safely under an Ethernet MTU.
pub const DATAGRAM_MAX: usize = 1200;
/// How long a frame with an unknown message id waits for the next byte before it goes on anyway.
pub const UNKNOWN_WAIT: std::time::Duration = std::time::Duration::from_millis(50);

#[derive(Default)]
pub struct Deframer {
    pending: Vec<u8>,
    /// Bytes dropped that weren't part of a frame, and frames dropped for a bad CRC.
    pub skipped: u64,
}

impl Deframer {
    /// Adds what was read and returns the frames now complete, packed into datagrams of whole frames.
    pub fn push(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        self.pending.extend_from_slice(data);
        self.cut(false)
    }

    /// True while a frame with an unknown message id ends the buffer: call [`Self::flush`] if nothing more
    /// arrives within [`UNKNOWN_WAIT`].
    pub fn waiting(&self) -> bool {
        self.pending.first().is_some_and(|&b| b == STX_V1 || b == STX_V2)
            && parse_one(&self.pending).is_some_and(|f| f.crc == Crc::Unknown && f.bytes.len() == self.pending.len())
    }

    /// Lets a waiting frame with an unknown message id go on: nothing followed it, so nothing can be inside it.
    pub fn flush(&mut self) -> Vec<Vec<u8>> {
        self.cut(true)
    }

    fn cut(&mut self, at_end: bool) -> Vec<Vec<u8>> {
        let mut out: Vec<Vec<u8>> = Vec::new();
        let mut i = 0;
        while i < self.pending.len() {
            let b = self.pending[i];
            if b != STX_V1 && b != STX_V2 {
                i += 1;
                self.skipped += 1;
                continue;
            }
            let Some(f) = parse_one(&self.pending[i..]) else {
                break; // cut short: wait for the rest
            };
            let n = f.bytes.len();
            let take = match f.crc {
                Crc::Valid => true,
                // a start byte inside noise: resync on the next one
                Crc::Invalid => false,
                // Nothing can check it, and a start byte in noise with a junk length looks just like it. Take it
                // only when another frame starts right after it; otherwise it would swallow good frames.
                Crc::Unknown => match self.pending.get(i + n) {
                    Some(&next) => next == STX_V1 || next == STX_V2,
                    None if at_end => true,
                    None => break, // wait for the next byte, or flush
                },
            };
            if !take {
                i += 1;
                self.skipped += 1;
                continue;
            }
            match out.last_mut() {
                Some(d) if d.len() + n <= DATAGRAM_MAX => d.extend_from_slice(&self.pending[i..i + n]),
                _ => out.push(self.pending[i..i + n].to_vec()),
            }
            i += n;
        }
        self.pending.drain(..i);
        if self.pending.len() > MAX_PENDING {
            self.skipped += self.pending.len() as u64;
            self.pending.clear();
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::testutil::{heartbeat, v2};

    #[test]
    fn joins_frames_split_across_reads() {
        let hb = heartbeat(1, 1, 1, 2, 3);
        let mut d = Deframer::default();
        assert!(d.push(&hb[..5]).is_empty());
        assert!(d.push(&hb[5..12]).is_empty());
        assert_eq!(d.push(&hb[12..]), [hb]);
    }

    #[test]
    fn packs_frames_read_together_into_one_datagram() {
        let (a, b) = (heartbeat(1, 1, 1, 2, 3), heartbeat(2, 1, 1, 2, 3));
        let mut d = Deframer::default();
        assert_eq!(d.push(&[a.clone(), b.clone()].concat()), [[a, b].concat()]);
    }

    #[test]
    fn keeps_datagrams_under_the_mtu() {
        let big = v2(0, 1, 1, 60_000, &[7; 250]);
        let mut d = Deframer::default();
        let mut out = d.push(&big.repeat(10));
        out.extend(d.flush());
        assert!(out.len() > 1);
        assert!(out.iter().all(|g| g.len() <= DATAGRAM_MAX));
        assert_eq!(out.concat(), big.repeat(10));
    }

    #[test]
    fn skips_noise_and_bad_frames_and_resyncs() {
        let hb = heartbeat(4, 1, 1, 2, 3);
        let mut bad = heartbeat(3, 1, 1, 2, 3);
        bad[12] ^= 0xFF;
        let mut d = Deframer::default();
        let out = d.push(&[&[0x00, 0x42][..], &bad, &hb].concat());
        assert_eq!(out, [hb]);
        assert!(d.skipped > 2);
    }

    #[test]
    fn unknown_message_passes_when_a_frame_follows() {
        let (f, hb) = (v2(0, 1, 1, 60_000, &[1, 2, 3]), heartbeat(1, 1, 1, 2, 3));
        assert_eq!(Deframer::default().push(&[f.clone(), hb.clone()].concat()), [[f, hb].concat()]);
    }

    #[test]
    fn unknown_message_last_waits_for_the_next_byte() {
        let (f, hb) = (v2(0, 1, 1, 60_000, &[1, 2, 3]), heartbeat(1, 1, 1, 2, 3));
        let mut d = Deframer::default();
        assert!(d.push(&f).is_empty());
        assert!(d.waiting());
        assert_eq!(d.push(&hb), [[f, hb].concat()]);
        assert!(!d.waiting());
    }

    #[test]
    fn unknown_message_last_goes_on_when_flushed() {
        let f = v2(0, 1, 1, 60_000, &[1, 2, 3]);
        let mut d = Deframer::default();
        assert!(d.push(&f).is_empty());
        assert_eq!(d.flush(), [f]);
        assert!(!d.waiting());
        assert_eq!(d.skipped, 0);
    }

    #[test]
    fn noise_that_looks_like_an_unknown_message_does_not_swallow_frames() {
        // a start byte in noise: unknown id 0x0A0B0C, and a length that covers the heartbeats behind it
        let noise = [STX_V2, 30, 0, 0, 9, 9, 9, 0x0C, 0x0B, 0x0A];
        let hbs: Vec<u8> = (1..=4).flat_map(|s| heartbeat(s, 1, 1, 2, 3)).collect();
        let mut d = Deframer::default();
        let mut out = d.push(&[&noise[..], &hbs].concat());
        out.extend(d.flush());
        assert_eq!(out, [hbs]);
    }

    #[test]
    fn gives_up_on_endless_noise() {
        let mut d = Deframer::default();
        // a start byte with a length that never arrives, followed by a lot of nothing
        d.push(&[STX_V2, 255]);
        d.push(&[0u8; MAX_PENDING]);
        assert!(d.pending.is_empty());
        assert_eq!(d.push(&heartbeat(1, 1, 1, 2, 3)).len(), 1);
    }
}
