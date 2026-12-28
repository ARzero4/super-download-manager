//! Links that stand for a list of files: video playlists and channels (listed with
//! yt-dlp) and model-hub repositories (Hugging Face). The Add dialog offers to open them
//! in the Link Grabber instead of adding the link itself.

/// What a pasted link stands for, if it is a list: "playlist" or "model".
pub fn link_kind(text: &str) -> Option<&'static str> {
    let mut words = text.split_whitespace();
    let t = words.next()?;
    if words.next().is_some() {
        return None;
    }
    if parse_model(t).is_some() {
        Some("model")
    } else if is_playlist(t) {
        Some("playlist")
    } else {
        None
    }
}

/// (host without `www.` / `m.`, path segments, query) of an http(s) link.
fn split_url(url: &str) -> Option<(String, Vec<&str>, &str)> {
    let (scheme, rest) = url.trim().split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let rest = rest.split('#').next().unwrap_or(rest);
    let (before_query, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (authority, path) = before_query.split_once('/').unwrap_or((before_query, ""));
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = host.split(':').next().unwrap_or(host).to_ascii_lowercase();
    let host = host.strip_prefix("www.").or_else(|| host.strip_prefix("m.")).unwrap_or(&host).to_string();
    Some((host, path.split('/').filter(|s| !s.is_empty()).collect(), query))
}

fn has_param(query: &str, key: &str) -> bool {
    query.split('&').any(|kv| kv.split_once('=').is_some_and(|(k, v)| k == key && !v.is_empty()))
}

/// Does this link look like a playlist or a channel's video list? A small table of the
/// common sites; anything else is a single video unless the user asks yt-dlp.
pub fn is_playlist(url: &str) -> bool {
    let Some((host, seg, query)) = split_url(url) else { return false };
    let first = seg.first().copied().unwrap_or("");
    let second = seg.get(1).copied().unwrap_or("");
    match host.as_str() {
        "youtube.com" | "music.youtube.com" => {
            has_param(query, "list")
                || (first.starts_with('@') && first.len() > 1 && (seg.len() == 1 || matches!(second, "videos" | "shorts" | "streams" | "playlists" | "podcasts" | "releases" | "featured")))
                || (matches!(first, "channel" | "c" | "user") && !second.is_empty())
        }
        "youtu.be" => has_param(query, "list"),
        "vimeo.com" => matches!(first, "showcase" | "album" | "channels" | "groups") || (seg.len() == 2 && second == "videos"),
        "soundcloud.com" => (seg.len() >= 3 && second == "sets") || (seg.len() == 2 && matches!(second, "tracks" | "albums" | "sets" | "likes")),
        "dailymotion.com" => first == "playlist",
        "twitch.tv" => seg.len() >= 2 && matches!(second, "videos" | "clips"),
        "tiktok.com" => seg.len() == 1 && first.starts_with('@'),
        h if h.ends_with(".bandcamp.com") => first == "album",
        _ => false,
    }
}

/// First path segments of huggingface.co that are not model owners.
const HF_RESERVED: &[&str] = &[
    "api", "blog", "collections", "datasets", "docs", "join", "learn", "login", "models", "organizations", "papers", "pricing", "settings", "spaces",
    "tasks", "new", "enterprise", "chat",
];

fn repo_part(s: &str) -> bool {
    !s.is_empty() && s.len() <= 96 && s != "." && s != ".." && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// A Hugging Face model: `owner/name`, `https://huggingface.co/owner/name` (optionally
/// `/tree/<revision>`) or `hf.co/owner/name`. Returns (repository, revision); the
/// revision is "main" unless the link names one. Links to single files are not models.
pub fn parse_model(spec: &str) -> Option<(String, String)> {
    let s = spec.trim().trim_end_matches('/');
    let lower = s.to_ascii_lowercase();
    let rest = ["https://", "http://", ""].iter().find_map(|scheme| {
        ["huggingface.co/", "www.huggingface.co/", "hf.co/"]
            .iter()
            .find_map(|host| lower.starts_with(&format!("{scheme}{host}")).then(|| &s[scheme.len() + host.len()..]))
    });
    let path = match rest {
        Some(p) => p.split(['?', '#']).next().unwrap_or(p),
        // A bare `owner/name` (not a link to anything else).
        None if !s.contains("://") && !s.contains(['?', '#', ':']) && s.matches('/').count() == 1 => s,
        None => return None,
    };
    let seg: Vec<&str> = path.split('/').collect();
    let (owner, name) = (*seg.first()?, *seg.get(1)?);
    if !repo_part(owner) || !repo_part(name) || HF_RESERVED.contains(&owner.to_ascii_lowercase().as_str()) {
        return None;
    }
    let rev = match seg.get(2..) {
        None | Some([]) => "main".to_string(),
        Some(["tree", rev @ ..]) if !rev.is_empty() && rev.iter().all(|r| !r.is_empty()) => rev.join("/").replace("%2F", "/").replace("%2f", "/"),
        // `/blob/…`, `/resolve/…`, `/discussions`, …: not the model's file list.
        _ => return None,
    };
    Some((format!("{owner}/{name}"), rev))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlists_and_channels() {
        for u in [
            "https://www.youtube.com/playlist?list=PL123",
            "https://www.youtube.com/watch?v=abc&list=PL123&index=2",
            "https://youtu.be/abc?list=PL123",
            "https://m.youtube.com/@SomeChannel/videos",
            "https://www.youtube.com/@SomeChannel",
            "https://www.youtube.com/channel/UCxyz",
            "https://music.youtube.com/playlist?list=OLAK5",
            "https://vimeo.com/showcase/123",
            "https://soundcloud.com/artist/sets/album",
            "https://www.dailymotion.com/playlist/x6abc",
            "https://artist.bandcamp.com/album/name",
            "https://www.twitch.tv/streamer/videos",
        ] {
            assert!(is_playlist(u), "{u}");
            assert_eq!(link_kind(u), Some("playlist"), "{u}");
        }
        for u in [
            "https://www.youtube.com/watch?v=abc",
            "https://www.youtube.com/watch?v=abc&list=",
            "https://youtu.be/abc",
            "https://vimeo.com/12345",
            "https://soundcloud.com/artist/track",
            "https://example.com/playlist?list=1",
            "ftp://youtube.com/playlist?list=1",
            "https://www.youtube.com/@",
        ] {
            assert!(!is_playlist(u), "{u}");
        }
        assert_eq!(link_kind("https://youtu.be/a?list=1 https://youtu.be/b?list=2"), None, "one link only");
    }

    #[test]
    fn models() {
        let m = |s: &str| parse_model(s).map(|(r, v)| format!("{r}@{v}"));
        assert_eq!(m("TheBloke/Llama-2-7B-GGUF").as_deref(), Some("TheBloke/Llama-2-7B-GGUF@main"));
        assert_eq!(m("https://huggingface.co/Qwen/Qwen2.5-0.5B-Instruct").as_deref(), Some("Qwen/Qwen2.5-0.5B-Instruct@main"));
        assert_eq!(m("https://huggingface.co/org/model/tree/v1.0/").as_deref(), Some("org/model@v1.0"));
        assert_eq!(m("huggingface.co/org/model/tree/refs%2Fpr%2F3").as_deref(), Some("org/model@refs/pr/3"));
        assert_eq!(m("hf.co/org/model.v2?x=1").as_deref(), Some("org/model.v2@main"));
        assert_eq!(m("https://HF.co/org/model").as_deref(), Some("org/model@main"));
        for s in [
            "https://huggingface.co/org/model/resolve/main/x.gguf",
            "https://huggingface.co/org/model/blob/main/README.md",
            "https://huggingface.co/datasets/org/data",
            "https://huggingface.co/org",
            "https://example.com/org/model",
            "org/model/extra",
            "a b/c",
            "../x",
            "C:/dl",
        ] {
            assert_eq!(m(s), None, "{s}");
        }
        assert_eq!(link_kind("hf.co/org/model"), Some("model"));
        assert_eq!(link_kind("https://example.com/file.zip"), None);
    }
}
