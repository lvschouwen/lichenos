//! Review records: a port of orchestration/tools/orchrec.py (parse_review, is_closed, verdict_ok). Rust and Python must
//! agree on what "ok" means, so this follows the Python line by line, quirks included: the first section of a title
//! wins, the first header key wins, a missing verdict is "pending".
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub id: String,
    pub severity: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Review {
    pub meta: BTreeMap<String, String>,
    pub findings: Vec<Finding>,
    pub verdict: String,
}

/// `^([a-z][a-z0-9_-]*):\s?(.*)$` on one line.
fn header(line: &str) -> Option<(&str, &str)> {
    let (k, v) = line.split_once(':')?;
    let mut c = k.chars();
    let ok = c.next().is_some_and(|f| f.is_ascii_lowercase())
        && c.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-');
    ok.then(|| (k, v.strip_prefix(' ').unwrap_or(v).trim()))
}

/// The value after the first `key` that is followed by at least one character `ok` accepts (`re.search` goes on past
/// an occurrence that does not match).
fn value_of<'a>(text: &'a str, key: &str, ok: impl Fn(char) -> bool) -> Option<&'a str> {
    text.match_indices(key).find_map(|(i, _)| {
        let rest = &text[i + key.len()..];
        let n = rest.find(|c: char| !ok(c)).unwrap_or(rest.len());
        (n > 0).then(|| &rest[..n])
    })
}

/// `^- \[([A-Za-z]+\d+)\]\s*(.*)$`
fn finding(line: &str) -> Option<Finding> {
    let rest = line.strip_prefix("- [")?;
    let (id, tail) = rest.split_once(']')?;
    let letters = id.chars().take_while(char::is_ascii_alphabetic).count();
    let digits = &id[letters..];
    if letters == 0 || digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let tail = tail.trim_start();
    Some(Finding {
        id: id.into(),
        severity: value_of(tail, "severity=", |c| !c.is_whitespace()).unwrap_or("?").into(),
        status: value_of(tail, "status=", |c| c.is_alphanumeric() || c == '_').unwrap_or("open").into(),
    })
}

pub fn parse(text: &str) -> Review {
    let mut head = vec![];
    let mut secs: Vec<(String, Vec<&str>)> = vec![];
    for line in text.lines() {
        if let Some(t) = line.strip_prefix("## ") {
            secs.push((t.trim().into(), vec![]));
        } else if let Some(s) = secs.last_mut() {
            s.1.push(line);
        } else {
            head.push(line);
        }
    }
    let section = |name: &str| secs.iter().find(|(t, _)| t == name).map(|(_, l)| l);
    let mut meta = BTreeMap::new();
    for l in head {
        if let Some((k, v)) = header(l) {
            meta.entry(k.to_string()).or_insert_with(|| v.to_string());
        }
    }
    let findings = section("findings").map(|l| l.iter().filter_map(|x| finding(x)).collect()).unwrap_or_default();
    let verdict = section("verdict")
        .and_then(|l| l.iter().map(|x| x.trim()).find(|x| !x.is_empty()))
        .unwrap_or("pending")
        .to_string();
    Review { meta, findings, verdict }
}

/// Closed = fixed, verified, wontfix or deferred; a wontfix or deferred critical or high one stays open (#686).
pub fn is_closed(f: &Finding) -> bool {
    let closed = ["fixed", "wontfix", "verified", "deferred"].contains(&f.status.as_str());
    let waved =
        ["deferred", "wontfix"].contains(&f.status.as_str()) && ["critical", "high"].contains(&f.severity.as_str());
    closed && !waved
}

/// ok-to-merge, or ok-after whose listed findings are all closed.
pub fn verdict_ok(r: &Review) -> bool {
    let v = &r.verdict;
    if v.starts_with("ok-to-merge") {
        return true;
    }
    if v.starts_with("ok-after") {
        let ids: Vec<&str> = v
            .split_once(':')
            .map(|(_, l)| l.split(',').map(str::trim).filter(|x| !x.is_empty()).collect())
            .unwrap_or_default();
        // a later finding of the same id replaces an earlier one, as a Python dict does
        let by_id: BTreeMap<&str, &Finding> = r.findings.iter().map(|f| (f.id.as_str(), f)).collect();
        return ids.iter().all(|i| by_id.get(i).is_some_and(|f| is_closed(f)));
    }
    false
}

/// The end of a record's `range:` ("origin/main...c668a736  (...)" gives "c668a736").
pub fn range_end(range: &str) -> String {
    let first = range.split_whitespace().next().unwrap_or("");
    first.rsplit("...").next().and_then(|s| s.rsplit("..").next()).unwrap_or("").to_string()
}

pub fn dir(state: &Path) -> PathBuf {
    state.join("reviews")
}

/// Every record of an issue: files named `<issue>-<reviewer>.md`.
pub fn of_issue(state: &Path, issue: u64) -> Vec<(String, Review)> {
    all(state).into_iter().filter(|(n, _)| n.split('-').next() == Some(&issue.to_string())).collect()
}

pub fn all(state: &Path) -> Vec<(String, Review)> {
    let mut names: Vec<String> = std::fs::read_dir(dir(state))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".md"))
        .collect();
    names.sort();
    names
        .into_iter()
        .filter_map(|n| {
            Some((n.trim_end_matches(".md").to_string(), parse(&std::fs::read_to_string(dir(state).join(&n)).ok()?)))
        })
        .collect()
}

/// The reasons an issue's records refuse a merge: one per record that is not ok.
pub fn not_ok(state: &Path, issue: u64) -> Vec<String> {
    of_issue(state, issue)
        .into_iter()
        .filter(|(_, r)| !verdict_ok(r))
        .map(|(n, r)| format!("review {n} is not ok ({})", r.verdict))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE: &str = "issue: 659\nrange: origin/v3...c668a736  (bb268d0d..c668a736)\nreviewer: review-659 (x)\n\
        started: 2026-11-28\n## findings\n- [H1] severity=high status=open file=a.rs:1 | d | scenario: s | fix: f\n\
        ## phase 2 (not defects)\n- later\n## coverage\n- done: all\n- remaining: none\n## verdict\nok-after: H1\n";

    #[test]
    fn the_live_format_parses_and_an_open_finding_blocks_ok_after() {
        let r = parse(LIVE);
        assert_eq!(r.meta["issue"], "659");
        assert_eq!(r.findings, vec![Finding { id: "H1".into(), severity: "high".into(), status: "open".into() }]);
        assert!(!verdict_ok(&r));
        assert_eq!(range_end(&r.meta["range"]), "c668a736");
        let fixed = parse(&LIVE.replace("status=open", "status=fixed:deadbee"));
        assert!(verdict_ok(&fixed));
    }

    #[test]
    fn a_waved_serious_finding_stays_open_and_a_minor_one_may_be_deferred() {
        let f = |sev: &str, st: &str| Finding { id: "H1".into(), severity: sev.into(), status: st.into() };
        assert!(!is_closed(&f("high", "deferred")) && !is_closed(&f("critical", "wontfix")));
        assert!(
            is_closed(&f("medium", "deferred")) && is_closed(&f("high", "verified")) && !is_closed(&f("low", "open"))
        );
    }

    #[test]
    fn verdict_words_and_their_quirks() {
        let v = |t: &str| {
            verdict_ok(&parse(&format!("## findings\n- [M1] severity=medium status=fixed\n## verdict\n{t}\n")))
        };
        assert!(v("ok-to-merge") && v("ok-to-merge: all fine"));
        assert!(v("ok-after") && v("ok-after:") && v("ok-after: M1"), "no listed id passes, as in Python");
        assert!(!v("ok-after: M1, M2") && !v("changes-needed") && !v("pending"));
        assert_eq!(parse("## findings\n").verdict, "pending", "no verdict section");
        assert_eq!(parse("## verdict\n\n  \n ok-to-merge \n").verdict, "ok-to-merge");
    }

    #[test]
    fn the_first_section_and_the_first_header_win_and_search_goes_past_a_bad_hit() {
        let r = parse("issue: 1\nissue: 2\n## verdict\nok-to-merge\n## verdict\nnope\n");
        assert_eq!((r.meta["issue"].as_str(), r.verdict.as_str()), ("1", "ok-to-merge"));
        let f = finding("- [L2] status=: severity= status=verified severity=low").unwrap();
        assert_eq!((f.status.as_str(), f.severity.as_str()), ("verified", "low"));
        assert!(finding("- [x] a").is_none() && finding("- [H] a").is_none() && finding("* [H1] a").is_none());
        let d = finding("- [H1]no severity here").unwrap();
        assert_eq!((d.severity.as_str(), d.status.as_str()), ("?", "open"));
    }

    #[test]
    fn only_records_of_the_issue_count() {
        let d = std::env::temp_dir().join(format!("orch-rev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(dir(&d)).unwrap();
        std::fs::write(dir(&d).join("12-a.md"), "## verdict\nok-to-merge\n").unwrap();
        std::fs::write(dir(&d).join("12-b.md"), "## verdict\nchanges\n").unwrap();
        std::fs::write(dir(&d).join("123-a.md"), "## verdict\nchanges\n").unwrap();
        assert_eq!(not_ok(&d, 12).len(), 1);
        assert!(not_ok(&d, 7).is_empty());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
