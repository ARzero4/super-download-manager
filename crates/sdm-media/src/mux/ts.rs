//! MPEG-TS demultiplexer (ISO/IEC 13818-1): packets, PAT/PMT, PES reassembly.
//!
//! Only what HLS needs: the first program, its first video stream and its first
//! audio stream. Elementary-stream payloads come out as whole PES packets.

use super::MuxError;
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

pub const PACKET: usize = 188;
const SYNC: u8 = 0x47;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    H265,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Video(VideoCodec),
    /// AAC in ADTS framing.
    Aac,
    /// An audio/video codec we cannot put into MP4 ourselves.
    Unsupported(&'static str, bool),
    /// Data, subtitles, metadata: not ours to carry.
    Other,
}

/// Classify a PMT entry. `desc` is its descriptor loop.
pub fn classify(stream_type: u8, desc: &[u8]) -> Kind {
    const VIDEO: bool = true;
    const AUDIO: bool = false;
    match stream_type {
        0x1b => Kind::Video(VideoCodec::H264),
        0x24 => Kind::Video(VideoCodec::H265),
        0x0f => Kind::Aac,
        0x01 => Kind::Unsupported("MPEG-1 video", VIDEO),
        0x02 => Kind::Unsupported("MPEG-2 video", VIDEO),
        0x10 => Kind::Unsupported("MPEG-4 Part 2 video", VIDEO),
        0x20 => Kind::Unsupported("H.264 MVC video", VIDEO),
        0x33 => Kind::Unsupported("H.266 video", VIDEO),
        0x42 => Kind::Unsupported("AVS video", VIDEO),
        0xd1 => Kind::Unsupported("Dirac video", VIDEO),
        0xea => Kind::Unsupported("VC-1 video", VIDEO),
        0x03 | 0x04 => Kind::Unsupported("MPEG audio (MP2/MP3)", AUDIO),
        0x11 => Kind::Unsupported("AAC in LATM", AUDIO),
        0x1c => Kind::Unsupported("raw MPEG-4 audio", AUDIO),
        0x80 => Kind::Unsupported("LPCM audio", AUDIO),
        0x81 | 0xc1 => Kind::Unsupported("AC-3 audio", AUDIO),
        0x82 | 0x85 | 0x8a => Kind::Unsupported("DTS audio", AUDIO),
        0x83 => Kind::Unsupported("TrueHD audio", AUDIO),
        0x84 | 0x87 | 0xc2 => Kind::Unsupported("E-AC-3 audio", AUDIO),
        0x06 => {
            // PES private data: the descriptors say what it is.
            let mut d = desc;
            while d.len() >= 2 {
                let (tag, len) = (d[0], d[1] as usize);
                match tag {
                    0x6a => return Kind::Unsupported("AC-3 audio", AUDIO),
                    0x7a => return Kind::Unsupported("E-AC-3 audio", AUDIO),
                    0x7b => return Kind::Unsupported("DTS audio", AUDIO),
                    0x7f if len >= 1 && d.get(2) == Some(&0x15) => return Kind::Unsupported("AC-4 audio", AUDIO),
                    0x05 if len >= 4 => match &d[2..6] {
                        b"AC-3" => return Kind::Unsupported("AC-3 audio", AUDIO),
                        b"EAC3" => return Kind::Unsupported("E-AC-3 audio", AUDIO),
                        b"Opus" => return Kind::Unsupported("Opus audio", AUDIO),
                        b"HEVC" => return Kind::Video(VideoCodec::H265),
                        _ => {}
                    },
                    _ => {}
                }
                d = d.get(2 + len..).unwrap_or(&[]);
            }
            Kind::Other
        }
        _ => Kind::Other,
    }
}

/// One reassembled PES packet of a selected stream.
#[derive(Debug)]
pub struct Pes {
    pub audio: bool,
    /// Set for video PES packets.
    pub codec: Option<VideoCodec>,
    /// 33-bit, 90 kHz.
    pub pts: Option<u64>,
    pub dts: Option<u64>,
    pub data: Vec<u8>,
}

#[derive(Default)]
struct PesBuf {
    open: bool,
    pts: Option<u64>,
    dts: Option<u64>,
    data: Vec<u8>,
}

/// Packet-level demuxer state. Feed packets with [`Demux::packet`], then [`Demux::finish`].
pub struct Demux {
    want_audio: bool,
    pmt_pid: Option<u16>,
    psi: HashMap<u16, Vec<u8>>,
    video: Option<(u16, VideoCodec)>,
    audio: Option<u16>,
    pes: HashMap<u16, PesBuf>,
    cc: HashMap<u16, u8>,
    pub cc_errors: u64,
    pub packets: u64,
}

impl Demux {
    /// `want_audio = false` ignores the program's own audio (a separate rendition supplies it).
    pub fn new(want_audio: bool) -> Self {
        Demux {
            want_audio,
            pmt_pid: None,
            psi: HashMap::new(),
            video: None,
            audio: None,
            pes: HashMap::new(),
            cc: HashMap::new(),
            cc_errors: 0,
            packets: 0,
        }
    }

    pub fn packet(&mut self, p: &[u8], out: &mut dyn FnMut(Pes) -> Result<(), MuxError>) -> Result<(), MuxError> {
        debug_assert_eq!(p.len(), PACKET);
        if p[0] != SYNC {
            return Ok(());
        }
        self.packets += 1;
        let tei = p[1] & 0x80 != 0;
        let pusi = p[1] & 0x40 != 0;
        let pid = u16::from_be_bytes([p[1] & 0x1f, p[2]]);
        let afc = (p[3] >> 4) & 3;
        let cc = p[3] & 0x0f;
        if tei || pid == 0x1fff {
            return Ok(());
        }
        let mut off = 4;
        let mut discontinuity = false;
        if afc & 2 != 0 {
            let len = p[4] as usize;
            if len > 0 {
                discontinuity = p[5] & 0x80 != 0;
            }
            off = 5 + len;
        }
        let has_payload = afc & 1 != 0;
        if !has_payload || off >= PACKET {
            return Ok(());
        }
        // Continuity: drop exact duplicates, count gaps.
        if let Some(prev) = self.cc.insert(pid, cc)
            && !discontinuity
        {
            if prev == cc {
                return Ok(());
            }
            if (prev + 1) & 0x0f != cc {
                self.cc_errors += 1;
            }
        }
        let payload = &p[off..];
        if pid == 0 || Some(pid) == self.pmt_pid {
            return self.psi(pid, pusi, payload, out);
        }
        let audio = Some(pid) == self.audio;
        if !audio && self.video.is_none_or(|(v, _)| v != pid) {
            return Ok(());
        }
        let buf = self.pes.entry(pid).or_default();
        if pusi {
            if buf.open {
                let done = std::mem::take(buf);
                let codec = if audio { None } else { self.video.map(|v| v.1) };
                out(Pes { audio, codec, pts: done.pts, dts: done.dts, data: done.data })?;
            }
            let buf = self.pes.entry(pid).or_default();
            if let Some((pts, dts, body)) = parse_pes_header(payload) {
                buf.open = true;
                buf.pts = pts;
                buf.dts = dts;
                buf.data.extend_from_slice(body);
            }
        } else if buf.open {
            buf.data.extend_from_slice(payload);
        }
        Ok(())
    }

    /// Emit the PES packets still being assembled.
    pub fn finish(&mut self, out: &mut dyn FnMut(Pes) -> Result<(), MuxError>) -> Result<(), MuxError> {
        let mut pids: Vec<u16> = self.pes.keys().copied().collect();
        pids.sort();
        for pid in pids {
            let audio = Some(pid) == self.audio;
            let codec = if audio { None } else { self.video.map(|v| v.1) };
            let b = std::mem::take(self.pes.get_mut(&pid).unwrap());
            if b.open && !b.data.is_empty() {
                out(Pes { audio, codec, pts: b.pts, dts: b.dts, data: b.data })?;
            }
        }
        Ok(())
    }

    fn psi(
        &mut self,
        pid: u16,
        pusi: bool,
        payload: &[u8],
        out: &mut dyn FnMut(Pes) -> Result<(), MuxError>,
    ) -> Result<(), MuxError> {
        let buf = self.psi.entry(pid).or_default();
        if pusi {
            let ptr = payload[0] as usize;
            buf.clear();
            buf.extend_from_slice(payload.get(1 + ptr..).unwrap_or(&[]));
        } else if !buf.is_empty() {
            buf.extend_from_slice(payload);
        } else {
            return Ok(());
        }
        if buf.len() < 3 {
            return Ok(());
        }
        let section_len = (u16::from_be_bytes([buf[1] & 0x0f, buf[2]]) as usize) + 3;
        if buf.len() < section_len {
            return Ok(());
        }
        let section = std::mem::take(buf);
        let section = &section[..section_len];
        match (pid, section[0]) {
            (0, 0x00) => {
                self.pmt_pid = parse_pat(section);
                Ok(())
            }
            (_, 0x02) => self.pmt(section, out),
            _ => Ok(()),
        }
    }

    fn pmt(&mut self, s: &[u8], out: &mut dyn FnMut(Pes) -> Result<(), MuxError>) -> Result<(), MuxError> {
        if s.len() < 12 {
            return Ok(());
        }
        let end = s.len().saturating_sub(4); // CRC
        let info_len = (u16::from_be_bytes([s[10] & 0x0f, s[11]])) as usize;
        let mut i = 12 + info_len;
        let mut video = None;
        let mut aac = None;
        let mut bad_audio = None;
        while i + 5 <= end {
            let st = s[i];
            let pid = u16::from_be_bytes([s[i + 1] & 0x1f, s[i + 2]]);
            let es_len = u16::from_be_bytes([s[i + 3] & 0x0f, s[i + 4]]) as usize;
            let desc = s.get(i + 5..(i + 5 + es_len).min(end)).unwrap_or(&[]);
            i += 5 + es_len;
            match classify(st, desc) {
                Kind::Video(c) if video.is_none() => video = Some(Ok((pid, c))),
                Kind::Unsupported(name, true) if video.is_none() => video = Some(Err(name)),
                Kind::Aac if aac.is_none() => aac = Some(pid),
                Kind::Unsupported(name, false) if bad_audio.is_none() => bad_audio = Some(name),
                _ => {}
            }
        }
        let video = match video {
            Some(Err(name)) => return Err(MuxError::Unsupported(name.into())),
            Some(Ok(v)) => Some(v),
            None => None,
        };
        if self.want_audio
            && aac.is_none()
            && let Some(name) = bad_audio
        {
            return Err(MuxError::Unsupported(name.into()));
        }
        if let (Some((_, a)), Some((_, b))) = (self.video, video)
            && a != b
        {
            return Err(MuxError::Unsupported("video codec changes mid-stream".into()));
        }
        let audio = if self.want_audio { aac } else { None };
        // A remapped PID (new encoder after a discontinuity): flush the old streams first.
        if self.video.map(|v| v.0) != video.map(|v| v.0) || self.audio != audio {
            self.finish(out)?;
            self.pes.clear();
        }
        self.video = video;
        self.audio = audio;
        Ok(())
    }
}

fn parse_pat(s: &[u8]) -> Option<u16> {
    let end = s.len().saturating_sub(4);
    let mut i = 8;
    while i + 4 <= end {
        let program = u16::from_be_bytes([s[i], s[i + 1]]);
        let pid = u16::from_be_bytes([s[i + 2] & 0x1f, s[i + 3]]);
        if program != 0 {
            return Some(pid);
        }
        i += 4;
    }
    None
}

/// Read a 33-bit timestamp from its 5-byte PES encoding.
pub fn read_ts(b: &[u8]) -> u64 {
    (((b[0] as u64) >> 1) & 0x07) << 30
        | (b[1] as u64) << 22
        | ((b[2] as u64) >> 1) << 15
        | (b[3] as u64) << 7
        | (b[4] as u64) >> 1
}

/// `(pts, dts, payload)` of the first TS packet of a PES packet.
pub fn parse_pes_header(p: &[u8]) -> Option<(Option<u64>, Option<u64>, &[u8])> {
    if p.len() < 9 || p[0..3] != [0, 0, 1] {
        return None;
    }
    let stream_id = p[3];
    // Streams without the optional header (padding, private_stream_2, ...).
    if matches!(stream_id, 0xbc | 0xbe | 0xbf | 0xf0 | 0xf1 | 0xff | 0xf2 | 0xf8) {
        return None;
    }
    let flags = p[7] >> 6;
    let hlen = p[8] as usize;
    let body = p.get(9 + hlen..)?;
    let (mut pts, mut dts) = (None, None);
    if flags & 2 != 0 && p.len() >= 14 {
        pts = Some(read_ts(&p[9..14]));
        if flags == 3 && p.len() >= 19 {
            dts = Some(read_ts(&p[14..19]));
        }
    }
    Some((pts, dts, body))
}

/// Call `f` for every 188-byte packet of `path`, resynchronising on garbage.
/// Fails if the file does not look like MPEG-TS at all.
pub fn for_each_packet(path: &Path, f: &mut dyn FnMut(&[u8]) -> Result<(), MuxError>) -> Result<(), MuxError> {
    let mut file = std::fs::File::open(path)?;
    let mut buf = vec![0u8; PACKET * 1024];
    let (mut pos, mut len, mut eof) = (0usize, 0usize, false);
    let mut synced = false;
    let mut scanned = 0usize;
    loop {
        if len - pos < PACKET * 3 && !eof {
            buf.copy_within(pos..len, 0);
            len -= pos;
            pos = 0;
            while len < buf.len() {
                let n = file.read(&mut buf[len..])?;
                if n == 0 {
                    eof = true;
                    break;
                }
                len += n;
            }
        }
        if len - pos < PACKET {
            break;
        }
        let ok = buf[pos] == SYNC
            && (pos + PACKET >= len || buf[pos + PACKET] == SYNC)
            && (synced || pos + 2 * PACKET >= len || buf[pos + 2 * PACKET] == SYNC);
        if !ok {
            pos += 1;
            scanned += 1;
            if !synced && scanned > 64 * 1024 {
                return Err(MuxError::Invalid("not an MPEG-TS stream".into()));
            }
            continue;
        }
        synced = true;
        f(&buf[pos..pos + PACKET])?;
        pos += PACKET;
    }
    if !synced && scanned > 0 {
        return Err(MuxError::Invalid("not an MPEG-TS stream".into()));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn write_ts(b: &mut [u8], marker: u8, v: u64) {
        b[0] = marker << 4 | ((v >> 29) as u8 & 0x0e) | 1;
        b[1] = (v >> 22) as u8;
        b[2] = ((v >> 14) as u8 & 0xfe) | 1;
        b[3] = (v >> 7) as u8;
        b[4] = ((v << 1) as u8) | 1;
    }

    /// Build a TS packet: pid, pusi, cc, payload (padded with an adaptation field).
    pub fn packet(pid: u16, pusi: bool, cc: u8, payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() <= 184);
        let mut p = vec![SYNC, (pusi as u8) << 6 | (pid >> 8) as u8, pid as u8, 0];
        let stuff = 184 - payload.len();
        if stuff > 0 {
            p[3] = 0x30 | cc;
            p.push((stuff - 1) as u8);
            if stuff > 1 {
                p.push(0);
                p.extend(std::iter::repeat_n(0xff, stuff - 2));
            }
        } else {
            p[3] = 0x10 | cc;
        }
        p.extend_from_slice(payload);
        assert_eq!(p.len(), PACKET);
        p
    }

    pub fn pat(pmt_pid: u16) -> Vec<u8> {
        let mut s = vec![0, 0x00, 0xb0, 13, 0, 1, 0xc1, 0, 0, 0, 1, 0xe0 | (pmt_pid >> 8) as u8, pmt_pid as u8];
        s.extend([0, 0, 0, 0]);
        s
    }

    pub fn pmt(streams: &[(u8, u16)]) -> Vec<u8> {
        let len = 13 + 5 * streams.len();
        let mut s = vec![0, 0x02, 0xb0 | (len >> 8) as u8, len as u8, 0, 1, 0xc1, 0, 0, 0xe1, 0x00, 0xf0, 0];
        for (st, pid) in streams {
            s.extend([*st, 0xe0 | (pid >> 8) as u8, *pid as u8, 0xf0, 0]);
        }
        s.extend([0, 0, 0, 0]);
        s
    }

    pub fn pes(stream_id: u8, pts: u64, dts: Option<u64>, body: &[u8]) -> Vec<u8> {
        let hlen = if dts.is_some() { 10 } else { 5 };
        let mut p = vec![0, 0, 1, stream_id, 0, 0, 0x80, if dts.is_some() { 0xc0 } else { 0x80 }, hlen];
        let mut t = [0u8; 5];
        write_ts(&mut t, if dts.is_some() { 3 } else { 2 }, pts);
        p.extend(t);
        if let Some(d) = dts {
            write_ts(&mut t, 1, d);
            p.extend(t);
        }
        p.extend_from_slice(body);
        p
    }

    fn collect(packets: &[Vec<u8>], want_audio: bool) -> Result<Vec<Pes>, MuxError> {
        let mut d = Demux::new(want_audio);
        let mut v = Vec::new();
        let mut sink = |p: Pes| {
            v.push(p);
            Ok(())
        };
        for p in packets {
            d.packet(p, &mut sink)?;
        }
        d.finish(&mut sink)?;
        Ok(v)
    }

    #[test]
    fn timestamps_roundtrip() {
        for v in [0u64, 1, 90_000, (1 << 32) + 12345, (1 << 33) - 1] {
            let mut b = [0u8; 5];
            write_ts(&mut b, 2, v);
            assert_eq!(read_ts(&b), v);
        }
    }

    #[test]
    fn pes_reassembled_across_packets() {
        let body: Vec<u8> = (0..400u32).map(|i| i as u8).collect();
        let pes1 = pes(0xe0, 9000, Some(6000), &body);
        let mut pk = vec![packet(0, true, 0, &pat(0x1000)), packet(0x1000, true, 0, &pmt(&[(0x1b, 0x100), (0x0f, 0x101)]))];
        pk.push(packet(0x100, true, 0, &pes1[..184]));
        pk.push(packet(0x100, false, 1, &pes1[184..368]));
        pk.push(packet(0x100, false, 1, &pes1[184..368])); // duplicate, dropped
        pk.push(packet(0x100, false, 2, &pes1[368..]));
        pk.push(packet(0x101, true, 0, &pes(0xc0, 9100, None, b"abc")));
        pk.push(packet(0x100, true, 3, &pes(0xe0, 12000, Some(9000), b"xyz")));
        let out = collect(&pk, true).unwrap();
        assert_eq!(out.len(), 3);
        assert!(!out[0].audio);
        assert_eq!((out[0].pts, out[0].dts), (Some(9000), Some(6000)));
        assert_eq!(out[0].data, body);
        // Flushed at the end, in PID order.
        assert_eq!(out[1].data, b"xyz");
        assert!(out[2].audio && out[2].data == b"abc" && out[2].pts == Some(9100) && out[2].dts.is_none());
    }

    #[test]
    fn unsupported_codecs_rejected() {
        let pk = [packet(0, true, 0, &pat(0x1000)), packet(0x1000, true, 0, &pmt(&[(0x1b, 0x100), (0x81, 0x101)]))];
        assert!(matches!(collect(&pk, true), Err(MuxError::Unsupported(s)) if s.contains("AC-3")));
        // Not needed when a separate rendition supplies the audio.
        assert!(collect(&pk, false).unwrap().is_empty());
        // AAC alongside AC-3: take the AAC.
        let pk = [packet(0, true, 0, &pat(0x1000)), packet(0x1000, true, 0, &pmt(&[(0x1b, 0x100), (0x81, 0x101), (0x0f, 0x102)]))];
        assert!(collect(&pk, true).is_ok());
        let pk = [packet(0, true, 0, &pat(0x1000)), packet(0x1000, true, 0, &pmt(&[(0x02, 0x100), (0x0f, 0x101)]))];
        assert!(matches!(collect(&pk, true), Err(MuxError::Unsupported(s)) if s.contains("MPEG-2")));
        // ID3 metadata and SCTE-35 are ignored.
        assert_eq!(classify(0x15, &[]), Kind::Other);
        assert_eq!(classify(0x86, &[]), Kind::Other);
        assert_eq!(classify(0x06, &[0x6a, 1, 0]), Kind::Unsupported("AC-3 audio", false));
    }

    #[test]
    fn rejects_non_ts() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x.ts");
        std::fs::write(&p, vec![0x11u8; 100_000]).unwrap();
        assert!(matches!(for_each_packet(&p, &mut |_| Ok(())), Err(MuxError::Invalid(_))));
        let mut good = Vec::new();
        good.extend([1, 2, 3]); // leading junk
        for i in 0..5u8 {
            good.extend(packet(0x100, false, i, &[i; 184]));
        }
        good.extend([SYNC, 1]); // truncated tail
        std::fs::write(&p, &good).unwrap();
        let mut n = 0;
        for_each_packet(&p, &mut |pk| {
            assert_eq!(pk[4], n);
            n += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(n, 5);
    }
}
