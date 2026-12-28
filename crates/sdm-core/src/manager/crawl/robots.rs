//! `robots.txt` (RFC 9309): the group for SDM's product token or `*`, `Allow` /
//! `Disallow` with `*` and `$`, the longest match wins (a tie allows), plus `Crawl-delay`.

/// Product tokens SDM answers to in `User-agent:` lines.
const AGENTS: [&str; 2] = ["superdownloadmanager", "sdm"];

/// One `User-agent` group: (agents, (allow, pattern) rules, crawl delay).
type Group = (Vec<String>, Vec<(bool, String)>, Option<f64>);

#[derive(Debug, Clone, Default)]
pub struct Robots {
    /// (allow, pattern)
    rules: Vec<(bool, String)>,
    /// Seconds between requests the site asks for.
    pub delay: Option<f64>,
    deny_all: bool,
}

impl Robots {
    pub fn allow_all() -> Self {
        Robots::default()
    }

    /// The file could not be read because the server failed (5xx): assume nothing is allowed.
    pub fn deny_all() -> Self {
        Robots { deny_all: true, ..Default::default() }
    }

    pub fn parse(text: &str) -> Self {
        // Groups: (agents, rules, delay). Consecutive user-agent lines share one group.
        let mut groups: Vec<Group> = Vec::new();
        let mut last_was_agent = false;
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            let Some((key, value)) = line.split_once(':') else { continue };
            let (key, value) = (key.trim().to_ascii_lowercase(), value.trim());
            match key.as_str() {
                "user-agent" => {
                    if !last_was_agent || groups.is_empty() {
                        groups.push((Vec::new(), Vec::new(), None));
                    }
                    if let Some(g) = groups.last_mut() {
                        g.0.push(value.to_ascii_lowercase());
                    }
                    last_was_agent = true;
                }
                "allow" | "disallow" => {
                    last_was_agent = false;
                    if let Some(g) = groups.last_mut()
                        && !value.is_empty()
                    {
                        g.1.push((key == "allow", value.to_string()));
                    }
                }
                "crawl-delay" => {
                    last_was_agent = false;
                    if let Some(g) = groups.last_mut() {
                        g.2 = value.parse::<f64>().ok().filter(|d| d.is_finite() && *d >= 0.0);
                    }
                }
                _ => {}
            }
        }
        let ours = |g: &&Group| g.0.iter().any(|a| AGENTS.iter().any(|t| a == t || a.starts_with(&format!("{t}/"))));
        let star = |g: &&Group| g.0.iter().any(|a| a == "*");
        let chosen: Vec<_> = if groups.iter().any(|g| ours(&g)) { groups.iter().filter(ours).collect() } else { groups.iter().filter(star).collect() };
        Robots {
            rules: chosen.iter().flat_map(|g| g.1.iter().cloned()).collect(),
            delay: chosen.iter().find_map(|g| g.2),
            deny_all: false,
        }
    }

    /// May SDM fetch this path (with its query)?
    pub fn allowed(&self, path: &str) -> bool {
        if self.deny_all {
            return path == "/robots.txt";
        }
        let mut best: Option<(usize, bool)> = None;
        for (allow, pat) in &self.rules {
            if matches(pat, path) {
                let len = pat.len();
                best = match best {
                    Some((l, a)) if l > len || (l == len && a) => Some((l, a)),
                    _ => Some((len, *allow)),
                };
            }
        }
        best.is_none_or(|(_, a)| a)
    }
}

/// Does a robots pattern match the start of `path`? `*` = any run, a final `$` = the end.
fn matches(pat: &str, path: &str) -> bool {
    let (pat, anchored) = match pat.strip_suffix('$') {
        Some(p) => (p, true),
        None => (pat, false),
    };
    let (p, s) = (pat.as_bytes(), path.as_bytes());
    // Classic wildcard match with backtracking to the last '*'.
    let (mut pi, mut si) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    loop {
        if pi == p.len() && (!anchored || si == s.len()) {
            return true;
        }
        if pi < p.len() && p[pi] == b'*' {
            star = Some((pi, si));
            pi += 1;
            continue;
        }
        if pi < p.len() && si < s.len() && p[pi] == s[si] {
            pi += 1;
            si += 1;
            continue;
        }
        match star {
            Some((sp, ss)) if ss < s.len() => {
                star = Some((sp, ss + 1));
                pi = sp + 1;
                si = ss + 1;
            }
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_rules_and_wildcards() {
        let r = Robots::parse(
            "# comment\nUser-agent: Googlebot\nDisallow: /\n\nUser-agent: *\nDisallow: /private/ # no\nDisallow: /*.php$\nAllow: /private/open/\nDisallow: /tmp\nCrawl-delay: 1.5\nDisallow:\n",
        );
        assert!(r.allowed("/"));
        assert!(r.allowed("/a.html"));
        assert!(!r.allowed("/private/x.zip"));
        assert!(r.allowed("/private/open/x.zip"), "the longer Allow wins");
        assert!(!r.allowed("/index.php"));
        assert!(r.allowed("/index.php?x=1"), "$ anchors the end");
        assert!(!r.allowed("/tmp"));
        assert!(!r.allowed("/tmpfile"));
        assert_eq!(r.delay, Some(1.5));
    }

    #[test]
    fn our_own_group_wins_over_star() {
        let r = Robots::parse("User-agent: *\nDisallow: /\n\nUser-agent: other\nUser-agent: SuperDownloadManager\nDisallow: /no/\n");
        assert!(r.allowed("/yes"));
        assert!(!r.allowed("/no/x"));
        assert!(Robots::parse("").allowed("/anything"));
        assert!(Robots::parse("User-agent: other\nDisallow: /").allowed("/x"));
        assert!(!Robots::deny_all().allowed("/x"));
        // A tie between Allow and Disallow allows.
        assert!(Robots::parse("User-agent: *\nDisallow: /a\nAllow: /a").allowed("/a"));
        assert!(!Robots::parse("User-agent: *\nDisallow: /*/secret").allowed("/x/y/secret/z"));
    }
}
