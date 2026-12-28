//! "Never panics on hostile input": the MPEG-TS demuxer and framer, the codec parsers,
//! the TS → MP4 remuxer and the fragmented-MP4 joiner, fed thousands of damaged copies
//! of the test fixtures. Seeded, so every run sees the same inputs.

use super::*;
use crate::testutil::{Rng, mutate_bytes, mutate_in_place, no_panic};

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)).unwrap()
}

/// Demux + frame `data` in memory (whole 188-byte packets); returns the framer and how
/// many frames came out.
fn frames_in(data: &[u8], want_audio: bool) -> (Framer, Result<usize>) {
    let mut fr = Framer::default();
    let mut n = 0usize;
    let r = (|| {
        let mut d = Demux::new(want_audio);
        let mut sink = |_: Frame| -> Result<()> {
            n += 1;
            Ok(())
        };
        let mut on_pes = |pes: Pes| {
            if pes.audio {
                fr.audio(pes.pts, &pes.data, &mut sink)
            } else if let Some(c) = pes.codec {
                fr.video(c, pes, &mut sink)
            } else {
                Ok(())
            }
        };
        for p in data.chunks_exact(ts::PACKET) {
            d.packet(p, &mut on_pes)?;
        }
        d.finish(&mut on_pes)?;
        fr.flush_video(&mut sink)
    })();
    (fr, r.map(|_| n))
}

#[test]
fn ts_demuxer_and_framer_never_panic() {
    let samples = [fixture("h264_aac.ts"), fixture("hevc_aac.ts"), fixture("h264_bframes_aac.ts"), fixture("h264_ac3.ts")];
    // The fixtures demux cleanly to begin with.
    assert!(frames_in(&samples[0], true).1.unwrap() > 100);
    let mut rng = Rng::new(0x5eed_0003);
    for i in 0..400 {
        let s = &samples[i % samples.len()];
        // Damaged headers and payloads, keeping the packets aligned.
        let edits = 1 + rng.below(40);
        let data = mutate_in_place(&mut rng, s, ts::PACKET, edits);
        no_panic("MPEG-TS", &i, |_| {
            let _ = frames_in(&data, i % 2 == 0);
        });
    }
    // Short random streams of plausible packets.
    for i in 0..1500 {
        let s = &samples[i % samples.len()];
        let start = rng.below(s.len() / ts::PACKET) * ts::PACKET;
        let end = (start + ts::PACKET * (1 + rng.below(30))).min(s.len());
        let data = mutate_bytes(&mut rng, &s[start..end]);
        let mut aligned = data.clone();
        aligned.truncate(aligned.len() / ts::PACKET * ts::PACKET);
        no_panic("MPEG-TS packets", &data, |_| {
            let _ = frames_in(&aligned, true);
        });
    }
}

#[test]
fn codec_parsers_never_panic() {
    // Real parameter sets from the fixtures, plus ADTS headers and an ID3 tag.
    let (h264, _) = frames_in(&fixture("h264_aac.ts"), true);
    let (hevc, _) = frames_in(&fixture("hevc_aac.ts"), true);
    assert!(!h264.sps.is_empty() && !hevc.sps.is_empty() && !hevc.vps.is_empty());
    let body = [b"com.apple.streaming.transportStreamTimestamp\0".as_slice(), &[0, 0, 0, 1, 0, 0, 0, 7]].concat();
    let mut frame = b"PRIV".to_vec();
    frame.extend([0, 0, 0, body.len() as u8, 0, 0]);
    frame.extend(&body);
    let mut id3 = b"ID3\x04\x00\x00\x00\x00\x00".to_vec();
    id3.push(frame.len() as u8);
    id3.extend(&frame);
    let mut rng = Rng::new(0x5eed_0004);
    for i in 0..4000 {
        let h = mutate_bytes(&mut rng, &h264.sps[0]);
        let hp = mutate_bytes(&mut rng, &h264.pps[0]);
        no_panic("H.264 SPS", &h, |h| {
            if let Some(info) = codec::parse_h264_sps(h) {
                let _ = codec::avcc(std::slice::from_ref(h), std::slice::from_ref(&hp), &info);
            }
            let _ = codec::nal_units(h);
            let _ = codec::rbsp(h);
            if !h.is_empty() {
                let _ = codec::is_key_nal(VideoCodec::H264, h);
                let _ = codec::is_key_nal(VideoCodec::H265, h);
            }
        });
        let s = mutate_bytes(&mut rng, &hevc.sps[0]);
        let v = mutate_bytes(&mut rng, &hevc.vps[0]);
        no_panic("H.265 SPS", &s, |s| {
            if let Some(info) = codec::parse_h265_sps(s) {
                let _ = codec::hvcc(std::slice::from_ref(&v), std::slice::from_ref(s), &hevc.pps, &info);
            }
        });
        let n = 7 + rng.below(4);
        let a = if i % 2 == 0 { rng.bytes(n) } else { mutate_bytes(&mut rng, &[0xff, 0xf1, 0x50, 0x80, 0x2e, 0x7f, 0xfc]) };
        no_panic("ADTS header", &a, |a| {
            if let Some(h) = codec::parse_adts(a) {
                let _ = (h.asc(), h.sample_rate());
            }
        });
        let t = mutate_bytes(&mut rng, &id3);
        no_panic("ID3 tag", &t, |t| {
            if let Some(n) = codec::id3_len(t) {
                let _ = codec::id3_timestamp(&t[..n.min(t.len())]);
            }
            let _ = codec::id3_timestamp(t);
        });
        let n = rng.below(24);
        let r = rng.bytes(n);
        no_panic("bit reader", &r, |r| {
            let mut b = codec::Bits::new(r);
            while b.ue().is_some() && b.se().is_some() {}
            let _ = codec::parse_h264_sps(r);
            let _ = codec::parse_h265_sps(r);
        });
    }
}

#[test]
fn remuxer_never_panics() {
    let d = tempfile::tempdir().unwrap();
    let (v, a, p, out) = (d.path().join("v.ts"), d.path().join("a.ts"), d.path().join("p.aac"), d.path().join("out.mp4"));
    let v1 = d.path().join("v1.ts");
    let samples = [fixture("split/v0.ts"), fixture("split/v1.ts")];
    let audio_ts = fixture("split/a0.ts");
    let audio_packed = fixture("split/p0.aac");
    std::fs::write(&v1, fixture("split/v2.ts")).unwrap();
    let mut rng = Rng::new(0x5eed_0005);
    let mut remuxed = 0;
    for i in 0..200 {
        let edits = 1 + rng.below(12);
        let vd = mutate_in_place(&mut rng, &samples[i % 2], ts::PACKET, edits);
        std::fs::write(&v, &vd).unwrap();
        let audio = match i % 3 {
            0 => None,
            1 => {
                let edits = 1 + rng.below(8);
                std::fs::write(&a, mutate_in_place(&mut rng, &audio_ts, ts::PACKET, edits)).unwrap();
                Some(vec![a.clone()])
            }
            _ => {
                std::fs::write(&p, mutate_bytes(&mut rng, &audio_packed)).unwrap();
                Some(vec![p.clone()])
            }
        };
        no_panic("remux", &i, |_| {
            remuxed += remux_with(&[v.clone(), v1.clone()], audio.as_deref(), &out, i % 5 == 0).is_ok() as u32;
        });
    }
    assert!(remuxed > 40, "most damaged inputs should still remux ({remuxed})");
}

#[test]
fn fmp4_joiner_never_panics() {
    let inits = [fixture("dash/init-0.m4s"), fixture("dash/init-1.m4s")];
    let segs = [
        vec![fixture("dash/chunk-0-001.m4s"), fixture("dash/chunk-0-002.m4s"), fixture("dash/chunk-0-003.m4s")],
        vec![fixture("dash/chunk-1-001.m4s"), fixture("dash/chunk-1-002.m4s"), fixture("dash/chunk-1-004.m4s")],
    ];
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("out.mp4");
    let mut rng = Rng::new(0x5eed_0006);
    let mut joined = 0;
    for i in 0..200 {
        let tracks: Vec<fmp4::TrackInput> = (0..1 + i % 2)
            .map(|t| {
                let init = d.path().join(format!("init{t}.m4s"));
                let data = if rng.below(2) == 0 { mutate_bytes(&mut rng, &inits[t]) } else { inits[t].clone() };
                std::fs::write(&init, data).unwrap();
                let segments = (0..3)
                    .map(|k| {
                        let p = d.path().join(format!("seg{t}-{k}.m4s"));
                        let data = if rng.below(3) == 0 { mutate_bytes(&mut rng, &segs[t][k]) } else { segs[t][k].clone() };
                        std::fs::write(&p, data).unwrap();
                        p
                    })
                    .collect();
                fmp4::TrackInput { init, segments }
            })
            .collect();
        no_panic("fMP4 join", &i, |_| {
            joined += fmp4::join(&tracks, &out).is_ok() as u32;
        });
    }
    assert!(joined > 25, "some damaged inputs should still join ({joined})");
}
