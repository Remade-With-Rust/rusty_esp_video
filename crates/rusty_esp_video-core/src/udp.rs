//! Raw datagram framing — the Pi-hub UDP recipe, made precise.
//!
//! A packet is split into MTU-sized datagrams, each with a 24-byte header:
//!
//! ```text
//! "JNS1"  magic (4)
//! seq      u32  per-packet sequence (all fragments of a packet share it)
//! ts_us    u64  capture timestamp, device monotonic microseconds
//! total    u32  total packet length
//! offset   u32  this fragment's offset
//! codec    u8   Codec::tag
//! flags    u8   bit0 key frame
//! reserved u16
//! ```
//!
//! [`Reassembler`] on the receiving side rebuilds one packet at a time into a
//! caller buffer and reports gaps instead of guessing.

use rusty_esp_core::error::{Error, Result};
use rusty_esp_core::pcm::{PcmFormat, SampleFormat};
use rusty_esp_core::time::Micros;

use crate::packet::{Codec, MediaPacket};

/// Header length.
pub const HEADER_LEN: usize = 28;

const MAGIC: &[u8; 4] = b"JNS1";

/// Splits packets into datagrams.
#[derive(Debug, Clone)]
pub struct Framer {
    mtu: usize,
    seq: u32,
}

impl Framer {
    /// A framer for datagrams of at most `mtu` bytes (header included).
    pub fn new(mtu: usize) -> Result<Self> {
        if mtu <= HEADER_LEN {
            return Err(Error::InvalidFormat);
        }
        Ok(Framer { mtu, seq: 0 })
    }

    /// Emit every datagram of `packet` through `emit`, using `scratch` (at
    /// least `mtu` bytes) to assemble each one. Returns the datagram count.
    pub fn frame(
        &mut self,
        packet: &MediaPacket<'_>,
        scratch: &mut [u8],
        mut emit: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<usize> {
        if scratch.len() < self.mtu {
            return Err(Error::BufferTooSmall { needed: self.mtu });
        }
        let total = u32::try_from(packet.len()).map_err(|_| Error::InvalidFormat)?;
        let payload_max = self.mtu - HEADER_LEN;
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        // Every datagram of the packet carries the same header but for the
        // fragment's offset: written once, it stays in `scratch`. The fields are
        // stored byte by byte: a slice copy of four can become a call.
        let h = &mut scratch[..HEADER_LEN];
        [h[0], h[1], h[2], h[3]] = *MAGIC;
        [h[4], h[5], h[6], h[7]] = seq.to_be_bytes();
        [h[8], h[9], h[10], h[11], h[12], h[13], h[14], h[15]] = packet.timestamp.0.to_be_bytes();
        [h[16], h[17], h[18], h[19]] = total.to_be_bytes();
        h[24] = packet.codec.tag();
        h[25] = u8::from(packet.key);
        [h[26], h[27]] = [0, 0];
        let mut left = packet.data;
        let mut count = 0usize;
        loop {
            let (now, rest) = left.split_at(left.len().min(payload_max));
            let offset = (packet.len() - left.len()) as u32;
            let at = &mut scratch[20..24];
            [at[0], at[1], at[2], at[3]] = offset.to_be_bytes();
            let datagram = &mut scratch[..HEADER_LEN + now.len()];
            datagram[HEADER_LEN..].copy_from_slice(now);
            emit(datagram)?;
            count += 1;
            left = rest;
            if left.is_empty() {
                break;
            }
        }
        Ok(count)
    }
}

/// A parsed datagram header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// Packet sequence.
    pub seq: u32,
    /// Capture timestamp.
    pub timestamp: Micros,
    /// Total packet length.
    pub total: u32,
    /// Fragment offset.
    pub offset: u32,
    /// Codec tag.
    pub codec: u8,
    /// Key-frame flag.
    pub key: bool,
}

impl Header {
    /// Parse a datagram's header.
    pub fn parse(datagram: &[u8]) -> Result<Self> {
        if datagram.len() < HEADER_LEN || &datagram[0..4] != MAGIC {
            return Err(Error::InvalidFormat);
        }
        let d = datagram;
        let u32_at = |i: usize| u32::from_be_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]);
        let ts = u64::from_be_bytes([d[8], d[9], d[10], d[11], d[12], d[13], d[14], d[15]]);
        Ok(Header {
            seq: u32_at(4),
            timestamp: Micros(ts),
            total: u32_at(16),
            offset: u32_at(20),
            codec: d[24],
            key: d[25] & 1 == 1,
        })
    }

    /// The codec, when the tag is known.
    #[must_use]
    pub fn codec(&self) -> Option<Codec> {
        match self.codec {
            1 => Some(Codec::Jpeg),
            2 => Some(Codec::H264),
            // PCM parameters are not carried by the tag; callers know their format.
            3 => Some(Codec::Pcm(PcmFormat {
                sample_rate_hz: 16_000,
                channels: 1,
                sample: SampleFormat::I16,
            })),
            _ => None,
        }
    }
}

/// What the reassembler says after each datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reassembly {
    /// More fragments of the current packet are expected.
    Partial,
    /// The packet is complete; its bytes are in the buffer.
    Complete(Header),
    /// A new packet started before the previous one completed; the previous
    /// one was dropped. The new fragment has been accepted.
    Gap {
        /// Sequence of the packet that was lost.
        lost_seq: u32,
    },
}

/// The byte ranges of a packet that have arrived: apart, and in order.
///
/// In-order fragments keep it at one range. A fragment that comes twice, or
/// that would leave more than [`Arrived::MAX`] ranges with holes between
/// them, is not taken.
#[derive(Debug)]
struct Arrived {
    ranges: [(u32, u32); Arrived::MAX],
    n: usize,
}

impl Arrived {
    const MAX: usize = 16;

    /// Take `start..end`; false when it is not taken.
    fn add(&mut self, start: u32, end: u32) -> bool {
        // in order: right behind the last range, and nothing stands after it
        if let Some(last) = self.ranges[..self.n].last_mut() {
            if last.1 == start {
                last.1 = end;
                return true;
            }
        }
        let held = &self.ranges[..self.n];
        // the first range that ends at or after `start`
        let i = held.iter().position(|r| r.1 >= start).unwrap_or(self.n);
        let joins_left = i < self.n && held[i].1 == start;
        let after = i + usize::from(joins_left);
        if after < self.n && held[after].0 < end {
            return false; // some of it is here already
        }
        let joins_right = after < self.n && held[after].0 == end;
        match (joins_left, joins_right) {
            (true, true) => {
                self.ranges[i].1 = held[after].1;
                self.ranges.copy_within(after + 1..self.n, after);
                self.n -= 1;
            }
            (true, false) => self.ranges[i].1 = end,
            (false, true) => self.ranges[after].0 = start,
            (false, false) => {
                if self.n == Self::MAX {
                    return false;
                }
                self.ranges.copy_within(i..self.n, i + 1);
                self.ranges[i] = (start, end);
                self.n += 1;
            }
        }
        true
    }

    /// Whether the whole of a `total`-byte packet is here.
    fn is_whole(&self, total: u32) -> bool {
        total == 0 || (self.n == 1 && self.ranges[0] == (0, total))
    }
}

/// Rebuilds one packet at a time into a caller buffer.
#[derive(Debug)]
pub struct Reassembler<'m> {
    buf: &'m mut [u8],
    current: Option<Header>,
    arrived: Arrived,
    /// The last packet completed: a datagram of it that comes again is late,
    /// and starts nothing.
    done: Option<(u32, Micros, u32)>,
    /// Packets completed.
    pub complete: u64,
    /// Packets abandoned because a newer one started.
    pub lost: u64,
}

impl<'m> Reassembler<'m> {
    /// A reassembler over `buf`; packets larger than it are refused.
    pub fn new(buf: &'m mut [u8]) -> Self {
        Reassembler {
            buf,
            current: None,
            arrived: Arrived {
                ranges: [(0, 0); Arrived::MAX],
                n: 0,
            },
            done: None,
            complete: 0,
            lost: 0,
        }
    }

    /// Feed one datagram.
    pub fn push(&mut self, datagram: &[u8]) -> Result<Reassembly> {
        let h = Header::parse(datagram)?;
        let payload = &datagram[HEADER_LEN..];
        let total = h.total as usize;
        if total > self.buf.len() {
            return Err(Error::BufferTooSmall { needed: total });
        }
        let end = h.offset as usize + payload.len();
        if end > total {
            return Err(Error::InvalidFormat);
        }
        if self.done == Some((h.seq, h.timestamp, h.total)) {
            return Ok(Reassembly::Partial);
        }
        let mut gap = None;
        match self.current {
            Some(cur) if cur.seq == h.seq => {}
            Some(cur) => {
                self.lost += 1;
                gap = Some(cur.seq);
                self.current = Some(h);
                self.arrived.n = 0;
            }
            None => {
                self.current = Some(h);
                self.arrived.n = 0;
            }
        }
        if !payload.is_empty() && self.arrived.add(h.offset, end as u32) {
            self.buf[h.offset as usize..end].copy_from_slice(payload);
        }
        if self.arrived.is_whole(h.total) {
            self.current = None;
            self.done = Some((h.seq, h.timestamp, h.total));
            self.complete += 1;
            return Ok(Reassembly::Complete(h));
        }
        Ok(gap.map_or(Reassembly::Partial, |lost_seq| Reassembly::Gap { lost_seq }))
    }

    /// The bytes of the last completed packet (valid right after `Complete`).
    #[must_use]
    pub fn packet(&self, header: &Header) -> &[u8] {
        &self.buf[..header.total as usize]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_and_reassemble_round_trip() {
        let data: std::vec::Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        let pkt = MediaPacket::new(Codec::Jpeg, true, Micros::from_millis(42), &data);
        let mut framer = Framer::new(300).unwrap();
        let mut scratch = [0u8; 300];
        let mut datagrams: std::vec::Vec<std::vec::Vec<u8>> = std::vec::Vec::new();
        let n = framer
            .frame(&pkt, &mut scratch, |d| {
                datagrams.push(d.to_vec());
                Ok(())
            })
            .unwrap();
        assert_eq!(n, 4); // 272 payload bytes each: 272*3 + 184
        assert_eq!(datagrams.len(), 4);
        let mut buf = [0u8; 2048];
        let mut r = Reassembler::new(&mut buf);
        for d in &datagrams[..3] {
            assert_eq!(r.push(d).unwrap(), Reassembly::Partial);
        }
        let done = r.push(&datagrams[3]).unwrap();
        let Reassembly::Complete(h) = done else {
            panic!("expected completion")
        };
        assert_eq!(h.seq, 0);
        assert_eq!(h.timestamp.as_millis(), 42);
        assert!(h.key);
        assert_eq!(h.codec(), Some(Codec::Jpeg));
        assert_eq!(r.packet(&h), &data[..]);
        assert_eq!(r.complete, 1);
    }

    fn datagrams_of(framer: &mut Framer, len: usize, us: u64) -> std::vec::Vec<std::vec::Vec<u8>> {
        let data: std::vec::Vec<u8> = (0..len).map(|i| (i % 251) as u8 ^ us as u8).collect();
        let mut scratch = [0u8; 128];
        let mut out = std::vec::Vec::new();
        framer
            .frame(
                &MediaPacket::new(Codec::Jpeg, true, Micros(us), &data),
                &mut scratch,
                |d| {
                    out.push(d.to_vec());
                    Ok(())
                },
            )
            .unwrap();
        out
    }

    #[test]
    fn a_fragment_that_comes_twice_does_not_stand_in_for_a_lost_one() {
        let mut framer = Framer::new(128).unwrap();
        let a = datagrams_of(&mut framer, 400, 7); // four of 100
        let b = datagrams_of(&mut framer, 100, 9);
        assert_eq!((a.len(), b.len()), (4, 1));
        let mut buf = [0u8; 512];
        let mut r = Reassembler::new(&mut buf);
        for k in [0, 1, 1, 3] {
            assert_eq!(r.push(&a[k]), Ok(Reassembly::Partial), "fragment {k}");
        }
        let Ok(Reassembly::Complete(h)) = r.push(&a[2]) else {
            panic!("all four are here");
        };
        assert!(
            r.packet(&h)
                .iter()
                .enumerate()
                .all(|(i, &x)| x == (i % 251) as u8 ^ 7)
        );
        // and one that comes again after its packet starts nothing
        assert_eq!(r.push(&a[3]), Ok(Reassembly::Partial));
        assert!(matches!(r.push(&b[0]), Ok(Reassembly::Complete(_))));
        assert_eq!((r.complete, r.lost), (2, 0));
    }

    #[test]
    fn fragments_in_any_order_make_the_packet_once() {
        let mut x = 0x1234_5677u32;
        let mut below = |n: usize| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (x >> 16) as usize % n
        };
        let mut framer = Framer::new(128).unwrap();
        let mut buf = [0u8; 4096];
        let mut r = Reassembler::new(&mut buf);
        for round in 0..2000u64 {
            let len = below(1500);
            let mut d = datagrams_of(&mut framer, len, round);
            for _ in 0..below(4) {
                let again = d[below(d.len())].clone();
                d.push(again);
            }
            for i in (1..d.len()).rev() {
                d.swap(i, below(i + 1));
            }
            let mut done = 0;
            for one in &d {
                if let Reassembly::Complete(h) = r.push(one).unwrap() {
                    done += 1;
                    assert_eq!(r.packet(&h).len(), len);
                    let whole = r.packet(&h).iter().enumerate();
                    assert!(
                        whole
                            .into_iter()
                            .all(|(i, &x)| x == (i % 251) as u8 ^ round as u8)
                    );
                }
            }
            assert_eq!(done, 1, "round {round}, {len} bytes");
        }
        assert_eq!((r.complete, r.lost), (2000, 0));
    }

    #[test]
    fn every_datagram_carries_the_whole_header() {
        // the header written field by field for each datagram: the oracle
        for (mtu, len) in [
            (29usize, 0usize),
            (29, 1),
            (29, 40),
            (300, 271),
            (300, 272),
            (300, 273),
            (300, 544),
            (1200, 70_000),
        ] {
            let data: std::vec::Vec<u8> = (0..len).map(|i| ((i * 31) >> 3) as u8).collect();
            for (key, codec) in [(true, Codec::Jpeg), (false, Codec::H264)] {
                let at = Micros(0x0123_4567_89AB_CDEF);
                let pkt = MediaPacket::new(codec, key, at, &data);
                let mut framer = Framer::new(mtu).unwrap();
                framer.seq = u32::MAX;
                let mut scratch = std::vec![0x5Au8; mtu + 3];
                for seq in [u32::MAX, 0] {
                    let mut want = std::vec::Vec::new();
                    let mut offset = 0usize;
                    loop {
                        let take = (len - offset).min(mtu - HEADER_LEN);
                        let mut d = std::vec::Vec::from(*MAGIC);
                        d.extend(seq.to_be_bytes());
                        d.extend(at.0.to_be_bytes());
                        d.extend((len as u32).to_be_bytes());
                        d.extend((offset as u32).to_be_bytes());
                        d.extend([codec.tag(), u8::from(key), 0, 0]);
                        d.extend(&data[offset..offset + take]);
                        want.push(d);
                        offset += take;
                        if offset >= len {
                            break;
                        }
                    }
                    let mut got = std::vec::Vec::new();
                    let n = framer
                        .frame(&pkt, &mut scratch, |d| {
                            got.push(d.to_vec());
                            Ok(())
                        })
                        .unwrap();
                    assert_eq!(n, want.len());
                    assert!(got == want, "mtu {mtu} len {len} seq {seq}");
                }
            }
        }
    }

    #[test]
    fn gap_is_reported_and_bad_headers_refused() {
        let a = [1u8; 500];
        let b = [2u8; 500];
        let mut framer = Framer::new(300).unwrap();
        let mut scratch = [0u8; 300];
        let mut ds = std::vec::Vec::new();
        for (i, d) in [&a, &b].iter().enumerate() {
            let pkt = MediaPacket::new(Codec::H264, i == 0, Micros::ZERO, *d);
            framer
                .frame(&pkt, &mut scratch, |x| {
                    ds.push(x.to_vec());
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(ds.len(), 4);
        let mut buf = [0u8; 1024];
        let mut r = Reassembler::new(&mut buf);
        assert_eq!(r.push(&ds[0]).unwrap(), Reassembly::Partial); // a, first half
        // lose ds[1]; b arrives
        assert_eq!(r.push(&ds[2]).unwrap(), Reassembly::Gap { lost_seq: 0 });
        assert!(matches!(r.push(&ds[3]).unwrap(), Reassembly::Complete(h) if h.seq == 1));
        assert_eq!((r.lost, r.complete), (1, 1));
        assert_eq!(Header::parse(b"nope"), Err(Error::InvalidFormat));
        assert_eq!(Framer::new(HEADER_LEN).err(), Some(Error::InvalidFormat));
        let mut small = [0u8; 10];
        let mut r2 = Reassembler::new(&mut small);
        assert!(matches!(
            r2.push(&ds[0]),
            Err(Error::BufferTooSmall { needed: 500 })
        ));
    }
}
