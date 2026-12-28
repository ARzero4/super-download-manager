//! More link sources for the Link Grabber: a video playlist or channel (listed with
//! yt-dlp, roadmap 6.4) and the files of a Hugging Face model (roadmap 6.10).

use super::{Manager, ManagerError, Result};
use sdm_engine::reqwest;
use sdm_proto::grab::{Grab, GrabLink, origin_of};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// The Hugging Face site.
pub const HF_BASE: &str = "https://huggingface.co";

/// The error for a model that needs a token.
pub const HF_LOGIN: &str = "this model needs a Hugging Face login; add your token in Settings › Sites as an Authorization header for huggingface.co";

/// Most pages of a model's file list read.
const TREE_PAGES_MAX: usize = 200;

/// The kill switch holds all traffic while the chosen network adapter is down.
pub(super) fn network_check(m: &Manager) -> Result<()> {
    if m.network_held() {
        return Err(ManagerError::Other(super::NET_HELD.into()));
    }
    Ok(())
}

impl Manager {
    /// List a playlist's or channel's videos (yt-dlp `--flat-playlist`) in the Link
    /// Grabber; each chosen one becomes a video download. `headers` (Cookie, User-Agent,
    /// Referer) go to yt-dlp and with the downloads.
    pub async fn open_playlist(self: &Arc<Self>, url: &str, headers: &[(String, String)]) -> Result<u64> {
        network_check(self)?;
        let url = playlist_url(url.trim());
        if !matches!(url::Url::parse(&url).map(|u| u.scheme().to_string()).as_deref(), Ok("http" | "https")) {
            return Err(ManagerError::InvalidUrl(format!("not a web link: {url}")));
        }
        let client = self.client_for_url(&url);
        let v = sdm_media::ytdlp::flat_playlist(&client, &url, headers, &self.tool_net(&url)).await.map_err(|e| ManagerError::Other(e.to_string()))?;
        let list = playlist_links(&v);
        if list.links.is_empty() {
            return Err(ManagerError::Other(match list.nested.first() {
                Some(n) => format!("this page holds several lists; open one of them, e.g. {n}"),
                None => "yt-dlp found no videos in this playlist".into(),
            }));
        }
        let header = |name: &str| headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone());
        let mut cookies = std::collections::BTreeMap::new();
        if let Some(c) = header("Cookie") {
            // The videos are on the playlist's site.
            for l in &list.links {
                if let Some(o) = origin_of(&l.url) {
                    cookies.insert(o, c.clone());
                }
            }
        }
        self.open_grab(Grab {
            page: header("Referer").or(Some(url)),
            title: list.title,
            source: "ui".into(),
            links: list.links,
            cookies,
            user_agent: header("User-Agent"),
            ..Default::default()
        })
    }

    /// List a Hugging Face model's files (`owner/name`, a huggingface.co or hf.co link,
    /// optionally `/tree/<revision>`) in the Link Grabber, with sizes and SHA-256 checksums.
    pub async fn open_model(self: &Arc<Self>, spec: &str) -> Result<u64> {
        self.open_model_at(HF_BASE, spec).await
    }

    /// [`Manager::open_model`] against another server (tests).
    #[doc(hidden)]
    pub async fn open_model_at(self: &Arc<Self>, base: &str, spec: &str) -> Result<u64> {
        let (repo, rev) = sdm_proto::sources::parse_model(spec)
            .ok_or_else(|| ManagerError::InvalidUrl(format!("not a Hugging Face model: {spec} (use owner/name or a huggingface.co link)")))?;
        network_check(self)?;
        let base = base.trim_end_matches('/');
        let api = |tail: &[&str]| -> Result<url::Url> {
            let mut u = url::Url::parse(base).map_err(|e| ManagerError::InvalidUrl(e.to_string()))?;
            u.path_segments_mut().map_err(|_| ManagerError::InvalidUrl(base.to_string()))?.pop_if_empty().push("api").push("models").extend(repo.split('/')).extend(tail);
            Ok(u)
        };
        let headers = self.site_headers(base);
        let has_token = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization"));
        let client = self.client_for_url(base);

        let info = get_json(&client, api(&["revision", &rev])?, &headers).await.map_err(|e| e.for_model(&repo))?.0;
        let gated = info.get("gated").is_some_and(|g| g.as_bool() != Some(false) && !g.is_null());
        if gated && !has_token {
            return Err(ManagerError::Other(format!("{repo}: {HF_LOGIN} (and accept the model's terms on its page)")));
        }
        let mut next = Some(api(&["tree", &rev])?);
        if let Some(u) = next.as_mut() {
            u.query_pairs_mut().append_pair("recursive", "true");
        }
        let mut entries = Vec::new();
        let mut pages = 0;
        while let Some(u) = next.take() {
            pages += 1;
            if pages > TREE_PAGES_MAX {
                break;
            }
            let (v, link) = get_json(&client, u, &headers).await.map_err(|e| e.for_model(&repo))?;
            match v {
                Value::Array(a) => entries.extend(a),
                _ => return Err(ManagerError::Other("Hugging Face sent an unexpected file list".into())),
            }
            next = link.as_deref().and_then(next_link).and_then(|l| url::Url::parse(&l).ok());
        }
        let links = model_links(base, &repo, &rev, &entries);
        if links.is_empty() {
            return Err(ManagerError::Other(format!("{repo} has no files")));
        }
        self.open_grab(Grab {
            page: Some(format!("{base}/{repo}")),
            title: Some(repo.clone()),
            source: "ui".into(),
            links,
            ..Default::default()
        })
    }

    /// Headers a site profile adds for `url` (e.g. a Hugging Face token).
    fn site_headers(&self, url: &str) -> Vec<(String, String)> {
        let Some(p) = self.profile_for(url) else { return Vec::new() };
        let mut h = p.headers.clone();
        if let Some(ua) = p.user_agent.filter(|u| !u.trim().is_empty()) {
            h.push(("User-Agent".into(), ua));
        }
        h
    }
}

/// Why an API request failed.
enum ApiError {
    /// 401 / 403.
    Login,
    NotFound,
    Other(String),
}

impl ApiError {
    fn for_model(self, repo: &str) -> ManagerError {
        ManagerError::Other(match self {
            // Hugging Face answers 401 for private and for unknown models alike.
            ApiError::Login => format!("{repo}: {HF_LOGIN} (or check the name)"),
            ApiError::NotFound => format!("Hugging Face has no model or revision {repo}"),
            ApiError::Other(e) => format!("{repo}: {e}"),
        })
    }
}

/// GET a JSON document; also returns the `Link` header (pagination).
async fn get_json(client: &reqwest::Client, url: url::Url, headers: &[(String, String)]) -> std::result::Result<(Value, Option<String>), ApiError> {
    let mut req = client.get(url).header(reqwest::header::ACCEPT, "application/json");
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let send = async {
        let r = req.send().await.map_err(|e| ApiError::Other(e.to_string()))?;
        match r.status().as_u16() {
            200..=299 => {}
            401 | 403 => return Err(ApiError::Login),
            404 => return Err(ApiError::NotFound),
            s => return Err(ApiError::Other(format!("Hugging Face answered {s}"))),
        }
        let link = r.headers().get(reqwest::header::LINK).and_then(|v| v.to_str().ok()).map(str::to_string);
        let body = r.bytes().await.map_err(|e| ApiError::Other(e.to_string()))?;
        let v: Value = serde_json::from_slice(&body).map_err(|e| ApiError::Other(format!("unexpected answer: {e}")))?;
        Ok((v, link))
    };
    tokio::time::timeout(Duration::from_secs(30), send).await.map_err(|_| ApiError::Other("no answer within 30 s".into()))?
}

/// The `rel="next"` target of a `Link` header.
fn next_link(h: &str) -> Option<String> {
    h.split(',').find_map(|part| {
        let (target, params) = part.split_once(';')?;
        let next = params.split(';').any(|p| {
            let p = p.trim().to_ascii_lowercase();
            p == "rel=\"next\"" || p == "rel=next"
        });
        next.then(|| target.trim().trim_start_matches('<').trim_end_matches('>').to_string())
    })
}

/// A YouTube channel's main page lists its tabs, not videos: use its Videos tab.
fn playlist_url(url: &str) -> String {
    let Ok(mut u) = url::Url::parse(url) else { return url.to_string() };
    let host = u.host_str().unwrap_or("").trim_start_matches("www.").trim_start_matches("m.").to_ascii_lowercase();
    let segs: Vec<String> = u.path_segments().map(|s| s.filter(|x| !x.is_empty()).map(str::to_string).collect()).unwrap_or_default();
    let channel_root = match segs.as_slice() {
        [handle] => handle.starts_with('@'),
        [kind, _] => matches!(kind.as_str(), "channel" | "c" | "user"),
        _ => false,
    };
    if host == "youtube.com" && channel_root && u.query().is_none() {
        let path = format!("/{}/videos", segs.join("/"));
        u.set_path(&path);
    }
    u.to_string()
}

/// What `yt-dlp --flat-playlist -J` listed.
#[derive(Debug, Default, PartialEq)]
pub struct PlaylistList {
    pub title: Option<String>,
    /// One "media" link per video (named after its title).
    pub links: Vec<GrabLink>,
    /// Lists inside the list (a channel's tabs), not offered.
    pub nested: Vec<String>,
}

/// The videos of a `--flat-playlist -J` document (pure; tested with a sample).
pub fn playlist_links(v: &Value) -> PlaylistList {
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::trim).filter(|x| !x.is_empty()).map(str::to_string);
    let web = |x: Option<String>| x.filter(|u| u.starts_with("https://") || u.starts_with("http://"));
    let mut out = PlaylistList { title: s(v, "title"), ..Default::default() };
    let single;
    let entries: &[Value] = match v.get("entries").and_then(Value::as_array) {
        Some(a) => a,
        // A single video: yt-dlp gives the video itself.
        None => {
            single = [v.clone()];
            out.title = None;
            &single
        }
    };
    let mut seen = std::collections::HashSet::new();
    for e in entries {
        if e.is_null() {
            continue;
        }
        let ie = s(e, "ie_key").unwrap_or_default();
        let url = web(s(e, "url")).or_else(|| web(s(e, "webpage_url"))).or_else(|| web(s(e, "original_url"))).or_else(|| {
            let id = s(e, "id")?;
            (ie.eq_ignore_ascii_case("youtube")).then(|| format!("https://www.youtube.com/watch?v={id}"))
        });
        let Some(url) = url else { continue };
        let kind = s(e, "_type").unwrap_or_default();
        if kind == "playlist" || (ie.eq_ignore_ascii_case("youtubetab") && !url.contains("watch?")) {
            out.nested.push(url);
            continue;
        }
        let title = s(e, "title");
        // Removed videos stay in playlists as placeholders.
        if matches!(title.as_deref(), Some("[Private video]" | "[Deleted video]")) {
            continue;
        }
        if !seen.insert(url.clone()) {
            continue;
        }
        let text = e.get("duration").and_then(Value::as_f64).filter(|d| *d > 0.0).map(duration).unwrap_or_default();
        out.links.push(GrabLink { url, text, name: title, kind: "media".into(), ..Default::default() });
    }
    out
}

fn duration(secs: f64) -> String {
    let s = secs.round() as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// GGUF variants in the order one is picked by default: the usual size/quality balance first.
const QUANT_PREFERENCE: &[&str] = &["Q4_K_M", "Q4_K_S", "Q5_K_M", "IQ4_XS", "Q4_0", "Q5_K_S", "Q6_K", "Q8_0", "IQ4_NL", "Q3_K_L", "Q3_K_M"];

/// Weight formats left unchecked when the model also has `.safetensors` files (the same
/// weights again in an older format).
const OTHER_WEIGHTS: &[&str] = &["bin", "pt", "pth", "h5", "msgpack", "ot", "ckpt", "onnx", "onnx_data", "tflite", "mlmodel", "gguf"];

/// A GGUF quantisation name in a file's path ("Q4_K_M", "IQ3_XS", "BF16", …).
pub fn quant_of(path: &str) -> Option<String> {
    let name = path.rsplit('/').next().unwrap_or(path);
    if name.to_ascii_lowercase().starts_with("mmproj") {
        return Some("mmproj".into());
    }
    let is_quant = |t: &str| {
        let t = t.to_ascii_uppercase();
        if matches!(t.as_str(), "BF16" | "F16" | "F32" | "FP16" | "FP32" | "FP8" | "MXFP4") {
            return true;
        }
        let rest = t.strip_prefix("IQ").or_else(|| t.strip_prefix("TQ")).or_else(|| t.strip_prefix('Q'));
        rest.is_some_and(|r| {
            let mut c = r.chars();
            c.next().is_some_and(|d| d.is_ascii_digit()) && {
                let tail = c.as_str();
                tail.is_empty() || (tail.starts_with('_') && tail.chars().all(|x| x.is_ascii_alphanumeric() || x == '_'))
            }
        })
    };
    // The file name first, then its folders (`Q8_0/model-00001-of-00002.gguf`).
    let stem = name.strip_suffix(".gguf").or_else(|| name.strip_suffix(".GGUF")).unwrap_or(name);
    let in_name = stem.split(['-', '.']).rev().find(|t| is_quant(t));
    let in_dirs = || path.rsplit('/').skip(1).flat_map(|d| d.split(['-', '.']).rev()).find(|t| is_quant(t));
    in_name.or_else(in_dirs).map(|t| t.to_ascii_uppercase())
}

/// Grabber links for a model's file list (`tree?recursive=true` entries), with sizes,
/// LFS checksums, one folder per model, GGUF variants grouped and one picked.
pub fn model_links(base: &str, repo: &str, rev: &str, entries: &[Value]) -> Vec<GrabLink> {
    let model = repo.rsplit('/').next().unwrap_or(repo);
    let mut links: Vec<GrabLink> = Vec::new();
    for e in entries {
        if e.get("type").and_then(Value::as_str) != Some("file") {
            continue;
        }
        let Some(path) = e.get("path").and_then(Value::as_str).filter(|p| !p.is_empty()) else { continue };
        let lfs = e.get("lfs");
        let size = lfs.and_then(|l| l.get("size")).and_then(Value::as_u64).or_else(|| e.get("size").and_then(Value::as_u64));
        let checksum = lfs
            .and_then(|l| l.get("oid"))
            .and_then(Value::as_str)
            .filter(|o| o.len() == 64 && o.chars().all(|c| c.is_ascii_hexdigit()))
            .map(|o| format!("sha256:{}", o.to_ascii_lowercase()));
        let Ok(mut url) = url::Url::parse(base) else { return Vec::new() };
        if let Ok(mut segs) = url.path_segments_mut() {
            segs.pop_if_empty().extend(repo.split('/')).push("resolve").push(rev).extend(path.split('/'));
        }
        let (dir, name) = path.rsplit_once('/').map_or(("", path), |(d, n)| (d, n));
        let gguf = name.to_ascii_lowercase().ends_with(".gguf");
        links.push(GrabLink {
            url: url.to_string(),
            text: path.to_string(),
            name: Some(name.to_string()),
            kind: "link".into(),
            size,
            checksum,
            group: if gguf { quant_of(path) } else { None },
            checked: None,
            folder: Some(if dir.is_empty() { model.to_string() } else { format!("{model}/{dir}") }),
        });
    }
    // What is checked at first.
    let mut quant_sizes: HashMap<String, u64> = HashMap::new();
    for l in &links {
        if let Some(g) = l.group.as_ref().filter(|g| *g != "mmproj") {
            *quant_sizes.entry(g.clone()).or_default() += l.size.unwrap_or(0);
        }
    }
    let ext = |l: &GrabLink| l.name.as_deref().and_then(|n| n.rsplit_once('.')).map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    if !quant_sizes.is_empty() {
        // A GGUF repository: one variant (each is a whole model).
        let pick = QUANT_PREFERENCE
            .iter()
            .find(|q| quant_sizes.contains_key(**q))
            .map(|q| q.to_string())
            .or_else(|| quant_sizes.iter().min_by_key(|(_, s)| **s).map(|(q, _)| q.clone()));
        for l in &mut links {
            l.checked = Some(l.group.is_some() && l.group == pick);
        }
    } else {
        let safetensors = links.iter().any(|l| ext(l) == "safetensors");
        for l in &mut links {
            let e = ext(l);
            let skip = l.name.as_deref() == Some(".gitattributes") || (safetensors && OTHER_WEIGHTS.contains(&e.as_str()));
            l.checked = Some(!skip);
        }
    }
    links
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `yt-dlp --flat-playlist -J` of a YouTube playlist, trimmed by hand.
    const PLAYLIST: &str = r#"{
      "id": "PLabc", "title": "Rust talks", "_type": "playlist", "webpage_url": "https://www.youtube.com/playlist?list=PLabc",
      "extractor_key": "YoutubeTab", "playlist_count": 6,
      "entries": [
        {"_type": "url", "ie_key": "Youtube", "id": "aaaaaaaaaaa", "url": "https://www.youtube.com/watch?v=aaaaaaaaaaa", "title": "Intro to Rust", "duration": 754.0, "channel": "RustConf"},
        {"_type": "url", "ie_key": "Youtube", "id": "bbbbbbbbbbb", "url": "https://www.youtube.com/watch?v=bbbbbbbbbbb", "title": "Async in depth", "duration": 3725, "channel": "RustConf"},
        {"_type": "url", "ie_key": "Youtube", "id": "ccccccccccc", "url": "https://www.youtube.com/watch?v=ccccccccccc", "title": "[Private video]", "duration": null},
        {"_type": "url", "ie_key": "Youtube", "id": "ddddddddddd", "url": "https://www.youtube.com/watch?v=ddddddddddd", "title": "[Deleted video]", "duration": null},
        {"_type": "url", "ie_key": "Youtube", "id": "eeeeeeeeeee", "url": "eeeeeeeeeee", "title": "Only an id", "duration": 61},
        {"_type": "url", "ie_key": "Youtube", "id": "aaaaaaaaaaa", "url": "https://www.youtube.com/watch?v=aaaaaaaaaaa", "title": "Intro to Rust"},
        null
      ]
    }"#;

    #[test]
    fn a_playlist_becomes_video_links() {
        let v: Value = serde_json::from_str(PLAYLIST).unwrap();
        let l = playlist_links(&v);
        assert_eq!(l.title.as_deref(), Some("Rust talks"));
        let got: Vec<(&str, Option<&str>, &str, &str)> = l.links.iter().map(|x| (x.url.as_str(), x.name.as_deref(), x.kind.as_str(), x.text.as_str())).collect();
        assert_eq!(
            got,
            [
                ("https://www.youtube.com/watch?v=aaaaaaaaaaa", Some("Intro to Rust"), "media", "12:34"),
                ("https://www.youtube.com/watch?v=bbbbbbbbbbb", Some("Async in depth"), "media", "1:02:05"),
                ("https://www.youtube.com/watch?v=eeeeeeeeeee", Some("Only an id"), "media", "1:01"),
            ],
            "private/deleted placeholders and repeats left out; a bare id becomes a watch link"
        );
        assert!(l.nested.is_empty());
    }

    #[test]
    fn channel_tabs_and_single_videos() {
        let tabs = json!({"title": "Chan", "entries": [
            {"_type": "url", "ie_key": "YoutubeTab", "url": "https://www.youtube.com/@chan/videos", "title": "Chan - Videos"},
            {"_type": "playlist", "url": "https://www.youtube.com/@chan/shorts", "title": "Chan - Shorts"}
        ]});
        let l = playlist_links(&tabs);
        assert!(l.links.is_empty());
        assert_eq!(l.nested, ["https://www.youtube.com/@chan/videos", "https://www.youtube.com/@chan/shorts"]);
        let one = json!({"_type": "video", "id": "x", "title": "One", "webpage_url": "https://vimeo.com/1", "duration": 5});
        let l = playlist_links(&one);
        assert_eq!(l.links.len(), 1);
        assert_eq!(l.links[0].url, "https://vimeo.com/1");
        assert_eq!(l.title, None);
        assert_eq!(playlist_url("https://www.youtube.com/@chan"), "https://www.youtube.com/@chan/videos");
        assert_eq!(playlist_url("https://youtube.com/channel/UC1/"), "https://youtube.com/channel/UC1/videos");
        assert_eq!(playlist_url("https://www.youtube.com/@chan/shorts"), "https://www.youtube.com/@chan/shorts");
        assert_eq!(playlist_url("https://www.youtube.com/playlist?list=PL1"), "https://www.youtube.com/playlist?list=PL1");
    }

    #[test]
    fn quantisation_names() {
        for (p, q) in [
            ("llama-2-7b.Q4_K_M.gguf", Some("Q4_K_M")),
            ("Qwen2.5-7B-Instruct-q8_0.gguf", Some("Q8_0")),
            ("Q8_0/Model-Q8_0-00001-of-00002.gguf", Some("Q8_0")),
            ("BF16/model-00001-of-00003.gguf", Some("BF16")),
            ("model-UD-IQ2_XXS.gguf", Some("IQ2_XXS")),
            ("mmproj-model-f16.gguf", Some("mmproj")),
            ("Qwen2-7B.gguf", None),
        ] {
            assert_eq!(quant_of(p).as_deref(), q, "{p}");
        }
    }

    #[test]
    fn next_links() {
        assert_eq!(next_link(r#"<https://h/api?cursor=2>; rel="next""#).as_deref(), Some("https://h/api?cursor=2"));
        assert_eq!(next_link(r#"<https://h/p1>; rel="prev", <https://h/p3>; rel=next"#).as_deref(), Some("https://h/p3"));
        assert_eq!(next_link(r#"<https://h/p1>; rel="prev""#), None);
    }
}
