//! Video quality: what a video offers (yt-dlp's format list, an HLS master playlist's
//! variants) and how a download's chosen quality is passed on.
//!
//! A download stores a quality key: none (the default from Settings, "Highest video
//! quality"), "best" (no limit), "h1080" (at most 1080 lines) or "audio" (sound only;
//! "audio-mp3", "audio-m4a" and "audio-opus" also convert it, see [`audio_preset`]).

use crate::playlist::{Master, Playlist};
use crate::{dash, playlist};
use sdm_engine::http::{header_map, response_error};
use sdm_engine::{Error, Result, reqwest};
use sdm_proto::{MediaChoice, MediaChoices};
use std::collections::BTreeMap;

/// The height a quality key caps at (`default_max` = the Settings limit, 0 = none).
pub fn max_height(quality: Option<&str>, default_max: u32) -> Option<u32> {
    match quality.map(str::trim).filter(|q| !q.is_empty()) {
        None => Some(default_max).filter(|h| *h > 0),
        Some("best") => None,
        Some(q) if is_audio(Some(q)) => None,
        Some(q) => q.strip_prefix('h').and_then(|h| h.parse().ok()).filter(|h: &u32| *h > 0).or(Some(default_max).filter(|h| *h > 0)),
    }
}

/// A sound-only quality key ("audio", "audio-mp3", …).
pub fn is_audio(quality: Option<&str>) -> bool {
    quality.map(str::trim).is_some_and(|q| q == "audio" || q.starts_with("audio-"))
}

/// The audio format to convert a sound-only download to: the one in the key
/// ("audio-mp3"), else `default` (Settings) for plain "audio". None = keep the original.
pub fn audio_preset(quality: Option<&str>, default: &str) -> Option<String> {
    let q = quality.map(str::trim)?;
    let fmt = match q.strip_prefix("audio-") {
        Some(f) => f,
        None if q == "audio" => default.trim(),
        None => return None,
    };
    let fmt = fmt.to_ascii_lowercase();
    matches!(fmt.as_str(), "mp3" | "m4a" | "opus").then_some(fmt)
}

/// The yt-dlp `-f` selector for a quality key.
pub fn ytdlp_format(quality: Option<&str>, default_max: u32, ffmpeg: bool) -> String {
    if is_audio(quality) {
        // m4a plays everywhere; any audio otherwise; a combined file as a last resort.
        return "ba[ext=m4a]/ba/b".into();
    }
    match (max_height(quality, default_max), ffmpeg) {
        // Separate video + audio streams need ffmpeg to be joined.
        (Some(h), true) => format!("bv*[height<={h}]+ba/b[height<={h}]/bv*+ba/b"),
        (Some(h), false) => format!("b[height<={h}]/b"),
        (None, true) => "bv*+ba/b".into(),
        (None, false) => "b".into(),
    }
}

fn human(n: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{n} B") } else { format!("{v:.1} {}", U[i]) }
}

/// Choices from `yt-dlp -J` output: one per available height (best format at that height
/// plus the best audio), and "Audio only". Sizes are yt-dlp's (exact or estimated).
pub fn from_ytdlp_json(v: &serde_json::Value) -> MediaChoices {
    let formats = v.get("formats").and_then(|f| f.as_array()).cloned().unwrap_or_default();
    // yt-dlp's size, else the bitrate over the video's length (YouTube's HLS formats,
    // often the highest bitrate at a height, come without a size).
    let duration = v.get("duration").and_then(|x| x.as_f64()).filter(|d| *d > 0.0);
    let size = |f: &serde_json::Value| {
        f.get("filesize")
            .and_then(|x| x.as_u64())
            .or_else(|| f.get("filesize_approx").and_then(|x| x.as_f64()).map(|x| x as u64))
            .or_else(|| Some(f.get("tbr")?.as_f64()? * 125.0 * duration?).filter(|b| *b >= 1.0).map(|b| b as u64))
    };
    let codec = |f: &serde_json::Value, k: &str| f.get(k).and_then(|x| x.as_str()).filter(|c| *c != "none").map(|c| c.split('.').next().unwrap_or(c).to_string());
    let tbr = |f: &serde_json::Value| f.get("tbr").and_then(|x| x.as_f64()).unwrap_or(0.0);
    // Best audio-only stream.
    let audio = formats.iter().filter(|f| codec(f, "acodec").is_some() && codec(f, "vcodec").is_none()).max_by(|a, b| tbr(a).total_cmp(&tbr(b)));
    // Best video per height (the one with the highest bitrate).
    let mut by_height: BTreeMap<u32, &serde_json::Value> = BTreeMap::new();
    for f in &formats {
        let Some(h) = f.get("height").and_then(|x| x.as_u64()).map(|h| h as u32).filter(|h| *h > 0) else { continue };
        if codec(f, "vcodec").is_none() {
            continue;
        }
        let better = by_height.get(&h).is_none_or(|cur| tbr(f) > tbr(cur));
        if better {
            by_height.insert(h, f);
        }
    }
    let mut choices: Vec<MediaChoice> = by_height
        .iter()
        .rev()
        .map(|(&h, f)| {
            let joined = codec(f, "acodec").is_some();
            let total = match (size(f), joined, audio.and_then(size)) {
                (Some(v), true, _) => Some(v),
                (Some(v), false, Some(a)) => Some(v.saturating_add(a)),
                (v, _, _) => v,
            };
            let mut detail = vec![f.get("ext").and_then(|x| x.as_str()).unwrap_or("").to_string()];
            detail.extend(codec(f, "vcodec"));
            if let Some(fps) = f.get("fps").and_then(|x| x.as_f64()).filter(|x| *x > 30.0) {
                detail.push(format!("{fps:.0} fps"));
            }
            if let Some(t) = total {
                detail.push(format!("~{}", human(t)));
            }
            MediaChoice { key: format!("h{h}"), label: format!("{h}p"), detail: detail.into_iter().filter(|d| !d.is_empty()).collect::<Vec<_>>().join(" · "), size: total }
        })
        .collect();
    if let Some(a) = audio {
        let mut detail = vec![a.get("ext").and_then(|x| x.as_str()).unwrap_or("").to_string()];
        detail.extend(codec(a, "acodec"));
        if let Some(t) = size(a) {
            detail.push(format!("~{}", human(t)));
        }
        choices.push(MediaChoice { key: "audio".into(), label: "Audio only".into(), detail: detail.into_iter().filter(|d| !d.is_empty()).collect::<Vec<_>>().join(" · "), size: size(a) });
    }
    MediaChoices { title: v.get("title").and_then(|t| t.as_str()).map(str::to_string), choices, ..Default::default() }
}

/// Choices from an HLS master playlist: one per height (the highest bitrate at that
/// height). `seconds` (the stream's length) turns bitrates into sizes.
pub fn from_hls_master(m: &Master, seconds: Option<f64>) -> Vec<MediaChoice> {
    let mut by_height: BTreeMap<u32, u64> = BTreeMap::new();
    for v in &m.variants {
        if let Some((_, h)) = v.resolution {
            let b = by_height.entry(h).or_default();
            *b = (*b).max(v.bandwidth);
        }
    }
    by_height
        .iter()
        .rev()
        .map(|(&h, &bw)| {
            let size = seconds.map(|s| (bw as f64 * s / 8.0) as u64);
            let mut detail = format!("{:.1} Mb/s", bw as f64 / 1e6);
            if let Some(sz) = size {
                detail += &format!(" · ~{}", human(sz));
            }
            MediaChoice { key: format!("h{h}"), label: format!("{h}p"), detail, size }
        })
        .collect()
}

/// Choices from a DASH manifest: one per video height (the highest bitrate at that
/// height, plus the audio that would go with it) and "Audio only" when there is a
/// separate audio track. Sizes come from bitrate × length.
pub fn from_dash(mpd: &dash::Mpd) -> Vec<MediaChoice> {
    let Ok(period) = dash::check(mpd) else { return Vec::new() };
    let seconds = period.duration.or(mpd.duration);
    let audio = dash::pick(period, None, true, None).ok().and_then(|p| p.audio);
    let audio_bw = audio.map_or(0, |a| a.bandwidth);
    let mut by_height: BTreeMap<u32, &dash::Representation> = BTreeMap::new();
    for s in period.sets.iter().filter(|s| s.kind == dash::ContentKind::Video && !s.trick) {
        for r in &s.reps {
            let Some(h) = r.height.filter(|h| *h > 0) else { continue };
            if by_height.get(&h).is_none_or(|cur| r.bandwidth > cur.bandwidth) {
                by_height.insert(h, r);
            }
        }
    }
    let size = |bw: u64| seconds.map(|s| (bw as f64 * s / 8.0) as u64);
    let mut out: Vec<MediaChoice> = by_height
        .iter()
        .rev()
        .map(|(&h, r)| {
            let bw = r.bandwidth.saturating_add(audio_bw);
            let mut detail = vec![];
            detail.extend(r.codecs.as_deref().and_then(|c| c.split('.').next()).map(str::to_string));
            detail.push(format!("{:.1} Mb/s", bw as f64 / 1e6));
            detail.extend(size(bw).map(|s| format!("~{}", human(s))));
            MediaChoice { key: format!("h{h}"), label: format!("{h}p"), detail: detail.join(" · "), size: size(bw) }
        })
        .collect();
    if let Some(a) = audio.filter(|_| !out.is_empty()) {
        let mut detail = vec![];
        detail.extend(a.codecs.as_deref().and_then(|c| c.split('.').next()).map(str::to_string));
        detail.push(format!("{:.0} kb/s", a.bandwidth as f64 / 1e3));
        detail.extend(size(a.bandwidth).map(|s| format!("~{}", human(s))));
        out.push(MediaChoice { key: "audio".into(), label: "Audio only".into(), detail: detail.join(" · "), size: size(a.bandwidth) });
    }
    out
}

/// What a video page offers, from yt-dlp's reading of it (kept and shared with the
/// download that follows, see [`crate::info`]).
pub async fn ytdlp_choices(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
    net: &crate::ytdlp::ToolNet,
) -> Result<MediaChoices> {
    let json = crate::info::read(client, url, headers, net).await?;
    let v: serde_json::Value = serde_json::from_slice(&json).map_err(|e| Error::Tool(format!("unexpected yt-dlp output: {e}")))?;
    Ok(from_ytdlp_json(&v))
}

/// What an HLS stream offers: its master playlist's variants, with sizes estimated from
/// the length of the best variant.
pub async fn hls_choices(client: &reqwest::Client, url: &str, headers: &[(String, String)]) -> Result<MediaChoices> {
    let headers = header_map(headers);
    let get = |u: url::Url| {
        let (client, headers) = (client.clone(), headers.clone());
        async move {
            let r = client.get(u).headers(headers).send().await?;
            if !r.status().is_success() {
                return Err(response_error(r.status(), r.headers()));
            }
            let final_url = r.url().clone();
            Ok::<_, Error>((r.text().await?, final_url))
        }
    };
    let u = url::Url::parse(url).map_err(|e| Error::Protocol(e.to_string()))?;
    let (text, final_url) = get(u).await?;
    match playlist::parse(&text, &final_url).map_err(Error::Protocol)? {
        Playlist::Master(m) if !m.variants.is_empty() => {
            let best = playlist::best_variant(&m, None).uri.clone();
            let seconds = match get(best).await {
                Ok((t, fu)) => match playlist::parse(&t, &fu) {
                    Ok(Playlist::Media(media)) if media.ended => Some(media.segments.iter().map(|s| s.duration).sum()),
                    _ => None,
                },
                Err(_) => None,
            };
            Ok(MediaChoices { choices: from_hls_master(&m, seconds), ..Default::default() })
        }
        // A single-quality stream: nothing to choose.
        _ => Ok(MediaChoices::default()),
    }
}

/// What a DASH stream offers: its video heights (and audio only).
pub async fn dash_choices(client: &reqwest::Client, url: &str, headers: &[(String, String)]) -> Result<MediaChoices> {
    let u = url::Url::parse(url).map_err(|e| Error::Protocol(e.to_string()))?;
    let r = client.get(u).headers(header_map(headers)).send().await?;
    if !r.status().is_success() {
        return Err(response_error(r.status(), r.headers()));
    }
    let final_url = r.url().clone();
    let mpd = dash::parse(&r.text().await?, &final_url).map_err(Error::Protocol)?;
    Ok(MediaChoices { choices: from_dash(&mpd), ..Default::default() })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Live: SDM's own path to a YouTube page's qualities (installs yt-dlp and Deno into
    /// the tools folder if missing). The video is Blender's "Big Buck Bunny" (CC BY 3.0);
    /// only the format list is read, nothing is downloaded.
    /// `cargo test -p sdm-media --lib -- --ignored live_youtube --nocapture`
    #[tokio::test]
    #[ignore]
    async fn live_youtube_lists_full_hd_and_above() {
        let client = reqwest::Client::builder().user_agent("Mozilla/5.0").build().unwrap();
        let c = ytdlp_choices(&client, "https://www.youtube.com/watch?v=aqz-KE-bpKQ", &[], &crate::ytdlp::ToolNet::default()).await.unwrap();
        println!("{:?}", c.title);
        for x in &c.choices {
            println!("{} | {} | {:?}", x.label, x.detail, x.size);
        }
        assert!(crate::tools::find_deno().is_some(), "Deno is there");
        assert!(c.choices.iter().any(|x| x.key == "h1080"), "1080p offered: {:?}", c.choices);
        assert!(c.choices.iter().any(|x| x.key == "audio"));
    }

    #[test]
    fn quality_keys_map_to_heights_and_formats() {
        assert_eq!(max_height(None, 0), None);
        assert_eq!(max_height(None, 720), Some(720), "default comes from Settings");
        assert_eq!(max_height(Some("h1080"), 720), Some(1080), "an explicit choice wins");
        assert_eq!(max_height(Some("best"), 720), None);
        assert_eq!(max_height(Some("hx"), 720), Some(720), "nonsense falls back to the default");
        assert_eq!(ytdlp_format(Some("h720"), 0, true), "bv*[height<=720]+ba/b[height<=720]/bv*+ba/b");
        assert_eq!(ytdlp_format(Some("h720"), 0, false), "b[height<=720]/b");
        assert_eq!(ytdlp_format(None, 0, true), "bv*+ba/b");
        assert_eq!(ytdlp_format(Some("audio"), 1080, true), "ba[ext=m4a]/ba/b");
        assert_eq!(ytdlp_format(Some("audio-mp3"), 1080, true), "ba[ext=m4a]/ba/b");
        assert_eq!(max_height(Some("audio-opus"), 720), None);
    }

    #[test]
    fn audio_presets() {
        assert!(is_audio(Some("audio")) && is_audio(Some("audio-mp3")) && !is_audio(Some("h720")) && !is_audio(None));
        assert_eq!(audio_preset(Some("audio-MP3"), ""), Some("mp3".into()));
        assert_eq!(audio_preset(Some("audio"), "opus"), Some("opus".into()), "plain audio uses the Settings preset");
        assert_eq!(audio_preset(Some("audio"), ""), None, "no preset: keep the original");
        assert_eq!(audio_preset(Some("audio-flac"), "mp3"), None, "unknown formats are ignored");
        assert_eq!(audio_preset(Some("h1080"), "mp3"), None);
        assert_eq!(audio_preset(None, "mp3"), None);
    }

    #[test]
    fn ytdlp_formats_become_one_choice_per_height_plus_audio() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"title":"Talk","formats":[
                {"format_id":"140","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","tbr":129,"filesize":3000000},
                {"format_id":"251","ext":"webm","vcodec":"none","acodec":"opus","tbr":120,"filesize":2800000},
                {"format_id":"137","ext":"mp4","vcodec":"avc1.640028","acodec":"none","height":1080,"fps":30,"tbr":4000,"filesize":90000000},
                {"format_id":"248","ext":"webm","vcodec":"vp9","acodec":"none","height":1080,"fps":30,"tbr":2600,"filesize":60000000},
                {"format_id":"22","ext":"mp4","vcodec":"avc1.64001F","acodec":"mp4a.40.2","height":720,"fps":60,"tbr":1500,"filesize_approx":40000000.5},
                {"format_id":"sb0","ext":"mhtml","vcodec":"none","acodec":"none"}
            ]}"#,
        )
        .unwrap();
        let c = from_ytdlp_json(&v);
        assert_eq!(c.title.as_deref(), Some("Talk"));
        let keys: Vec<&str> = c.choices.iter().map(|c| c.key.as_str()).collect();
        assert_eq!(keys, ["h1080", "h720", "audio"]);
        assert_eq!(c.choices[0].size, Some(93_000_000), "video + best audio");
        assert!(c.choices[0].detail.starts_with("mp4 · avc1"), "{}", c.choices[0].detail);
        assert_eq!(c.choices[1].size, Some(40_000_000), "already has sound");
        assert!(c.choices[1].detail.contains("60 fps"));
        assert_eq!(c.choices[2].label, "Audio only");
    }

    #[test]
    fn ytdlp_formats_without_a_size_are_estimated_from_their_bitrate() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"title":"Film","duration":600,"formats":[
                {"format_id":"140","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","tbr":128,"filesize":9600000},
                {"format_id":"137","ext":"mp4","vcodec":"avc1.640028","acodec":"none","height":1080,"tbr":4000,"filesize":250000000},
                {"format_id":"301","ext":"mp4","protocol":"m3u8_native","vcodec":"avc1.64002A","acodec":"mp4a.40.2","height":1080,"tbr":5000}
            ]}"#,
        )
        .unwrap();
        let c = from_ytdlp_json(&v);
        assert_eq!(c.choices[0].size, Some(375_000_000), "5000 kb/s for 600 s, sound included");
        assert!(c.choices[0].detail.ends_with("~357.6 MB"), "{}", c.choices[0].detail);
        let no_length: serde_json::Value = serde_json::from_str(r#"{"formats":[{"vcodec":"avc1","acodec":"none","height":720,"tbr":3000}]}"#).unwrap();
        assert_eq!(from_ytdlp_json(&no_length).choices[0].size, None);
    }

    #[test]
    fn hls_variants_become_heights_with_sizes() {
        let base = url::Url::parse("https://h/master.m3u8").unwrap();
        let text = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080\nhi.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=4000000,RESOLUTION=1920x1080\nhi2.m3u8\n";
        let Playlist::Master(m) = playlist::parse(text, &base).unwrap() else { panic!("master") };
        let c = from_hls_master(&m, Some(80.0));
        assert_eq!(c.iter().map(|c| c.key.as_str()).collect::<Vec<_>>(), ["h1080", "h360"]);
        assert_eq!(c[0].size, Some(50_000_000), "5 Mb/s for 80 s");
        assert!(from_hls_master(&m, None)[1].size.is_none());
    }

    #[test]
    fn dash_heights_with_audio_and_sizes() {
        let base = url::Url::parse("https://d/m.mpd").unwrap();
        let text = r#"<MPD type="static" mediaPresentationDuration="PT80S"><Period>
            <AdaptationSet mimeType="video/mp4">
              <Representation id="a" bandwidth="800000" height="360" codecs="avc1.4d401e"><BaseURL>a.mp4</BaseURL></Representation>
              <Representation id="b" bandwidth="4872000" height="1080" codecs="avc1.640028"><BaseURL>b.mp4</BaseURL></Representation>
              <Representation id="c" bandwidth="3000000" height="1080" codecs="hev1.1.6.L120"><BaseURL>c.mp4</BaseURL></Representation>
            </AdaptationSet>
            <AdaptationSet mimeType="audio/mp4"><Representation id="s" bandwidth="128000" codecs="mp4a.40.2"><BaseURL>s.mp4</BaseURL></Representation></AdaptationSet>
          </Period></MPD>"#;
        let c = from_dash(&dash::parse(text, &base).unwrap());
        assert_eq!(c.iter().map(|c| c.key.as_str()).collect::<Vec<_>>(), ["h1080", "h360", "audio"]);
        assert_eq!(c[0].size, Some(50_000_000), "video 4.872 + audio 0.128 Mb/s for 80 s");
        assert!(c[0].detail.starts_with("avc1 · 5.0 Mb/s"), "{}", c[0].detail);
        assert_eq!(c[2].size, Some(1_280_000));
    }
}
