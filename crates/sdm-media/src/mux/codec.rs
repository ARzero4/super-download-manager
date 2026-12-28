//! Elementary-stream helpers: H.264/H.265 NAL units and parameter sets
//! (→ `avcC`/`hvcC`), AAC in ADTS (→ AudioSpecificConfig), ID3 timestamps.

use super::ts::VideoCodec;

// ------------------------------------------------------------------ bits

/// Remove emulation-prevention bytes (`00 00 03` → `00 00`).
pub fn rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

pub struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Bits { data, pos: 0 }
    }

    pub fn u(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = *self.data.get(self.pos / 8)?;
            v = (v << 1) | ((byte >> (7 - self.pos % 8)) & 1) as u32;
            self.pos += 1;
        }
        Some(v)
    }

    pub fn flag(&mut self) -> Option<bool> {
        self.u(1).map(|b| b == 1)
    }

    pub fn skip(&mut self, n: usize) -> Option<()> {
        self.pos += n;
        (self.pos <= self.data.len() * 8).then_some(())
    }

    /// Exp-Golomb unsigned.
    pub fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some(((1u64 << zeros) - 1 + self.u(zeros)? as u64) as u32)
    }

    pub fn se(&mut self) -> Option<i32> {
        let k = self.ue()? as i64;
        Some(if k % 2 == 1 { ((k + 1) / 2) as i32 } else { -(k / 2) as i32 })
    }
}

// ------------------------------------------------------------------ NAL units

/// Split an Annex-B byte stream into NAL units (start codes and trailing zeros removed).
pub fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut i = 2;
    let n = data.len();
    let mut start: Option<usize> = None;
    // Find each 0x01 and check for the two zeros before it.
    while i < n {
        let Some(k) = data[i..].iter().position(|&b| b == 1) else { break };
        i += k;
        if data[i - 1] == 0 && data[i - 2] == 0 {
            if let Some(s) = start {
                push_nal(&mut out, &data[s..i - 2]);
            }
            start = Some(i + 1);
        }
        i += 1;
    }
    if let Some(s) = start {
        push_nal(&mut out, &data[s..]);
    }
    out
}

fn push_nal<'a>(out: &mut Vec<&'a [u8]>, mut nal: &'a [u8]) {
    while let [rest @ .., 0] = nal {
        nal = rest;
    }
    if !nal.is_empty() {
        out.push(nal);
    }
}

pub fn nal_type(codec: VideoCodec, nal: &[u8]) -> u8 {
    match codec {
        VideoCodec::H264 => nal[0] & 0x1f,
        VideoCodec::H265 => (nal[0] >> 1) & 0x3f,
    }
}

/// Parameter-set role of a NAL unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Param {
    Vps,
    Sps,
    Pps,
}

pub fn param_kind(codec: VideoCodec, t: u8) -> Option<Param> {
    match (codec, t) {
        (VideoCodec::H264, 7) => Some(Param::Sps),
        (VideoCodec::H264, 8) => Some(Param::Pps),
        (VideoCodec::H265, 32) => Some(Param::Vps),
        (VideoCodec::H265, 33) => Some(Param::Sps),
        (VideoCodec::H265, 34) => Some(Param::Pps),
        _ => None,
    }
}

pub fn is_aud(codec: VideoCodec, t: u8) -> bool {
    matches!((codec, t), (VideoCodec::H264, 9) | (VideoCodec::H265, 35))
}

/// Does this NAL make its access unit a random-access point?
pub fn is_key_nal(codec: VideoCodec, nal: &[u8]) -> bool {
    match codec {
        VideoCodec::H264 => match nal[0] & 0x1f {
            5 => true,
            // SEI whose first message is a recovery point (open-GOP streams).
            6 => nal.get(1) == Some(&6),
            _ => false,
        },
        VideoCodec::H265 => (16..=21).contains(&((nal[0] >> 1) & 0x3f)),
    }
}

/// Video properties read from the sequence parameter set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpsInfo {
    pub width: u32,
    pub height: u32,
    pub chroma_format: u32,
    pub bit_depth_luma: u32,
    pub bit_depth_chroma: u32,
    /// Sample aspect ratio, when signalled and not square.
    pub sar: Option<(u32, u32)>,
    /// H.265: sps_max_sub_layers_minus1 + 1, temporal_id_nesting.
    pub temporal_layers: u32,
    pub temporal_nested: bool,
}

const SAR_TABLE: [(u32, u32); 17] = [
    (0, 0),
    (1, 1),
    (12, 11),
    (10, 11),
    (16, 11),
    (40, 33),
    (24, 11),
    (20, 11),
    (32, 11),
    (80, 33),
    (18, 11),
    (15, 11),
    (64, 33),
    (160, 99),
    (4, 3),
    (3, 2),
    (2, 1),
];

fn read_sar(b: &mut Bits) -> Option<Option<(u32, u32)>> {
    if !b.flag()? {
        return Some(None);
    }
    let idc = b.u(8)?;
    let sar = if idc == 255 { (b.u(16)?, b.u(16)?) } else { *SAR_TABLE.get(idc as usize).unwrap_or(&(0, 0)) };
    Some(Some(sar).filter(|(w, h)| *w > 0 && *h > 0 && w != h))
}

pub fn parse_h264_sps(nal: &[u8]) -> Option<SpsInfo> {
    let r = rbsp(nal.get(1..)?);
    let mut b = Bits::new(&r);
    let profile = b.u(8)?;
    b.skip(16)?;
    b.ue()?;
    let mut info = SpsInfo { chroma_format: 1, bit_depth_luma: 8, bit_depth_chroma: 8, temporal_layers: 1, ..Default::default() };
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        info.chroma_format = b.ue()?;
        if info.chroma_format == 3 {
            b.skip(1)?;
        }
        // Untrusted values: arithmetic below is checked (or done wide) so a hostile SPS
        // is a parse failure, not an overflow.
        info.bit_depth_luma = b.ue()?.checked_add(8)?;
        info.bit_depth_chroma = b.ue()?.checked_add(8)?;
        b.skip(1)?;
        if b.flag()? {
            for i in 0..if info.chroma_format == 3 { 12 } else { 8 } {
                if b.flag()? {
                    let size = if i < 6 { 16 } else { 64 };
                    let (mut last, mut next) = (8i64, 8i64);
                    for _ in 0..size {
                        if next != 0 {
                            next = (last + b.se()? as i64 + 256).rem_euclid(256);
                        }
                        if next != 0 {
                            last = next;
                        }
                    }
                }
            }
        }
    }
    b.ue()?; // log2_max_frame_num_minus4
    match b.ue()? {
        0 => {
            b.ue()?;
        }
        1 => {
            b.skip(1)?;
            b.se()?;
            b.se()?;
            for _ in 0..b.ue()? {
                b.se()?;
            }
        }
        _ => {}
    }
    b.ue()?; // max_num_ref_frames
    b.skip(1)?;
    let w_mbs = b.ue()?.checked_add(1)?;
    let h_units = b.ue()?.checked_add(1)?;
    let frame_mbs_only = b.flag()?;
    if !frame_mbs_only {
        b.skip(1)?;
    }
    b.skip(1)?;
    let (mut cl, mut cr, mut ct, mut cb) = (0, 0, 0, 0);
    if b.flag()? {
        (cl, cr, ct, cb) = (b.ue()?, b.ue()?, b.ue()?, b.ue()?);
    }
    let fm = if frame_mbs_only { 1 } else { 2 };
    let (ux, uy) = match info.chroma_format {
        0 => (1, fm),
        1 => (2, 2 * fm),
        2 => (2, fm),
        _ => (1, fm),
    };
    let crop = |unit: u32, a: u32, b: u32| a.checked_add(b)?.checked_mul(unit);
    info.width = w_mbs.checked_mul(16)?.checked_sub(crop(ux, cl, cr)?)?;
    info.height = h_units.checked_mul(16 * fm)?.checked_sub(crop(uy, ct, cb)?)?;
    if b.flag().unwrap_or(false) {
        info.sar = read_sar(&mut b).flatten();
    }
    Some(info)
}

pub fn parse_h265_sps(nal: &[u8]) -> Option<SpsInfo> {
    let r = rbsp(nal.get(2..)?);
    let mut b = Bits::new(&r);
    b.skip(4)?;
    let max_sub = b.u(3)?;
    let nested = b.flag()?;
    b.skip(96)?; // general profile_tier_level
    let mut flags = Vec::new();
    for _ in 0..max_sub {
        flags.push((b.flag()?, b.flag()?));
    }
    if max_sub > 0 {
        b.skip(2 * (8 - max_sub as usize))?;
    }
    for (p, l) in flags {
        if p {
            b.skip(88)?;
        }
        if l {
            b.skip(8)?;
        }
    }
    b.ue()?;
    let chroma = b.ue()?;
    if chroma == 3 {
        b.skip(1)?;
    }
    let mut w = b.ue()?;
    let mut h = b.ue()?;
    if b.flag()? {
        let (sw, sh) = match chroma {
            1 => (2, 2),
            2 => (2, 1),
            _ => (1, 1),
        };
        let (l, rr, t, bb) = (b.ue()?, b.ue()?, b.ue()?, b.ue()?);
        w = w.checked_sub(l.checked_add(rr)?.checked_mul(sw)?)?;
        h = h.checked_sub(t.checked_add(bb)?.checked_mul(sh)?)?;
    }
    Some(SpsInfo {
        width: w,
        height: h,
        chroma_format: chroma,
        bit_depth_luma: b.ue()?.checked_add(8)?,
        bit_depth_chroma: b.ue()?.checked_add(8)?,
        sar: None,
        temporal_layers: max_sub + 1,
        temporal_nested: nested,
    })
}

/// `AVCDecoderConfigurationRecord` (the body of an `avcC` box).
pub fn avcc(sps: &[Vec<u8>], pps: &[Vec<u8>], info: &SpsInfo) -> Vec<u8> {
    let s0 = &sps[0];
    let mut v = vec![1, s0[1], s0[2], s0[3], 0xff, 0xe0 | sps.len() as u8];
    for s in sps {
        v.extend((s.len() as u16).to_be_bytes());
        v.extend_from_slice(s);
    }
    v.push(pps.len() as u8);
    for p in pps {
        v.extend((p.len() as u16).to_be_bytes());
        v.extend_from_slice(p);
    }
    if matches!(s0[1], 100 | 110 | 122 | 144) {
        v.push(0xfc | (info.chroma_format & 3) as u8);
        v.push(0xf8 | (info.bit_depth_luma.saturating_sub(8) & 7) as u8);
        v.push(0xf8 | (info.bit_depth_chroma.saturating_sub(8) & 7) as u8);
        v.push(0);
    }
    v
}

/// `HEVCDecoderConfigurationRecord` (the body of an `hvcC` box).
pub fn hvcc(vps: &[Vec<u8>], sps: &[Vec<u8>], pps: &[Vec<u8>], info: &SpsInfo) -> Option<Vec<u8>> {
    let r = rbsp(sps.first()?.get(2..)?);
    let ptl = r.get(1..13)?; // profile_space..general_level_idc
    let mut v = vec![1];
    v.extend_from_slice(ptl);
    v.extend([0xf0, 0x00, 0xfc, 0xfc | (info.chroma_format & 3) as u8]);
    v.push(0xf8 | (info.bit_depth_luma.saturating_sub(8) & 7) as u8);
    v.push(0xf8 | (info.bit_depth_chroma.saturating_sub(8) & 7) as u8);
    v.extend([0, 0]); // avgFrameRate
    v.push(((info.temporal_layers & 7) << 3) as u8 | (info.temporal_nested as u8) << 2 | 3);
    let arrays: Vec<(u8, &[Vec<u8>])> = [(32u8, vps), (33, sps), (34, pps)].into_iter().filter(|(_, a)| !a.is_empty()).collect();
    v.push(arrays.len() as u8);
    for (t, a) in arrays {
        v.push(0x80 | t);
        v.extend((a.len() as u16).to_be_bytes());
        for n in a {
            v.extend((n.len() as u16).to_be_bytes());
            v.extend_from_slice(n);
        }
    }
    Some(v)
}

// ------------------------------------------------------------------ AAC / ADTS

pub const AAC_RATES: [u32; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdtsHeader {
    /// MPEG-4 audio object type (2 = AAC-LC).
    pub object_type: u8,
    pub rate_index: u8,
    pub channels: u8,
    pub header_len: usize,
    pub frame_len: usize,
    pub raw_blocks: u8,
}

impl AdtsHeader {
    pub fn sample_rate(&self) -> u32 {
        AAC_RATES.get(self.rate_index as usize).copied().unwrap_or(0)
    }

    /// Two-byte AudioSpecificConfig.
    pub fn asc(&self) -> [u8; 2] {
        [(self.object_type << 3) | (self.rate_index >> 1), ((self.rate_index & 1) << 7) | (self.channels << 3)]
    }
}

pub fn parse_adts(b: &[u8]) -> Option<AdtsHeader> {
    if b.len() < 7 || b[0] != 0xff || b[1] & 0xf6 != 0xf0 {
        return None;
    }
    let protection_absent = b[1] & 1 == 1;
    let h = AdtsHeader {
        object_type: (b[2] >> 6) + 1,
        rate_index: (b[2] >> 2) & 0x0f,
        channels: ((b[2] & 1) << 2) | (b[3] >> 6),
        header_len: if protection_absent { 7 } else { 9 },
        frame_len: (((b[3] & 3) as usize) << 11) | ((b[4] as usize) << 3) | ((b[5] as usize) >> 5),
        raw_blocks: b[6] & 3,
    };
    (h.rate_index < 13 && h.frame_len > h.header_len).then_some(h)
}

/// Length of an ID3v2 tag at the start of `b`, if there is one.
pub fn id3_len(b: &[u8]) -> Option<usize> {
    if b.len() < 10 || &b[..3] != b"ID3" {
        return None;
    }
    let size = b[6..10].iter().fold(0usize, |a, &x| (a << 7) | (x & 0x7f) as usize);
    let footer = if b[5] & 0x10 != 0 { 10 } else { 0 };
    Some(10 + size + footer)
}

/// The HLS packed-audio timestamp (`com.apple.streaming.transportStreamTimestamp`) in an ID3 tag.
pub fn id3_timestamp(tag: &[u8]) -> Option<u64> {
    const OWNER: &[u8] = b"com.apple.streaming.transportStreamTimestamp\0";
    let major = *tag.get(3)?;
    let mut i = 10;
    while i + 10 <= tag.len() {
        let id = &tag[i..i + 4];
        if id[0] == 0 {
            break;
        }
        let sz = &tag[i + 4..i + 8];
        let size = if major >= 4 {
            sz.iter().fold(0usize, |a, &x| (a << 7) | (x & 0x7f) as usize)
        } else {
            u32::from_be_bytes(sz.try_into().ok()?) as usize
        };
        let body = tag.get(i + 10..i + 10 + size)?;
        if id == b"PRIV" && body.starts_with(OWNER) && body.len() >= OWNER.len() + 8 {
            let t = u64::from_be_bytes(body[OWNER.len()..OWNER.len() + 8].try_into().ok()?);
            return Some(t & ((1 << 33) - 1));
        }
        i += 10 + size;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exp_golomb() {
        // 1 | 010 | 011 | 00100 | 00101 → ue 0,1,2,3,4
        let d = [0b1010_0110, 0b0100_0010, 0b1000_0000];
        let mut b = Bits::new(&d);
        assert_eq!((b.ue(), b.ue(), b.ue(), b.ue(), b.ue()), (Some(0), Some(1), Some(2), Some(3), Some(4)));
        let mut b = Bits::new(&d);
        assert_eq!((b.se(), b.se(), b.se(), b.se(), b.se()), (Some(0), Some(1), Some(-1), Some(2), Some(-2)));
        assert_eq!(Bits::new(&[0, 0, 0, 0, 0]).ue(), None);
    }

    #[test]
    fn emulation_prevention() {
        assert_eq!(rbsp(&[0, 0, 3, 1, 0, 0, 3, 0, 3]), vec![0, 0, 1, 0, 0, 0, 3]);
    }

    #[test]
    fn annexb_split() {
        let d = [0, 0, 0, 1, 9, 0xf0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3, 0, 0];
        assert_eq!(nal_units(&d), vec![&[9u8, 0xf0][..], &[0x67, 1, 2], &[0x68, 3]]);
        assert!(nal_units(&[1, 2, 3]).is_empty());
    }

    #[test]
    fn h264_sps_dimensions() {
        // x264 1280x720 High profile SPS.
        let sps = [
            0x67, 0x64, 0x00, 0x1f, 0xac, 0xd9, 0x40, 0x50, 0x05, 0xbb, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00, 0x00,
            0x03, 0x03, 0x20, 0xf1, 0x83, 0x19, 0x60,
        ];
        let i = parse_h264_sps(&sps).unwrap();
        assert_eq!((i.width, i.height, i.chroma_format, i.bit_depth_luma), (1280, 720, 1, 8));
        let c = avcc(&[sps.to_vec()], &[vec![0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0]], &i);
        assert_eq!(&c[..6], &[1, 0x64, 0x00, 0x1f, 0xff, 0xe1]);
        assert_eq!(c.len(), 6 + 2 + sps.len() + 1 + 2 + 6 + 4);
        // 1920x1080 with cropping (Baseline).
        let sps = [0x67, 0x42, 0xc0, 0x28, 0xda, 0x01, 0xe0, 0x08, 0x9f, 0x96, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xc8, 0xf1, 0x83, 0x2a];
        let i = parse_h264_sps(&sps).unwrap();
        assert_eq!((i.width, i.height), (1920, 1080));
    }

    #[test]
    fn adts_and_asc() {
        // AAC-LC, 44.1 kHz, stereo, 7-byte header, frame 0x173 bytes.
        let h = parse_adts(&[0xff, 0xf1, 0x50, 0x80, 0x2e, 0x7f, 0xfc]).unwrap();
        assert_eq!((h.object_type, h.sample_rate(), h.channels, h.header_len, h.frame_len), (2, 44100, 2, 7, 0x173));
        assert_eq!(h.asc(), [0x12, 0x10]);
        assert!(parse_adts(&[0xff, 0xe1, 0x50, 0x80, 0x2e, 0x7f, 0xfc]).is_none());
    }

    #[test]
    fn id3_priv_timestamp() {
        let body = [b"com.apple.streaming.transportStreamTimestamp\0".as_slice(), &[0, 0, 0, 1, 0, 0, 0, 7]].concat();
        let mut frame = b"PRIV".to_vec();
        frame.extend([0, 0, 0, body.len() as u8, 0, 0]);
        frame.extend(&body);
        let mut tag = b"ID3\x04\x00\x00\x00\x00\x00".to_vec();
        tag.push(frame.len() as u8);
        tag.extend(&frame);
        assert_eq!(id3_len(&tag), Some(tag.len()));
        assert_eq!(id3_timestamp(&tag), Some((1 << 32) + 7));
    }
}
