use super::*;
use chrono::{FixedOffset, TimeZone};
use sdm_proto::{RuleActions, RuleMatch};

fn now() -> DateTime<FixedOffset> {
    FixedOffset::east_opt(0).unwrap().with_ymd_and_hms(2026, 11, 28, 14, 5, 9).unwrap()
}

fn input<'a>(url: &'a str, name: Option<&'a str>) -> Input<'a> {
    Input { url, name, kind: "http", category: "General", ..Default::default() }
}

fn rule(when: RuleMatch, then: RuleActions) -> Rule {
    Rule { name: "r".into(), when, then, ..Default::default() }
}

fn folder(f: &str) -> RuleActions {
    RuleActions { folder: Some(f.into()), ..Default::default() }
}

fn eval(rules: &[Rule], i: &Input) -> RuleOutcome {
    evaluate(rules, i, &now())
}

// ------------------------------------------------------------------ matching table

#[test]
fn condition_table() {
    // (condition, input tweak, expected match)
    type Case = (&'static str, RuleMatch, Input<'static>, Option<bool>);
    let base = Input {
        url: "https://www.Example.com/files/Big.ISO?token=1",
        name: Some("Big.ISO"),
        size: Some(4_000_000_000),
        mime: Some("application/x-iso9660-image; charset=binary"),
        source: Some("browser"),
        referrer: Some("https://forum.example.org/t/42"),
        kind: "http",
        category: "Programs",
        title: None,
    };
    let cases: Vec<Case> = vec![
        ("empty rule matches everything", RuleMatch::default(), base.clone(), Some(true)),
        ("url regex", RuleMatch { url: Some(r"/files/.*\.iso".into()), ..Default::default() }, base.clone(), Some(true)),
        ("url regex is case-insensitive", RuleMatch { url: Some("BIG".into()), ..Default::default() }, base.clone(), Some(true)),
        ("url regex miss", RuleMatch { url: Some(r"\.zip$".into()), ..Default::default() }, base.clone(), Some(false)),
        ("host exact without www", RuleMatch { host: Some("example.com".into()), ..Default::default() }, base.clone(), Some(true)),
        ("host glob", RuleMatch { host: Some("*.example.com".into()), ..Default::default() }, base.clone(), Some(true)),
        ("host list", RuleMatch { host: Some("a.test; example.com".into()), ..Default::default() }, base.clone(), Some(true)),
        ("host miss", RuleMatch { host: Some("example.org".into()), ..Default::default() }, base.clone(), Some(false)),
        ("host glob does not match a suffix trick", RuleMatch { host: Some("example.com".into()), ..Default::default() },
            Input { url: "https://example.com.evil.test/x", ..base.clone() }, Some(false)),
        ("name glob", RuleMatch { name: Some("*.iso;*.img".into()), ..Default::default() }, base.clone(), Some(true)),
        ("name glob ?", RuleMatch { name: Some("Bi?.iso".into()), ..Default::default() }, base.clone(), Some(true)),
        ("name glob is anchored", RuleMatch { name: Some("*.is".into()), ..Default::default() }, base.clone(), Some(false)),
        ("name unknown -> maybe", RuleMatch { name: Some("*.iso".into()), ..Default::default() }, Input { name: None, ..base.clone() }, None),
        ("min size", RuleMatch { min_size: Some(1_000_000_000), ..Default::default() }, base.clone(), Some(true)),
        ("max size", RuleMatch { max_size: Some(1_000_000), ..Default::default() }, base.clone(), Some(false)),
        ("size range inclusive", RuleMatch { min_size: Some(4_000_000_000), max_size: Some(4_000_000_000), ..Default::default() }, base.clone(), Some(true)),
        ("size unknown -> maybe", RuleMatch { min_size: Some(1), ..Default::default() }, Input { size: None, ..base.clone() }, None),
        ("mime prefix", RuleMatch { mime: Some("application/".into()), ..Default::default() }, base.clone(), Some(true)),
        ("mime list miss", RuleMatch { mime: Some("video/;audio/".into()), ..Default::default() }, base.clone(), Some(false)),
        ("mime unknown -> maybe", RuleMatch { mime: Some("video/".into()), ..Default::default() }, Input { mime: None, ..base.clone() }, None),
        ("source", RuleMatch { source: Some("Browser".into()), ..Default::default() }, base.clone(), Some(true)),
        ("source miss", RuleMatch { source: Some("clipboard".into()), ..Default::default() }, base.clone(), Some(false)),
        ("referrer regex", RuleMatch { referrer: Some("forum\\.".into()), ..Default::default() }, base.clone(), Some(true)),
        ("referrer missing", RuleMatch { referrer: Some(".".into()), ..Default::default() }, Input { referrer: None, ..base.clone() }, Some(false)),
        ("kind", RuleMatch { kind: Some("hls".into()), ..Default::default() }, base.clone(), Some(false)),
        ("a known mismatch beats an unknown", RuleMatch { host: Some("other.test".into()), name: Some("*.iso".into()), ..Default::default() },
            Input { name: None, ..base.clone() }, Some(false)),
        ("all conditions together", RuleMatch {
            url: Some("files".into()), host: Some("*example.com".into()), name: Some("*.iso".into()),
            min_size: Some(1), mime: Some("application/".into()), source: Some("browser".into()), kind: Some("http".into()),
            ..Default::default() }, base.clone(), Some(true)),
    ];
    for (what, when, i, want) in cases {
        let r = rule(when, RuleActions::default());
        assert_eq!(matches(&r, &i), want, "{what}");
    }
}

#[test]
fn disabled_rules_are_ignored() {
    let mut r = rule(RuleMatch::default(), folder("X"));
    r.enabled = false;
    assert_eq!(eval(&[r], &input("https://a/b.zip", Some("b.zip"))).folder, None);
}

#[test]
fn later_rules_override_and_stop_ends_the_chain() {
    let a = rule(RuleMatch::default(), RuleActions { folder: Some("A".into()), category: Some("Video".into()), ..Default::default() });
    let b = Rule { stop: true, ..rule(RuleMatch::default(), folder("B")) };
    let c = rule(RuleMatch::default(), folder("C"));
    let out = eval(&[a, b, c], &input("https://a/b.zip", Some("b.zip")));
    assert_eq!(out.folder.as_deref(), Some("B"));
    assert_eq!(out.category.as_deref(), Some("Video"));
    assert_eq!(out.matched, ["r", "r"]);
}

#[test]
fn category_set_by_a_rule_feeds_later_templates() {
    let a = rule(RuleMatch { host: Some("tv.test".into()), ..Default::default() }, RuleActions { category: Some("Shows".into()), ..Default::default() });
    let b = rule(RuleMatch::default(), folder("{category}/{host}"));
    let out = eval(&[a, b], &input("https://tv.test/e1.mkv", Some("e1.mkv")));
    assert_eq!(out.folder.as_deref(), Some("Shows\\tv.test"));
}

#[test]
fn unknown_details_do_not_apply_yet() {
    let r = rule(RuleMatch { name: Some("*.iso".into()), ..Default::default() }, folder("ISOs"));
    assert_eq!(eval(std::slice::from_ref(&r), &input("https://a/download?id=3", None)).folder, None);
    assert_eq!(eval(&[r], &input("https://a/download?id=3", Some("x.iso"))).folder.as_deref(), Some("ISOs"));
}

// ------------------------------------------------------------------ templates

#[test]
fn template_table() {
    let i = Input { title: Some("My Talk"), ..input("https://www.cdn.example.com/v/clip.final.MP4?x=1", Some("clip.final.MP4")) };
    let cases = [
        ("{name}", "clip.final"),
        ("{ext}", "MP4"),
        ("{filename}", "clip.final.MP4"),
        ("{host}", "cdn.example.com"),
        ("{category}", "General"),
        ("{title}.{ext}", "My Talk.MP4"),
        ("{kind}", "http"),
        ("{date}", "2026-11-28"),
        ("{date:%Y/%m}", "2026/11"),
        ("{date:%H:%M}", "14:05"),
        ("{{literal}} {name}", "{literal} clip.final"),
        ("{ name }", "clip.final"),
        ("plain", "plain"),
    ];
    for (t, want) in cases {
        assert_eq!(render(t, &i, &now()).unwrap(), want, "{t}");
    }
}

#[test]
fn template_errors() {
    let i = input("https://a/b.zip", Some("b.zip"));
    for bad in ["{nope}", "{name", "name}", "{date:%Q}"] {
        assert!(render(bad, &i, &now()).is_err(), "{bad} should fail");
    }
}

#[test]
fn names_without_extension() {
    let i = input("https://a/README", Some("README"));
    assert_eq!(render("{name}|{ext}", &i, &now()).unwrap(), "README|");
    let i = input("https://a/.bashrc", Some(".bashrc"));
    assert_eq!(render("{name}|{ext}", &i, &now()).unwrap(), ".bashrc|");
    let i = input("https://a/x", Some("Report v2.final draft"));
    assert_eq!(render("{ext}", &i, &now()).unwrap(), "", "an extension has no spaces");
}

#[test]
fn rename_and_replace() {
    let r = rule(
        RuleMatch::default(),
        RuleActions {
            rename: Some("{name} [{host}].{ext}".into()),
            replace: vec![(r"[ _]+".into(), " ".into()), ("(?i)setup".into(), "Installer".into())],
            ..Default::default()
        },
    );
    let out = eval(&[r], &input("https://www.vendor.test/dl/App_Setup__2.exe", Some("App_Setup__2.exe")));
    assert_eq!(out.file_name.as_deref(), Some("App Installer 2 [vendor.test].exe"));
}

#[test]
fn rename_waits_for_the_name() {
    let r = rule(RuleMatch::default(), RuleActions { rename: Some("{date} {filename}".into()), ..Default::default() });
    assert_eq!(eval(std::slice::from_ref(&r), &input("https://a/get?id=1", None)).file_name, None);
    assert_eq!(eval(&[r], &input("https://a/get?id=1", Some("x.pdf"))).file_name.as_deref(), Some("2026-11-28 x.pdf"));
}

#[test]
fn unchanged_name_is_not_reported() {
    let r = rule(RuleMatch::default(), RuleActions { rename: Some("{filename}".into()), ..Default::default() });
    assert_eq!(eval(&[r], &input("https://a/x.pdf", Some("x.pdf"))).file_name, None);
}

// ------------------------------------------------------------------ sanitizing

#[test]
fn rendered_names_are_safe() {
    let cases = [
        ("a/b\\c:d*e?f\"g<h>i|j", "a_b_c_d_e_f_g_h_i_j"),
        ("trailing dots... ", "trailing dots"),
        ("CON.txt", "_CON.txt"),
        ("lpt1", "_lpt1"),
        ("normal.zip", "normal.zip"),
        ("tab\there", "tab_here"),
    ];
    for (raw, want) in cases {
        assert_eq!(clean_name(raw), want, "{raw:?}");
    }
}

#[test]
fn folders_cannot_escape() {
    let cases = [
        ("ISOs/{x}", "ISOs\\{x}"),
        ("../../Windows", "Windows"),
        ("a/./b//c/", "a\\b\\c"),
        ("D:/Media/TV", "D:\\Media\\TV"),
        ("D:Media", "D:\\Media"),
        ("\\\\nas\\share\\dl", "\\\\nas\\share\\dl"),
        ("/rooted", "rooted"),
        ("bad:name/x", "bad_name\\x"),
    ];
    for (raw, want) in cases {
        assert_eq!(clean_folder(raw), want, "{raw:?}");
    }
    // A server-provided name with ".." can't climb out either.
    let r = rule(RuleMatch::default(), folder("Sorted/{name}"));
    let out = eval(&[r], &input("https://a/x", Some("...")));
    assert_eq!(out.folder.as_deref(), Some("Sorted"));
}

// ------------------------------------------------------------------ actions

#[test]
fn headers_user_agent_paused_and_duplicates() {
    let a = rule(
        RuleMatch::default(),
        RuleActions {
            user_agent: Some("UA/1".into()),
            headers: vec![("X-Token".into(), "a".into())],
            start_paused: Some(true),
            on_duplicate: Some("skip".into()),
            ..Default::default()
        },
    );
    let b = rule(RuleMatch::default(), RuleActions { headers: vec![("x-token".into(), "b".into())], ..Default::default() });
    let out = eval(&[a, b], &input("https://a/b", Some("b")));
    assert_eq!(out.headers, [("User-Agent".to_string(), "UA/1".to_string()), ("x-token".to_string(), "b".to_string())]);
    assert_eq!(out.start_paused, Some(true));
    assert_eq!(out.on_duplicate.as_deref(), Some("skip"));
}

#[test]
fn validation() {
    let ok = rule(RuleMatch { url: Some("^https://".into()), name: Some("*.zip".into()), ..Default::default() }, folder("Zips/{date:%Y}"));
    assert!(validate(&ok).is_ok());
    let bad = [
        rule(RuleMatch { url: Some("(".into()), ..Default::default() }, RuleActions::default()),
        rule(RuleMatch { min_size: Some(10), max_size: Some(1), ..Default::default() }, RuleActions::default()),
        rule(RuleMatch::default(), folder("{nope}")),
        rule(RuleMatch::default(), RuleActions { rename: Some("{date:%Q}".into()), ..Default::default() }),
        rule(RuleMatch::default(), RuleActions { replace: vec![("[".into(), String::new())], ..Default::default() }),
        rule(RuleMatch::default(), RuleActions { on_duplicate: Some("maybe".into()), ..Default::default() }),
        rule(RuleMatch::default(), RuleActions { headers: vec![("Bad Header".into(), "x".into())], ..Default::default() }),
        rule(RuleMatch { name: Some(" ; ".into()), ..Default::default() }, RuleActions::default()),
    ];
    for (i, r) in bad.iter().enumerate() {
        assert!(validate(r).is_err(), "bad rule {i} accepted");
    }
}

#[test]
fn huge_patterns_are_rejected() {
    let r = rule(RuleMatch { url: Some("a{1000}{1000}".into()), ..Default::default() }, RuleActions::default());
    assert!(validate(&r).is_err());
}

#[test]
fn needs_details_only_for_name_size_type_rules() {
    let host_only = rule(RuleMatch { host: Some("a.test".into()), ..Default::default() }, folder("A"));
    assert!(!needs_details(std::slice::from_ref(&host_only)));
    let by_name = rule(RuleMatch { name: Some("*.iso".into()), ..Default::default() }, folder("ISOs"));
    assert!(needs_details(&[host_only.clone(), by_name.clone()]));
    let renamer = rule(RuleMatch::default(), RuleActions { rename: Some("{name}".into()), ..Default::default() });
    assert!(needs_details(&[renamer]));
    let name_folder = rule(RuleMatch::default(), folder("By ext/{ext}"));
    assert!(needs_details(&[name_folder]));
    let off = Rule { enabled: false, ..by_name };
    assert!(!needs_details(&[off]));
    // Read the way render() reads them.
    for (f, want) in [("{ name }", true), ("x/{ ext}", true), ("{title}", true), ("{host}/{date:%Y}", false), ("{{name}}", false)] {
        assert_eq!(needs_details(&[rule(RuleMatch::default(), folder(f))]), want, "{f}");
    }
}

#[test]
fn placeholder_values_cannot_make_folders() {
    let now = now();
    let titled = |t: &'static str| Input { title: Some(t), ..input("https://a/x.mp4", Some("x.mp4")) };
    let r = |f: &str| rule(RuleMatch::default(), folder(f));
    // A title or name can't turn a rule's folder into a share, a drive or a deeper path.
    assert_eq!(evaluate(&[r("{title}")], &titled(r"\\evil\s"), &now).folder.as_deref(), Some("__evil_s"));
    assert_eq!(evaluate(&[r("{title}")], &titled(r"C:\x"), &now).folder.as_deref(), Some("C__x"));
    assert_eq!(evaluate(&[r("Videos/{title}")], &titled("../../up"), &now).folder.as_deref(), Some(r"Videos\.._.._up"));
    assert_eq!(render("{name}", &input("https://a/x", Some(r"a/b\c.zip")), &now).unwrap(), "a_b_c");
    // What the user typed still works: a drive, folders, a dated path.
    assert_eq!(evaluate(&[r("D:/Media/{name}")], &input("https://a/x", Some("clip.mp4")), &now).folder.as_deref(), Some(r"D:\Media\clip"));
    assert_eq!(render("{date:%Y/%m}/{host}", &input("https://www.h.test:8080/x", None), &now).unwrap(), "2026/11/h.test");
}

#[test]
fn host_parsing() {
    assert_eq!(host_of("https://user:pw@Files.Example.com:8443/a"), "files.example.com");
    assert_eq!(host_of("http://[::1]:80/x"), "[::1]");
    assert_eq!(host_of("example.com/x"), "example.com");
}

#[test]
fn rules_round_trip_as_json() {
    let r = rule(RuleMatch { name: Some("*.iso".into()), ..Default::default() }, folder("ISOs"));
    let j = serde_json_like(&r);
    assert!(j.contains("\"enabled\":true"));
    // Missing fields fall back to defaults (older/newer clients).
    let parsed: Rule = sdm_proto_from_json(r#"{"name":"x","when":{"host":"a.test"}}"#);
    assert!(parsed.enabled);
    assert_eq!(parsed.when.host.as_deref(), Some("a.test"));
}

fn serde_json_like(r: &Rule) -> String {
    serde_json::to_string(r).unwrap()
}

fn sdm_proto_from_json(s: &str) -> Rule {
    serde_json::from_str(s).unwrap()
}

#[test]
fn post_actions_accumulate_and_validate() {
    use sdm_proto::PostAction;
    let extract = PostAction::Extract { delete_archive: true };
    let hook = PostAction::Webhook { url: "https://hooks.example.com/sdm".into() };
    let rules = vec![
        Rule {
            name: "archives".into(),
            when: RuleMatch { name: Some("*.zip".into()), ..Default::default() },
            then: RuleActions { post: vec![extract.clone()], ..Default::default() },
            ..Default::default()
        },
        Rule {
            name: "everything".into(),
            then: RuleActions { post: vec![extract.clone(), hook.clone()], ..Default::default() },
            ..Default::default()
        },
    ];
    let input = Input { url: "https://x.example/a.zip", name: Some("a.zip"), kind: "http", category: "Compressed", ..Default::default() };
    let out = evaluate(&rules, &input, &chrono::Local::now());
    assert_eq!(out.post, [extract, hook], "added in order, no repeats");

    let bad = |post: PostAction| validate(&Rule { then: RuleActions { post: vec![post], ..Default::default() }, ..Default::default() });
    assert!(bad(PostAction::Webhook { url: "ftp://x".into() }).is_err());
    assert!(bad(PostAction::Move { folder: " ".into() }).is_err());
    assert!(bad(PostAction::Move { folder: "{nope}".into() }).is_err());
    assert!(bad(PostAction::Run { program: "".into(), args: vec![] }).is_err());
    assert!(bad(PostAction::Move { folder: "Sorted/{host}".into() }).is_ok());
}
