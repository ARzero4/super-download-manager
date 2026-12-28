//! ISO BMFF (MP4) box writers: `ftyp`, `moov` with complete sample tables, `mdat` header.

/// Builder for nested boxes: `open` reserves the size field, `close` patches it.
#[derive(Default)]
pub struct Boxes {
    pub buf: Vec<u8>,
    stack: Vec<usize>,
}

impl Boxes {
    pub fn open(&mut self, kind: &[u8; 4]) -> &mut Self {
        self.stack.push(self.buf.len());
        self.buf.extend([0, 0, 0, 0]);
        self.buf.extend_from_slice(kind);
        self
    }

    /// Full box: version and 24-bit flags follow the type.
    pub fn open_full(&mut self, kind: &[u8; 4], version: u8, flags: u32) -> &mut Self {
        self.open(kind);
        self.u32(((version as u32) << 24) | (flags & 0x00ff_ffff))
    }

    pub fn close(&mut self) -> &mut Self {
        let start = self.stack.pop().expect("unbalanced box");
        let size = (self.buf.len() - start) as u32;
        self.buf[start..start + 4].copy_from_slice(&size.to_be_bytes());
        self
    }

    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.buf.push(v);
        self
    }
    pub fn u16(&mut self, v: u16) -> &mut Self {
        self.buf.extend(v.to_be_bytes());
        self
    }
    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.buf.extend(v.to_be_bytes());
        self
    }
    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.buf.extend(v.to_be_bytes());
        self
    }
    pub fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.buf.extend_from_slice(v);
        self
    }
    pub fn zeros(&mut self, n: usize) -> &mut Self {
        self.buf.extend(std::iter::repeat_n(0, n));
        self
    }

    /// 32-bit when it fits (version 0), else 64-bit (version 1).
    fn time(&mut self, v1: bool, v: u64) -> &mut Self {
        if v1 { self.u64(v) } else { self.u32(v as u32) }
    }

    fn matrix(&mut self) -> &mut Self {
        for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
            self.u32(v);
        }
        self
    }
}

/// 90 kHz like MPEG-TS, so edit lists keep A/V offsets exact.
pub const MOVIE_TIMESCALE: u32 = 90_000;

#[derive(Debug, Clone)]
pub enum SampleEntry {
    Avc { config: Vec<u8>, width: u16, height: u16, sar: Option<(u32, u32)> },
    Hevc { config: Vec<u8>, width: u16, height: u16, sar: Option<(u32, u32)> },
    Aac { asc: [u8; 2], channels: u16, sample_rate: u32, max_bitrate: u32, avg_bitrate: u32, buffer_size: u32 },
}

impl SampleEntry {
    fn is_video(&self) -> bool {
        !matches!(self, SampleEntry::Aac { .. })
    }
}

/// Everything needed for one `trak`.
#[derive(Debug, Clone)]
pub struct TrackBox {
    pub id: u32,
    pub timescale: u32,
    pub entry: SampleEntry,
    /// Per-sample decode durations (media timescale).
    pub durations: Vec<u32>,
    /// Per-sample composition offsets (pts - dts); empty when all zero.
    pub cts: Vec<i32>,
    pub sizes: Vec<u32>,
    /// 1-based sample numbers of sync samples; `None` = every sample is a sync sample.
    pub sync: Option<Vec<u32>>,
    /// `(first sample index, sample count)` of each chunk, in this track's order.
    pub chunks: Vec<(u32, u32)>,
    /// File offset of each chunk.
    pub chunk_offsets: Vec<u64>,
    /// Edit list: empty lead-in (movie timescale), then the media from `media_time` (media timescale).
    pub empty_edit: u64,
    pub media_time: i64,
    /// Presented span (media timescale): last composition end minus `media_time`.
    pub presented: u64,
}

impl TrackBox {
    pub fn media_duration(&self) -> u64 {
        self.durations.iter().map(|d| *d as u64).sum()
    }

    fn to_movie(&self, v: u64) -> u64 {
        (v as u128 * MOVIE_TIMESCALE as u128 / self.timescale as u128) as u64
    }

    pub fn movie_duration(&self) -> u64 {
        self.empty_edit + self.to_movie(self.presented)
    }
}

pub fn ftyp(video: Option<&SampleEntry>) -> Vec<u8> {
    let mut b = Boxes::default();
    b.open(b"ftyp").bytes(b"isom").u32(0x200).bytes(b"isomiso2");
    match video {
        Some(SampleEntry::Avc { .. }) => b.bytes(b"avc1"),
        Some(SampleEntry::Hevc { .. }) => b.bytes(b"hvc1"),
        _ => &mut b,
    };
    b.bytes(b"mp41").close();
    b.buf
}

/// The `mdat` header for `payload` bytes (64-bit size when needed or `large`).
pub fn mdat_header(payload: u64, large: bool) -> Vec<u8> {
    if !large && payload + 8 <= u32::MAX as u64 {
        let mut v = ((payload + 8) as u32).to_be_bytes().to_vec();
        v.extend(b"mdat");
        v
    } else {
        let mut v = 1u32.to_be_bytes().to_vec();
        v.extend(b"mdat");
        v.extend((payload + 16).to_be_bytes());
        v
    }
}

pub fn moov(tracks: &[TrackBox], co64: bool) -> Vec<u8> {
    let mut b = Boxes::default();
    let duration = tracks.iter().map(TrackBox::movie_duration).max().unwrap_or(0);
    let v1 = duration > u32::MAX as u64;
    b.open(b"moov");
    b.open_full(b"mvhd", v1 as u8, 0).time(v1, 0).time(v1, 0).u32(MOVIE_TIMESCALE).time(v1, duration);
    b.u32(0x0001_0000).u16(0x0100).zeros(10).matrix().zeros(24);
    b.u32(tracks.iter().map(|t| t.id).max().unwrap_or(0) + 1).close();
    for t in tracks {
        trak(&mut b, t, co64);
    }
    b.close();
    b.buf
}

fn trak(b: &mut Boxes, t: &TrackBox, co64: bool) {
    let video = t.entry.is_video();
    let (w, h, sar) = match &t.entry {
        SampleEntry::Avc { width, height, sar, .. } | SampleEntry::Hevc { width, height, sar, .. } => (*width, *height, *sar),
        _ => (0, 0, None),
    };
    // Display width honours the sample aspect ratio.
    let disp_w = sar.map_or(w as u64, |(n, d)| w as u64 * n as u64 / d.max(1) as u64);
    let tdur = t.movie_duration();
    let v1 = tdur > u32::MAX as u64;
    b.open(b"trak");
    b.open_full(b"tkhd", v1 as u8, 3).time(v1, 0).time(v1, 0).u32(t.id).u32(0).time(v1, tdur);
    b.zeros(8).u16(0).u16(if video { 0 } else { 1 }).u16(if video { 0 } else { 0x0100 }).u16(0).matrix();
    b.u32((disp_w as u32) << 16).u32((h as u32) << 16).close();

    if t.empty_edit > 0 || t.media_time != 0 {
        let mut edits: Vec<(u64, i64)> = Vec::new();
        if t.empty_edit > 0 {
            edits.push((t.empty_edit, -1));
        }
        edits.push((t.to_movie(t.presented), t.media_time));
        let ev1 = edits.iter().any(|(d, m)| *d > u32::MAX as u64 || *m > i32::MAX as i64);
        b.open(b"edts").open_full(b"elst", ev1 as u8, 0).u32(edits.len() as u32);
        for (d, m) in edits {
            if ev1 {
                b.u64(d).u64(m as u64);
            } else {
                b.u32(d as u32).u32(m as i32 as u32);
            }
            b.u32(0x0001_0000);
        }
        b.close().close();
    }

    let mdur = t.media_duration();
    let mv1 = mdur > u32::MAX as u64;
    b.open(b"mdia");
    b.open_full(b"mdhd", mv1 as u8, 0).time(mv1, 0).time(mv1, 0).u32(t.timescale).time(mv1, mdur).u16(0x55c4).u16(0).close();
    let (handler, name): (&[u8; 4], &[u8]) = if video { (b"vide", b"VideoHandler\0") } else { (b"soun", b"SoundHandler\0") };
    b.open_full(b"hdlr", 0, 0).u32(0).bytes(handler).zeros(12).bytes(name).close();
    b.open(b"minf");
    if video {
        b.open_full(b"vmhd", 0, 1).zeros(8).close();
    } else {
        b.open_full(b"smhd", 0, 0).zeros(4).close();
    }
    b.open(b"dinf").open_full(b"dref", 0, 0).u32(1).open_full(b"url ", 0, 1).close().close().close();
    b.open(b"stbl");
    stsd(b, &t.entry);
    stts(b, &t.durations);
    if t.cts.iter().any(|c| *c != 0) {
        ctts(b, &t.cts);
    }
    if let Some(sync) = &t.sync {
        b.open_full(b"stss", 0, 0).u32(sync.len() as u32);
        for s in sync {
            b.u32(*s);
        }
        b.close();
    }
    stsc(b, &t.chunks);
    stsz(b, &t.sizes);
    if co64 {
        b.open_full(b"co64", 0, 0).u32(t.chunk_offsets.len() as u32);
        for o in &t.chunk_offsets {
            b.u64(*o);
        }
    } else {
        b.open_full(b"stco", 0, 0).u32(t.chunk_offsets.len() as u32);
        for o in &t.chunk_offsets {
            b.u32(*o as u32);
        }
    }
    b.close(); // stco/co64
    b.close().close().close().close(); // stbl minf mdia trak
}

/// MPEG-4 descriptor with a one-byte length (all ours are < 128 bytes).
fn descriptor(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut v = vec![tag, body.len() as u8];
    v.extend_from_slice(body);
    v
}

fn stsd(b: &mut Boxes, e: &SampleEntry) {
    b.open_full(b"stsd", 0, 0).u32(1);
    match e {
        SampleEntry::Avc { config, width, height, sar } | SampleEntry::Hevc { config, width, height, sar } => {
            let (kind, cfg): (&[u8; 4], &[u8; 4]) =
                if matches!(e, SampleEntry::Avc { .. }) { (b"avc1", b"avcC") } else { (b"hvc1", b"hvcC") };
            b.open(kind).zeros(6).u16(1).zeros(16).u16(*width).u16(*height);
            b.u32(0x0048_0000).u32(0x0048_0000).u32(0).u16(1).zeros(32).u16(0x18).u16(0xffff);
            b.open(cfg).bytes(config).close();
            if let Some((n, d)) = sar {
                b.open(b"pasp").u32(*n).u32(*d).close();
            }
            b.close();
        }
        SampleEntry::Aac { asc, channels, sample_rate, max_bitrate, avg_bitrate, buffer_size } => {
            b.open(b"mp4a").zeros(6).u16(1).zeros(8).u16(*channels).u16(16).u16(0).u16(0);
            b.u32(if *sample_rate <= 0xffff { sample_rate << 16 } else { 0 });
            let mut dcd = vec![0x40, 0x15];
            dcd.extend(&(*buffer_size).min(0xff_ffff).to_be_bytes()[1..]);
            dcd.extend(max_bitrate.to_be_bytes());
            dcd.extend(avg_bitrate.to_be_bytes());
            dcd.extend(descriptor(5, asc));
            let mut es = vec![0, 0, 0];
            es.extend(descriptor(4, &dcd));
            es.extend(descriptor(6, &[2]));
            b.open_full(b"esds", 0, 0).bytes(&descriptor(3, &es)).close();
            b.close();
        }
    }
    b.close();
}

fn runs<T: PartialEq + Copy>(v: &[T]) -> Vec<(u32, T)> {
    let mut out: Vec<(u32, T)> = Vec::new();
    for &x in v {
        match out.last_mut() {
            Some((n, y)) if *y == x => *n += 1,
            _ => out.push((1, x)),
        }
    }
    out
}

fn stts(b: &mut Boxes, durations: &[u32]) {
    let r = runs(durations);
    b.open_full(b"stts", 0, 0).u32(r.len() as u32);
    for (n, d) in r {
        b.u32(n).u32(d);
    }
    b.close();
}

fn ctts(b: &mut Boxes, cts: &[i32]) {
    let r = runs(cts);
    let v1 = cts.iter().any(|c| *c < 0);
    b.open_full(b"ctts", v1 as u8, 0).u32(r.len() as u32);
    for (n, c) in r {
        b.u32(n).u32(c as u32);
    }
    b.close();
}

fn stsc(b: &mut Boxes, chunks: &[(u32, u32)]) {
    let mut entries: Vec<(u32, u32)> = Vec::new();
    for (i, (_, n)) in chunks.iter().enumerate() {
        if entries.last().is_none_or(|(_, m)| m != n) {
            entries.push((i as u32 + 1, *n));
        }
    }
    b.open_full(b"stsc", 0, 0).u32(entries.len() as u32);
    for (first, n) in entries {
        b.u32(first).u32(n).u32(1);
    }
    b.close();
}

fn stsz(b: &mut Boxes, sizes: &[u32]) {
    b.open_full(b"stsz", 0, 0);
    if let Some(&s) = sizes.first()
        && sizes.iter().all(|x| *x == s)
    {
        b.u32(s).u32(sizes.len() as u32);
    } else {
        b.u32(0).u32(sizes.len() as u32);
        for s in sizes {
            b.u32(*s);
        }
    }
    b.close();
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Find the first box `path` (e.g. `["moov", "trak", "mdia"]`) and return its body.
    pub fn find<'a>(mut data: &'a [u8], path: &[&str]) -> Option<&'a [u8]> {
        'outer: for (depth, want) in path.iter().enumerate() {
            let mut i = 0;
            while i + 8 <= data.len() {
                let size = u32::from_be_bytes(data[i..i + 4].try_into().unwrap()) as usize;
                let (size, hdr) = if size == 1 {
                    (u64::from_be_bytes(data[i + 8..i + 16].try_into().unwrap()) as usize, 16)
                } else {
                    (size, 8)
                };
                if &data[i + 4..i + 8] == want.as_bytes() {
                    let mut body = &data[i + hdr..(i + size).min(data.len())];
                    // Skip the fixed part of container-ish boxes we descend into.
                    if depth + 1 < path.len() {
                        body = match *want {
                            "stsd" => &body[8..],
                            "avc1" | "hvc1" => &body[78..],
                            "mp4a" => &body[28..],
                            "dref" => &body[8..],
                            _ => body,
                        };
                    }
                    data = body;
                    continue 'outer;
                }
                if size < 8 {
                    return None;
                }
                i += size;
            }
            return None;
        }
        Some(data)
    }

    fn be32(b: &[u8], i: usize) -> u32 {
        u32::from_be_bytes(b[i..i + 4].try_into().unwrap())
    }

    fn track(n: u32) -> TrackBox {
        TrackBox {
            id: 1,
            timescale: 90_000,
            entry: SampleEntry::Avc { config: vec![1, 0x42, 0, 0x1e, 0xff, 0xe0, 0], width: 320, height: 240, sar: None },
            durations: vec![3000; n as usize],
            cts: (0..n as i32).map(|i| if i % 3 == 1 { 6000 } else { 0 }).collect(),
            sizes: (0..n).map(|i| 100 + i).collect(),
            sync: Some(vec![1, 31]),
            chunks: vec![(0, 30), (30, 30), (60, n - 60)],
            chunk_offsets: vec![1000, 5_000_000_000, 6_000_000_000],
            empty_edit: 3600,
            media_time: 6000,
            presented: n as u64 * 3000,
        }
    }

    #[test]
    fn boxes_nest_and_size() {
        let mut b = Boxes::default();
        b.open(b"abcd").open_full(b"efgh", 1, 7).u8(9).close().close();
        assert_eq!(b.buf, [0, 0, 0, 21, b'a', b'b', b'c', b'd', 0, 0, 0, 13, b'e', b'f', b'g', b'h', 1, 0, 0, 7, 9]);
    }

    #[test]
    fn sample_tables() {
        let m = moov(&[track(70)], true);
        assert_eq!(be32(&m, 0) as usize, m.len());
        let stbl = ["moov", "trak", "mdia", "minf", "stbl"];
        let at = |b: &str| find(&m, &[&stbl[..], &[b]].concat()).unwrap_or_else(|| panic!("no {b}"));
        // stts: one run of 70 × 3000.
        assert_eq!(&at("stts")[4..], &[0, 0, 0, 1, 0, 0, 0, 70, 0, 0, 0x0b, 0xb8]);
        // ctts: runs alternate 0/6000/0.
        let c = at("ctts");
        assert_eq!(be32(c, 4), 47); // 1 + 23 × 2 runs for 70 samples
        assert_eq!((be32(c, 8), be32(c, 12), be32(c, 16), be32(c, 20)), (1, 0, 1, 6000));
        assert_eq!(&at("stss")[4..], &[0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0, 31]);
        // stsc: 30,30 then 10 → two entries.
        let s = at("stsc");
        assert_eq!(be32(s, 4), 2);
        assert_eq!((be32(s, 8), be32(s, 12), be32(s, 20), be32(s, 24)), (1, 30, 3, 10));
        let z = at("stsz");
        assert_eq!((be32(z, 4), be32(z, 8), be32(z, 12 + 4 * 69)), (0, 70, 169));
        let co = at("co64");
        assert_eq!(be32(co, 4), 3);
        assert_eq!(u64::from_be_bytes(co[16..24].try_into().unwrap()), 5_000_000_000);
        assert!(find(&m, &[&stbl[..], &["stco"]].concat()).is_none());
        // Edit list: 40 ms empty, then 70 frames of media starting at 6000.
        let e = find(&m, &["moov", "trak", "edts", "elst"]).unwrap();
        assert_eq!(be32(e, 4), 2);
        assert_eq!((be32(e, 8), be32(e, 12) as i32), (3600, -1));
        assert_eq!((be32(e, 20), be32(e, 24)), (70 * 3000, 6000));
        let avcc = find(&m, &[&stbl[..], &["stsd", "avc1", "avcC"]].concat()).unwrap();
        assert_eq!(avcc[1], 0x42);
    }

    #[test]
    fn stco_and_constant_sizes() {
        let mut t = track(70);
        t.sizes = vec![7; 70];
        t.chunk_offsets = vec![1, 2, 3];
        t.empty_edit = 0;
        t.media_time = 0;
        t.sync = None;
        let m = moov(&[t], false);
        let stbl = ["moov", "trak", "mdia", "minf", "stbl"];
        let co = find(&m, &[&stbl[..], &["stco"]].concat()).unwrap();
        assert_eq!(&co[4..], &[0, 0, 0, 3, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3]);
        assert_eq!(&find(&m, &[&stbl[..], &["stsz"]].concat()).unwrap()[4..], &[0, 0, 0, 7, 0, 0, 0, 70]);
        assert!(find(&m, &["moov", "trak", "edts"]).is_none());
        assert!(find(&m, &[&stbl[..], &["stss"]].concat()).is_none());
    }

    #[test]
    fn large_mdat_header() {
        assert_eq!(mdat_header(10, false), [0, 0, 0, 18, b'm', b'd', b'a', b't']);
        assert_eq!(mdat_header(10, true).len(), 16);
        let h = mdat_header(5_000_000_000, false);
        assert_eq!(&h[..8], &[0, 0, 0, 1, b'm', b'd', b'a', b't']);
        assert_eq!(u64::from_be_bytes(h[8..].try_into().unwrap()), 5_000_000_016);
    }

    #[test]
    fn esds_layout() {
        let e = SampleEntry::Aac { asc: [0x12, 0x10], channels: 2, sample_rate: 44100, max_bitrate: 1, avg_bitrate: 1, buffer_size: 1 };
        let mut b = Boxes::default();
        stsd(&mut b, &e);
        let esds = find(&b.buf, &["stsd", "mp4a", "esds"]).unwrap();
        // version/flags, ES_Descriptor(3) → DecoderConfig(4) → DSI(5) = ASC, SLConfig(6).
        assert_eq!(&esds[4..7], &[3, 25, 0]);
        let dsi = esds.windows(4).position(|w| w == [5, 2, 0x12, 0x10]);
        assert!(dsi.is_some());
        assert!(esds.ends_with(&[6, 1, 2]));
    }
}
