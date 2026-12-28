//! Built-in TS → MP4 remuxer against real encoder output (fixtures made once with
//! ffmpeg: testsrc + sine, 160x120, 3 s). When ffprobe/ffmpeg are installed the output
//! is also checked with them; otherwise those checks are skipped.

use sdm_media::mux::{MuxError, remux, remux_with};
use std::path::{Path, PathBuf};
use std::process::Command;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

fn split(prefix: &str, ext: &str, n: usize) -> Vec<PathBuf> {
    (0..n).map(|i| fixture(&format!("split/{prefix}{i}.{ext}"))).collect()
}

/// ffmpeg/ffprobe from SDM's tools folder or PATH.
fn tool(name: &str) -> Option<PathBuf> {
    let ff = sdm_media::tools::find_ffmpeg()?;
    let p = ff.with_file_name(if cfg!(windows) { format!("{name}.exe") } else { name.to_string() });
    p.is_file().then_some(p)
}

#[derive(Debug)]
struct Probe {
    video: Option<(String, f64, u64)>,
    audio: Option<(String, f64, u64)>,
    duration: f64,
}

/// Codec, start time and packet count per stream, plus the container duration.
fn probe(path: &Path) -> Option<Probe> {
    let ffprobe = tool("ffprobe")?;
    let out = Command::new(ffprobe)
        .args(["-v", "error", "-count_packets", "-show_entries"])
        .arg("stream=codec_type,codec_name,start_time,nb_read_packets:format=duration")
        .args(["-of", "json"])
        .arg(path)
        .output()
        .ok()?;
    assert!(out.status.success(), "ffprobe failed: {}", String::from_utf8_lossy(&out.stderr));
    let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let num = |v: &serde_json::Value| v.as_str().and_then(|s| s.parse::<f64>().ok()).unwrap_or(f64::NAN);
    let mut p = Probe { video: None, audio: None, duration: num(&j["format"]["duration"]) };
    for s in j["streams"].as_array().unwrap() {
        let entry = (
            s["codec_name"].as_str().unwrap().to_string(),
            num(&s["start_time"]),
            num(&s["nb_read_packets"]) as u64,
        );
        match s["codec_type"].as_str() {
            Some("video") => p.video = Some(entry),
            Some("audio") => p.audio = Some(entry),
            _ => {}
        }
    }
    Some(p)
}

/// `ffmpeg -v error -i out.mp4 -f null -` must print nothing.
fn decodes_cleanly(path: &Path) {
    let Some(ffmpeg) = tool("ffmpeg") else { return };
    let out = Command::new(ffmpeg).args(["-v", "error", "-i"]).arg(path).args(["-f", "null", "-"]).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && err.trim().is_empty(), "decode errors in {}: {err}", path.display());
}

fn top_level_boxes(data: &[u8]) -> Vec<String> {
    let mut v = Vec::new();
    let mut i = 0usize;
    while i + 8 <= data.len() {
        let mut size = u32::from_be_bytes(data[i..i + 4].try_into().unwrap()) as u64;
        if size == 1 {
            size = u64::from_be_bytes(data[i + 8..i + 16].try_into().unwrap());
        }
        v.push(String::from_utf8_lossy(&data[i + 4..i + 8]).into_owned());
        assert!(size >= 8, "bad box size");
        i += size as usize;
    }
    assert_eq!(i, data.len(), "boxes must tile the file");
    v
}

struct Case {
    video: &'static str,
    audio: &'static str,
    duration: f64,
}

/// Remux and check against the source: codecs, duration, frame counts, A/V offset.
fn check(inputs: &[PathBuf], audio: Option<&[PathBuf]>, want: Case, source: Option<&Path>, large: bool) -> f64 {
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("out.mp4");
    let stats = remux_with(inputs, audio, &out, large).expect("remux");
    assert_eq!(stats.video, Some(want.video));
    assert!(stats.audio);
    assert!((stats.duration_secs - want.duration).abs() < 0.15, "duration {}", stats.duration_secs);
    let data = std::fs::read(&out).unwrap();
    assert_eq!(stats.size, data.len() as u64);
    // Fast start: moov before mdat.
    assert_eq!(top_level_boxes(&data), ["ftyp", "moov", "mdat"]);
    if large {
        let at = data.windows(4).position(|w| w == b"mdat").unwrap();
        assert_eq!(&data[at - 4..at], &[0, 0, 0, 1], "64-bit mdat size");
        assert!(data.windows(4).any(|w| w == b"co64"));
        assert!(!data.windows(4).any(|w| w == b"stco"));
    }

    let Some(p) = probe(&out) else {
        eprintln!("ffprobe not found: skipping stream checks");
        return f64::NAN;
    };
    let (vc, vs, vn) = p.video.clone().expect("video stream");
    let (ac, as_, an) = p.audio.clone().expect("audio stream");
    assert_eq!(vc, want.video);
    assert_eq!(ac, want.audio);
    assert!((p.duration - want.duration).abs() < 0.15, "container duration {}", p.duration);
    let offset = vs - as_;
    assert!(offset.abs() <= 0.050, "A/V start offset {offset:.3}s: {p:?}");
    if let Some(src) = source.and_then(probe) {
        let (_, svs, svn) = src.video.unwrap();
        let (_, sas, san) = src.audio.unwrap();
        // Same relative start as the source (within a millisecond or two of rounding),
        // and no frames lost.
        assert!((offset - (svs - sas)).abs() <= 0.002, "offset {offset:.4} vs source {:.4}", svs - sas);
        assert_eq!((vn, an), (svn, san), "packet counts");
    }
    decodes_cleanly(&out);
    offset
}

#[test]
fn h264_aac() {
    let f = fixture("h264_aac.ts");
    let off = check(std::slice::from_ref(&f), None, Case { video: "h264", audio: "aac", duration: 3.0 }, Some(&f), false);
    eprintln!("h264_aac: A/V offset {:.1} ms", off * 1000.0);
}

#[test]
fn h264_bframes_use_ctts_and_edit_list() {
    let f = fixture("h264_bframes_aac.ts");
    let off = check(std::slice::from_ref(&f), None, Case { video: "h264", audio: "aac", duration: 3.0 }, Some(&f), false);
    eprintln!("h264 B-frames: A/V offset {:.1} ms", off * 1000.0);
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("b.mp4");
    remux(&[f], None, &out).unwrap();
    let data = std::fs::read(&out).unwrap();
    for b in [b"ctts", b"elst", b"stss", b"avcC"] {
        assert!(data.windows(4).any(|w| w == b), "missing {}", String::from_utf8_lossy(b));
    }
}

#[test]
fn hevc_aac() {
    let f = fixture("hevc_aac.ts");
    let off = check(std::slice::from_ref(&f), None, Case { video: "hevc", audio: "aac", duration: 3.0 }, Some(&f), false);
    eprintln!("hevc: A/V offset {:.1} ms", off * 1000.0);
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("h.mp4");
    remux(&[f], None, &out).unwrap();
    let data = std::fs::read(&out).unwrap();
    assert!(data.windows(4).any(|w| w == b"hvc1") && data.windows(4).any(|w| w == b"hvcC"));
}

#[test]
fn large_file_layout() {
    // co64 + 64-bit mdat size, as used past 4 GB.
    let f = fixture("h264_bframes_aac.ts");
    check(std::slice::from_ref(&f), None, Case { video: "h264", audio: "aac", duration: 3.0 }, Some(&f), true);
}

#[test]
fn timestamps_wrapping_past_33_bits() {
    let f = fixture("h264_aac_wrap.ts");
    check(&[f], None, Case { video: "h264", audio: "aac", duration: 3.0 }, None, false);
}

#[test]
fn discontinuity_between_segments_is_spliced() {
    // The same clip twice: timestamps jump back 3 s at the boundary.
    let f = fixture("h264_aac.ts");
    let off = check(&[f.clone(), f.clone(), f], None, Case { video: "h264", audio: "aac", duration: 9.0 }, None, false);
    eprintln!("3 x spliced: A/V offset {:.1} ms", off * 1000.0);
}

#[test]
fn separate_ts_audio_rendition() {
    let v = split("v", "ts", 3);
    let a = split("a", "ts", 4);
    let off = check(&v, Some(&a), Case { video: "h264", audio: "aac", duration: 3.0 }, None, false);
    eprintln!("TS audio rendition: A/V offset {:.1} ms", off * 1000.0);
}

#[test]
fn separate_packed_audio_rendition() {
    let v = split("v", "ts", 3);
    let a = split("p", "aac", 4);
    let off = check(&v, Some(&a), Case { video: "h264", audio: "aac", duration: 3.0 }, None, false);
    eprintln!("packed audio rendition: A/V offset {:.1} ms", off * 1000.0);
}

#[test]
fn unsupported_audio_codec_is_reported() {
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("x.mp4");
    let e = remux(&[fixture("h264_ac3.ts")], None, &out).unwrap_err();
    assert!(matches!(&e, MuxError::Unsupported(s) if s.contains("AC-3")), "{e}");
    assert_eq!(e.to_string(), "unsupported codec: AC-3 audio");
    assert!(!out.exists(), "partial output left behind");
    // With a separate AAC rendition the AC-3 track is not needed.
    let v = [fixture("h264_ac3.ts")];
    let a = split("a", "ts", 4);
    remux(&v, Some(&a), &out).unwrap();
}

#[test]
fn not_ts_is_invalid() {
    let d = tempfile::tempdir().unwrap();
    let junk = d.path().join("junk.ts");
    std::fs::write(&junk, (0..200_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect::<Vec<_>>()).unwrap();
    let out = d.path().join("x.mp4");
    assert!(matches!(remux(&[junk], None, &out), Err(MuxError::Invalid(_))));
    assert!(!out.exists());
}

#[test]
fn audio_only_stream() {
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("a.mp4");
    let stats = remux(&split("a", "ts", 4), None, &out).unwrap();
    assert_eq!((stats.video, stats.audio), (None, true));
    assert!((stats.duration_secs - 3.0).abs() < 0.15, "{}", stats.duration_secs);
    if let Some(p) = probe(&out) {
        assert!(p.video.is_none());
        assert_eq!(p.audio.unwrap().0, "aac");
    }
    decodes_cleanly(&out);
}
