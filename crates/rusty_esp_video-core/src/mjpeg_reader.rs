//! The receiving side of [`crate::mjpeg_http`]: a streaming parser for a
//! `multipart/x-mixed-replace` JPEG stream over a caller-owned buffer.
//!
//! This is what the Pi hub, the host recorder and the mesh bridge use to take
//! a device's stream apart again. It never allocates: bytes are pushed into
//! the reader's buffer, complete parts are reported as ranges, and the caller
//! releases them when done.

use rusty_esp_core::error::{Error, Result};
use rusty_esp_core::time::Micros;

use crate::http::blank_line;

/// Longest boundary token accepted (RFC 2046 allows 70).
pub const MAX_BOUNDARY_LEN: usize = 70;

/// A complete part sitting in the reader's buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartInfo {
    start: usize,
    end: usize,
    /// The part's `X-Timestamp`, when present.
    pub timestamp: Option<Micros>,
    /// Bytes consumed by this part including its headers and trailing CRLF.
    consumed: usize,
}

impl PartInfo {
    /// Length of the part's body.
    #[must_use]
    pub fn len(&self) -> usize {
        self.end - self.start
    }

    /// True when the body is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Nothing seen yet: decide whether a response head is present.
    Start,
    /// Inside the HTTP response head.
    Head,
    /// Between parts.
    Parts,
    /// The stream ended (`--boundary--`).
    Done,
}

/// A streaming multipart reader.
#[derive(Debug)]
pub struct Reader<'m> {
    buf: &'m mut [u8],
    /// Where the bytes not yet released begin. They are moved to the front
    /// of the buffer only when the part they begin would not fit behind
    /// them ([`Self::make_room`]), not at every release: a chunk with several
    /// parts in it moved all that followed each of them.
    at: usize,
    /// How many there are.
    len: usize,
    /// The largest push so far: the last one of a part may bring this much
    /// of the next.
    chunk: usize,
    state: State,
    boundary: [u8; MAX_BOUNDARY_LEN],
    boundary_len: usize,
    /// The part at the front of the buffer, once its headers have been read:
    /// it is whole when `consumed` bytes are here, and reading the headers
    /// again, before or then, can only say the same.
    front: Option<PartInfo>,
    /// Parts returned so far.
    pub parts: u64,
}

/// The first `needle` in `hay`. Its first byte is looked for, and the rest
/// compared only behind it: comparing the whole at every position called
/// `memcmp` once per byte of the headers.
fn find<const N: usize>(hay: &[u8], needle: &[u8; N]) -> Option<usize> {
    let (&first, rest) = needle.split_first()?;
    hay.windows(N)
        .position(|w| w[0] == first && w[1..] == *rest)
}

impl<'m> Reader<'m> {
    /// A reader over `buf`, which must hold at least one whole part (headers
    /// plus the largest JPEG expected).
    pub fn new(buf: &'m mut [u8]) -> Self {
        Reader {
            buf,
            at: 0,
            len: 0,
            chunk: 0,
            state: State::Start,
            boundary: [0; MAX_BOUNDARY_LEN],
            boundary_len: 0,
            front: None,
            parts: 0,
        }
    }

    /// Append received bytes.
    pub fn push(&mut self, bytes: &[u8]) -> Result<()> {
        let end = self.len + bytes.len();
        if end > self.buf.len() {
            return Err(Error::BufferTooSmall { needed: end });
        }
        self.chunk = self.chunk.max(bytes.len());
        if self.at + end > self.buf.len() {
            self.close_up(end);
        }
        self.buf[self.at + self.len..self.at + end].copy_from_slice(bytes);
        self.len = end;
        Ok(())
    }

    /// Move the bytes not yet released to the front of the buffer, where
    /// `need` bytes must fit. They keep their place within sixteen when there
    /// is room for that: reads come in whole words mostly, so once the bytes
    /// lie as the reads do every copy goes by words, and a move to the very
    /// front would end that until the next one.
    fn close_up(&mut self, need: usize) {
        let mut to = self.at % 16;
        if to + need > self.buf.len() {
            to = 0;
        }
        if to != self.at {
            self.buf.copy_within(self.at..self.at + self.len, to);
            self.at = to;
        }
    }

    /// Move them now if the part they begin, `whole` bytes of it, would run
    /// out of buffer where it stands. Its headers have just been read, so
    /// this is as few bytes as there will be: a push that found no room
    /// halfway through a part moved all of it that had come.
    fn make_room(&mut self, whole: usize) {
        if self.len < whole && self.at + whole + self.chunk > self.buf.len() {
            self.close_up(whole);
        }
    }

    /// The bytes not yet released.
    fn data(&self) -> &[u8] {
        &self.buf[self.at..self.at + self.len]
    }

    /// Let go of the first `n` of them.
    fn advance(&mut self, n: usize) {
        self.len -= n;
        self.at = if self.len == 0 { 0 } else { self.at + n };
    }

    /// True once the stream has terminated.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.state == State::Done
    }

    /// The boundary learned from the head or the first delimiter.
    #[must_use]
    pub fn boundary(&self) -> &[u8] {
        &self.boundary[..self.boundary_len]
    }

    /// The body bytes of a part reported by [`Self::next_part`].
    #[must_use]
    pub fn part(&self, info: &PartInfo) -> &[u8] {
        // a range from before the last release may reach past the end now
        let bytes = self.buf.get(self.at + info.start..self.at + info.end);
        bytes.unwrap_or_default()
    }

    /// Drop a part (and everything before it) from the buffer.
    pub fn release(&mut self, info: &PartInfo) {
        self.advance(info.consumed.min(self.len));
        self.front = None;
    }

    /// Try to parse the next complete part from the buffered bytes.
    pub fn next_part(&mut self) -> Result<Option<PartInfo>> {
        loop {
            match self.state {
                State::Start => {
                    if self.len < 5 {
                        return Ok(None);
                    }
                    self.state = if self.data().starts_with(b"HTTP/") {
                        State::Head
                    } else {
                        State::Parts
                    };
                }
                State::Head => {
                    let data = &self.buf[self.at..self.at + self.len];
                    let Some(end) = blank_line(data, 0) else {
                        return Ok(None);
                    };
                    let head = &data[..end - 4];
                    if let Some(b) = find(head, b"boundary=") {
                        let rest = &head[b + 9..];
                        // RFC 2046 lets the token be quoted; the quotes are
                        // not part of it, and only the closing one ends it
                        let (rest, quoted) = match rest.strip_prefix(b"\"") {
                            Some(inner) => (inner, true),
                            None => (rest, false),
                        };
                        let stop = rest
                            .iter()
                            .position(|&c| {
                                c == b'\r' || c == b'"' || (!quoted && (c == b';' || c == b' '))
                            })
                            .unwrap_or(rest.len());
                        let token = &rest[..stop];
                        if token.is_empty() || token.len() > MAX_BOUNDARY_LEN {
                            return Err(Error::InvalidFormat);
                        }
                        self.boundary[..token.len()].copy_from_slice(token);
                        self.boundary_len = token.len();
                    }
                    self.advance(end);
                    self.state = State::Parts;
                }
                State::Parts => return self.parse_part(),
                State::Done => return Ok(None),
            }
        }
    }

    fn parse_part(&mut self) -> Result<Option<PartInfo>> {
        if let Some(front) = self.front {
            return Ok(self.when_whole(front));
        }
        let data = &self.buf[self.at..self.at + self.len];
        // Skip leading CRLFs between parts.
        let mut i = 0;
        while data.get(i) == Some(&b'\r') || data.get(i) == Some(&b'\n') {
            i += 1;
        }
        if data.len() < i + 2 {
            return Ok(None);
        }
        if &data[i..i + 2] != b"--" {
            return Err(Error::InvalidFormat);
        }
        let headers_start =
            if let Some(n) = delimiter_line(&data[i + 2..], &self.boundary[..self.boundary_len]) {
                i + 2 + n
            } else {
                let Some(line_end) = find(&data[i..], b"\r\n") else {
                    return Ok(None);
                };
                let line = &data[i + 2..i + line_end];
                if self.boundary_len == 0 {
                    // Learn the boundary from the first delimiter.
                    let token = line.strip_suffix(b"--").unwrap_or(line);
                    if token.is_empty() || token.len() > MAX_BOUNDARY_LEN {
                        return Err(Error::InvalidFormat);
                    }
                    self.boundary[..token.len()].copy_from_slice(token);
                    self.boundary_len = token.len();
                }
                let boundary = &self.boundary[..self.boundary_len];
                if line == boundary {
                    // a part follows
                } else if line.strip_suffix(b"--") == Some(boundary) {
                    self.state = State::Done;
                    return Ok(None);
                } else {
                    return Err(Error::InvalidFormat);
                }
                i + line_end + 2
            };
        let Some(h_len) = blank_line(&data[headers_start..], 0) else {
            return Ok(None);
        };
        let headers = &data[headers_start..headers_start + h_len - 4];
        let mut content_length: Option<usize> = None;
        let mut timestamp: Option<Micros> = None;
        for header in headers.split(|&c| c == b'\n') {
            let header = header.strip_suffix(b"\r").unwrap_or(header);
            if let Some(v) = strip_header(header, b"content-length:") {
                let n = parse_u64(v).and_then(|n| usize::try_from(n).ok());
                content_length = Some(n.ok_or(Error::InvalidFormat)?);
            } else if let Some(v) = strip_header(header, b"x-timestamp:") {
                timestamp = parse_u64(v).map(Micros);
            }
        }
        let length = content_length.ok_or(Error::Unsupported)?;
        let body_start = headers_start + h_len;
        // body plus the CRLF that closes the part; the length is the peer's
        // word, and may be any number
        let part_end = length.saturating_add(body_start + 2);
        if part_end > self.buf.len() {
            return Err(Error::BufferTooSmall { needed: part_end });
        }
        let front = PartInfo {
            start: body_start,
            end: part_end - 2,
            timestamp,
            consumed: part_end,
        };
        self.front = Some(front);
        self.make_room(part_end);
        Ok(self.when_whole(front))
    }

    /// `front`, counted, once all of it is here.
    fn when_whole(&mut self, front: PartInfo) -> Option<PartInfo> {
        if self.len < front.consumed {
            return None;
        }
        self.parts += 1;
        Some(front)
    }
}

/// The length of the line `rest` begins with, its CRLF included, when that
/// line is `boundary` and nothing else: every delimiter between two parts.
/// The boundary has no CRLF in it, so the line's end need not be looked for
/// to know this. `None` says nothing: the line is read in full then.
fn delimiter_line(rest: &[u8], boundary: &[u8]) -> Option<usize> {
    let after = rest.strip_prefix(boundary)?;
    (!boundary.is_empty() && after.starts_with(b"\r\n")).then_some(boundary.len() + 2)
}

/// Case-insensitive header match; returns the trimmed value.
fn strip_header<'a>(line: &'a [u8], name_lower: &[u8]) -> Option<&'a [u8]> {
    if line.len() < name_lower.len() {
        return None;
    }
    let (name, rest) = line.split_at(name_lower.len());
    // the colon that ends the name first: another header seldom has one at
    // the same place, and `Content-Type` agrees with `content-length` for long
    if name.last() != name_lower.last() || !name.eq_ignore_ascii_case(name_lower) {
        return None;
    }
    let mut v = rest;
    while let Some((&b' ', r)) = v.split_first() {
        v = r;
    }
    Some(v)
}

fn parse_u64(v: &[u8]) -> Option<u64> {
    if v.is_empty() {
        return None;
    }
    let mut n: u64 = 0;
    for &c in v {
        if !c.is_ascii_digit() {
            return None;
        }
        n = n.checked_mul(10)?.checked_add(u64::from(c - b'0'))?;
    }
    Some(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mjpeg_http::Multipart;
    use crate::packet::{Codec, MediaPacket};
    use crate::sink::SliceSink;

    fn stream_with_head(frames: &[&[u8]]) -> std::vec::Vec<u8> {
        let mut buf = [0u8; 2048];
        let mut mp = Multipart::new(SliceSink::new(&mut buf));
        mp.write_response_head().unwrap();
        for (i, f) in frames.iter().enumerate() {
            mp.push(&MediaPacket::new(
                Codec::Jpeg,
                true,
                Micros::from_millis(i as u64 * 40),
                f,
            ))
            .unwrap();
        }
        mp.into_sink().written().to_vec()
    }

    #[test]
    fn the_needle_is_found_where_the_window_comparison_found_it() {
        fn check<const N: usize>(hay: &[u8], needle: &[u8; N]) {
            let before = if hay.len() < N {
                None
            } else {
                hay.windows(N).position(|w| w == needle)
            };
            assert_eq!(find(hay, needle), before, "{hay:?}");
        }
        let mut x = 0x2545_F491u32;
        for len in 0..200usize {
            for _ in 0..20 {
                let hay: std::vec::Vec<u8> = (0..len)
                    .map(|_| {
                        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        b"\r\n\r\nboundary="[(x >> 24) as usize % 13]
                    })
                    .collect();
                check(&hay, b"\r\n");
                check(&hay, b"\r\n\r\n");
                check(&hay, b"bo");
            }
        }
        check(b"x; boundary=y", b"boundary=");
        check(b"boundary", b"boundary=");
    }

    #[test]
    fn round_trips_the_writer_output_in_one_push() {
        let a = [0xFFu8, 0xD8, 1, 2, 0xFF, 0xD9];
        let b = [0xFFu8, 0xD8, 3, 4, 5, 0xFF, 0xD9];
        let stream = stream_with_head(&[&a, &b]);
        let mut mem = [0u8; 2048];
        let mut r = Reader::new(&mut mem);
        r.push(&stream).unwrap();
        let p = r.next_part().unwrap().unwrap();
        assert_eq!(r.boundary(), b"janus-frame");
        assert_eq!(r.part(&p), &a);
        assert_eq!(p.timestamp, Some(Micros::ZERO));
        r.release(&p);
        let p = r.next_part().unwrap().unwrap();
        assert_eq!(r.part(&p), &b);
        assert_eq!(p.timestamp, Some(Micros::from_millis(40)));
        r.release(&p);
        assert!(r.next_part().unwrap().is_none());
        assert_eq!(r.parts, 2);
    }

    #[test]
    fn handles_arbitrary_chunking_and_no_head() {
        let frames: std::vec::Vec<std::vec::Vec<u8>> = (0..5u8)
            .map(|i| {
                let mut f = std::vec![0xFF, 0xD8];
                f.extend(std::iter::repeat_n(i, 10 + i as usize * 7));
                f.extend_from_slice(&[0xFF, 0xD9]);
                f
            })
            .collect();
        let refs: std::vec::Vec<&[u8]> = frames.iter().map(|f| f.as_slice()).collect();
        let full = stream_with_head(&refs);
        // strip the response head: the reader learns the boundary from the first delimiter
        let head_end = find(&full, b"\r\n\r\n").unwrap() + 4;
        let body = &full[head_end..];
        for chunk in [1usize, 3, 7, 64, 1000] {
            let mut mem = [0u8; 2048];
            let mut r = Reader::new(&mut mem);
            let mut got = std::vec::Vec::new();
            for piece in body.chunks(chunk) {
                r.push(piece).unwrap();
                while let Some(p) = r.next_part().unwrap() {
                    got.push(r.part(&p).to_vec());
                    r.release(&p);
                }
            }
            assert_eq!(got, frames, "chunk size {chunk}");
        }
    }

    #[test]
    fn a_reader_that_remembers_answers_as_one_that_reads_again() {
        let frames: std::vec::Vec<std::vec::Vec<u8>> = (0..6usize)
            .map(|i| std::vec![b'-' + i as u8; [0, 1, 40, 300, 7, 90][i]])
            .collect();
        let refs: std::vec::Vec<&[u8]> = frames.iter().map(|f| f.as_slice()).collect();
        let mut full = stream_with_head(&refs[1..]);
        full.extend_from_slice(b"--janus-frame\r\nContent-Length: 9999\r\n\r\n....");
        for chunk in 1..180usize {
            let (mut ma, mut mb) = ([0u8; 700], [0u8; 700]);
            let (mut a, mut b) = (Reader::new(&mut ma), Reader::new(&mut mb));
            for piece in full.chunks(chunk) {
                assert_eq!(a.push(piece), b.push(piece));
                loop {
                    b.front = None; // forget: the reader before
                    let (pa, pb) = (a.next_part(), b.next_part());
                    assert_eq!(pa, pb, "chunk {chunk}");
                    let Ok(Some(p)) = pa else { break };
                    assert_eq!(a.part(&p), b.part(&p));
                    // asked again before the release, the same part again
                    b.front = None;
                    assert_eq!(a.next_part(), b.next_part());
                    a.release(&p);
                    b.release(&p);
                }
                assert_eq!((a.len, a.parts, a.state), (b.len, b.parts, b.state));
            }
            assert_eq!(a.parts, 10, "each of five parts, asked for twice");
        }
    }

    #[test]
    fn parts_come_whole_from_wherever_in_the_buffer_they_lie() {
        // buffers from just large enough up, so that the bytes are moved at
        // every place a part can be cut; a part stays readable until it is
        // released, also after a push that moved it
        let frames: std::vec::Vec<std::vec::Vec<u8>> = (0..9usize)
            .map(|i| {
                (0..[3, 90, 1, 40, 200, 7, 7, 120, 60][i])
                    .map(|k| (k * 7 + i) as u8)
                    .collect()
            })
            .collect();
        let refs: std::vec::Vec<&[u8]> = frames.iter().map(|f| f.as_slice()).collect();
        let full = stream_with_head(&refs);
        for size in [291usize, 301, 330, 350, 420, 1000, 4000] {
            for chunk in (1..=20).chain([64, 100]) {
                if size < 290 + chunk {
                    continue; // the longest part and a chunk before its end
                }
                let mut mem = std::vec![0u8; size];
                let mut r = Reader::new(&mut mem);
                let (mut got, mut held) = (std::vec::Vec::new(), None);
                for piece in full.chunks(chunk) {
                    r.push(piece).unwrap();
                    if let Some(p) = held.take() {
                        got.push(r.part(&p).to_vec());
                        r.release(&p);
                    }
                    held = r.next_part().unwrap();
                    while r.len > size - 100 {
                        // no room to hold it over another push
                        let Some(p) = held.take() else { break };
                        got.push(r.part(&p).to_vec());
                        r.release(&p);
                        held = r.next_part().unwrap();
                    }
                }
                while let Some(p) = held {
                    got.push(r.part(&p).to_vec());
                    r.release(&p);
                    held = r.next_part().unwrap();
                }
                assert_eq!(got, frames, "buffer {size}, chunk {chunk}");
            }
        }
    }

    #[test]
    fn a_quoted_boundary_in_the_head_is_the_same_boundary() {
        for (value, token) in [
            ("boundary=\"frame\"", "frame"),
            ("boundary=\"frame\"; charset=x", "frame"),
            ("boundary=\"a b;c\"", "a b;c"),
            ("boundary=frame; charset=x", "frame"),
        ] {
            let mut mem = [0u8; 256];
            let mut r = Reader::new(&mut mem);
            let stream = std::format!(
                "HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; {value}\r\n\r\n\
                 --{token}\r\nContent-Length: 2\r\n\r\nok\r\n"
            );
            r.push(stream.as_bytes()).unwrap();
            let p = r.next_part().unwrap().unwrap();
            assert_eq!(r.boundary(), token.as_bytes());
            assert_eq!(r.part(&p), b"ok");
        }
        let mut mem = [0u8; 256];
        let mut r = Reader::new(&mut mem);
        r.push(b"HTTP/1.1 200 OK\r\nx: boundary=\"\"\r\n\r\n")
            .unwrap();
        assert_eq!(r.next_part(), Err(Error::InvalidFormat));
    }

    #[test]
    fn a_part_longer_than_the_address_space_is_refused() {
        for length in [usize::MAX, usize::MAX - 2, usize::MAX - 40, usize::MAX / 2] {
            let mut mem = [0u8; 128];
            let mut r = Reader::new(&mut mem);
            r.push(std::format!("--x\r\nContent-Length: {length}\r\n\r\nabc").as_bytes())
                .unwrap();
            assert!(
                matches!(r.next_part(), Err(Error::BufferTooSmall { .. })),
                "{length}"
            );
        }
    }

    #[test]
    fn a_timestamp_is_64_bits_wide_on_every_target() {
        // 2^32 us is 71.6 minutes: a 32-bit `usize` lost every one after it
        for us in [
            0u64,
            4_294_967_295,
            4_294_967_296,
            432_000_000_123,
            u64::MAX,
        ] {
            let mut mem = [0u8; 256];
            let mut mp = Multipart::new(SliceSink::new(&mut mem));
            mp.push(&MediaPacket::new(Codec::Jpeg, true, Micros(us), b"x"))
                .unwrap();
            let sent = mp.into_sink().written().to_vec();
            let mut mem = [0u8; 256];
            let mut r = Reader::new(&mut mem);
            r.push(&sent).unwrap();
            assert_eq!(r.next_part().unwrap().unwrap().timestamp, Some(Micros(us)));
        }
    }

    #[test]
    fn a_delimiter_line_is_what_the_search_for_its_end_finds() {
        let mut x = 0x2545_F491u32;
        let mut pick = |n: usize| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as usize % n
        };
        let (mut yes, mut no) = (0, 0);
        for _ in 0..200_000 {
            let mut boundary = std::vec::Vec::new();
            for _ in 0..pick(4) {
                boundary.push(b"ab-\r\n"[pick(5)]);
            }
            if find(&boundary, b"\r\n").is_some() {
                continue; // the reader never learns one
            }
            let mut rest = boundary.clone();
            rest.truncate(pick(6));
            for _ in 0..pick(5) {
                rest.push(b"\r\na-"[pick(4)]);
            }
            let searched = find(&rest, b"\r\n")
                .filter(|&end| !boundary.is_empty() && rest[..end] == boundary)
                .map(|end| end + 2);
            assert_eq!(
                delimiter_line(&rest, &boundary),
                searched,
                "{rest:?} {boundary:?}"
            );
            if searched.is_some() {
                yes += 1;
            } else {
                no += 1;
            }
        }
        assert!(yes > 1_000 && no > 1_000, "{yes} {no}");
    }

    #[test]
    fn terminator_and_errors() {
        let mut mem = [0u8; 256];
        let mut r = Reader::new(&mut mem);
        r.push(b"--janus-frame--\r\n").unwrap();
        assert!(r.next_part().unwrap().is_none());
        assert!(r.is_done());

        let mut mem = [0u8; 64];
        let mut r = Reader::new(&mut mem);
        r.push(b"--x\r\nContent-Type: image/jpeg\r\n\r\n").unwrap();
        assert_eq!(
            r.next_part(),
            Err(Error::Unsupported),
            "Content-Length is required"
        );

        let mut mem = [0u8; 64];
        let mut r = Reader::new(&mut mem);
        r.push(b"--x\r\nContent-Length: 500\r\n\r\n").unwrap();
        assert!(matches!(r.next_part(), Err(Error::BufferTooSmall { .. })));

        let mut mem = [0u8; 64];
        let mut r = Reader::new(&mut mem);
        r.push(b"garbage\r\n").unwrap();
        assert_eq!(r.next_part(), Err(Error::InvalidFormat));
    }
}
