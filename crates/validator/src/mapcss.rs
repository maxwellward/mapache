//! Tag-checking rules in JOSM's validator MapCSS ("tag checker") format,
//! so the community's rule files can run here:
//!
//! ```css
//! *[playground=old_swing] {
//!   throwWarning: tr("{0} is outdated", "{0.tag}");
//!   group: tr("outdated tags");
//!   fixAdd: "playground=swing";
//!   fixAdd: "swing:type=basket";
//!   assertMatch: "node playground=old_swing";
//! }
//! ```
//!
//! Selectors are read and matched by `mapache-mapcss` (ADR 0022), as map
//! styles are: node/way/area/relation/* with conditions (`[k]`, `[!k]`,
//! `[k=v]`, `=~`, `^=`, `~=`, `<`/`>`, `[k?]`, `[/key regex/]`…), links
//! (`relation[type=route] > way`, `∈`, `⧉`…) and the pseudo-classes the
//! data answers (:closed, :tagged, :new, :modified, :connection…). Here:
//! throwError / throwWarning / throwOther with `tr()` and
//! `{n.key}`/`{n.value}`/`{n.tag}`; fixAdd, fixRemove, fixChangeKey;
//! assertMatch/NoMatch as self-tests. Rules using anything else (classes,
//! style settings, pseudo-classes only guessed such as
//! :righthandtraffic, eval/tag functions…) are skipped and counted, never
//! half-applied.

use std::collections::BTreeMap;

use mapache_core::{DataSet, Prim};
use mapache_mapcss::{blocks, declarations, parse_selector, split_selectors, strip_comments, unquote, Block, Cond, Options, Selector};
use rustc_hash::FxHashMap;

use crate::Severity;

#[derive(Clone, Debug)]
enum FixOp {
    Add(String),
    Remove(String),
    ChangeKey(String, String),
}

#[derive(Clone, Debug)]
struct Rule {
    /// Stable id: a hash of the rule's text (survives reordering).
    id: String,
    /// The selectors as written, for people.
    selector_text: String,
    selectors: Vec<Selector>,
    severity: Severity,
    message: (String, Vec<String>),
    group: Option<String>,
    suggestion: Option<String>,
    fixes: Vec<FixOp>,
    asserts: Vec<(bool, String)>,
}

/// A parsed rule file.
#[derive(Clone, Debug, Default)]
pub struct RuleSet {
    pub name: String,
    rules: Vec<Rule>,
    /// Rules left out because they use unsupported MapCSS.
    pub skipped: usize,
    by_key: FxHashMap<String, Vec<u32>>,
    keyless: Vec<u32>,
}

/// A rule of a set, described.
#[derive(Clone, Debug, serde::Serialize)]
pub struct RuleInfo {
    pub id: String,
    pub selector: String,
    /// The message template ("{0} is deprecated").
    pub message: String,
    pub group: Option<String>,
    pub severity: Severity,
}

/// FNV-1a: small, stable across runs and platforms.
fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

/// One rule firing on one object.
#[derive(Clone, Debug)]
pub struct Hit {
    /// The rule's id.
    pub rule: String,
    pub severity: Severity,
    pub message: String,
    pub group: Option<String>,
    pub suggestion: Option<String>,
    /// Tag changes of the fix: key → Some(value) or None (remove).
    pub fix: Option<BTreeMap<String, Option<String>>>,
}

// ------------------------------------------------------------- scanning

/// `tr("fmt", "a", "b")` or `"text"` → (format, args). None if it uses
/// anything else.
fn parse_text(v: &str) -> Option<(String, Vec<String>)> {
    let v = v.trim();
    if v.starts_with('"') {
        return Some((unquote(v), Vec::new()));
    }
    let inner = v.strip_prefix("tr(")?.strip_suffix(')')?;
    let parts = mapache_mapcss::split_at(inner, b',');
    if parts.iter().any(|p| !p.starts_with('"')) {
        return None;
    }
    let mut it = parts.into_iter().map(unquote);
    Some((it.next()?, it.collect()))
}

impl RuleSet {
    pub fn parse(name: &str, src: &str) -> RuleSet {
        let src = strip_comments(src);
        let mut rules = Vec::new();
        let mut skipped = 0;
        for Block { selectors: sel, body, .. } in blocks(&src) {
            if sel.starts_with('@') || sel == "meta" || sel.starts_with("meta[") {
                if !sel.starts_with("meta") {
                    skipped += 1;
                }
                continue;
            }
            let selectors: Option<Vec<Selector>> = split_selectors(&sel).into_iter().map(|s| parse_selector(s, Options::default()).ok().filter(checkable)).collect();
            let Some(selectors) = selectors.filter(|s| !s.is_empty()) else {
                skipped += 1;
                continue;
            };
            let id = format!("{:012x}", fnv(&format!("{sel}{{{body}}}")) & 0xffff_ffff_ffff);
            let selector_text: String = sel.split_whitespace().collect::<Vec<_>>().join(" ");
            let mut rule = Rule { id, selector_text, selectors, severity: Severity::Warning, message: (String::new(), Vec::new()), group: None, suggestion: None, fixes: Vec::new(), asserts: Vec::new() };
            let mut throws = false;
            let mut ok = true;
            for (k, v) in declarations(&body) {
                match k.as_str() {
                    "throwError" | "throwWarning" | "throwOther" => {
                        rule.severity = match k.as_str() {
                            "throwError" => Severity::Error,
                            "throwWarning" => Severity::Warning,
                            _ => Severity::Info,
                        };
                        match parse_text(&v) {
                            Some(m) => rule.message = m,
                            None => ok = false,
                        }
                        throws = true;
                    }
                    "group" => rule.group = parse_text(&v).map(|m| m.0),
                    "suggestAlternative" => rule.suggestion = parse_text(&v).map(|m| m.0),
                    "fixAdd" => match parse_text(&v) {
                        Some((t, a)) if a.is_empty() => rule.fixes.push(FixOp::Add(t)),
                        _ => ok = false,
                    },
                    "fixRemove" => match parse_text(&v) {
                        Some((t, a)) if a.is_empty() => rule.fixes.push(FixOp::Remove(t)),
                        _ => ok = false,
                    },
                    "fixChangeKey" => match parse_text(&v).and_then(|(t, _)| t.split_once("=>").map(|(a, b)| (a.trim().to_string(), b.trim().to_string()))) {
                        Some((a, b)) => rule.fixes.push(FixOp::ChangeKey(a, b)),
                        None => ok = false,
                    },
                    "assertMatch" => rule.asserts.push((true, unquote(&v))),
                    "assertNoMatch" => rule.asserts.push((false, unquote(&v))),
                    "fixDeleteObject" | "fixMessage" | "-osmoseItemClassLevel" | "-osmoseTags" | "-osmoseAssertMatchWithContext" | "-osmoseAssertNoMatchWithContext" => {}
                    // A class for other rules: those using classes are
                    // skipped (`checkable`), so setting one changes nothing.
                    k if k.starts_with("set ") || k.starts_with("set.") => {}
                    _ => ok = false, // set, eval, classes…
                }
            }
            if !throws || !ok {
                skipped += 1;
                continue;
            }
            rules.push(rule);
        }
        let mut by_key: FxHashMap<String, Vec<u32>> = FxHashMap::default();
        let mut keyless = Vec::new();
        for (i, r) in rules.iter().enumerate() {
            let keys: Vec<Option<&str>> = r.selectors.iter().map(|s| s.conds.iter().find_map(Cond::required_key)).collect();
            if keys.iter().all(Option::is_some) {
                let mut ks: Vec<&str> = keys.into_iter().flatten().collect();
                ks.sort_unstable();
                ks.dedup();
                for k in ks {
                    by_key.entry(k.to_string()).or_default().push(i as u32);
                }
            } else {
                keyless.push(i as u32);
            }
        }
        RuleSet { name: name.into(), rules, skipped, by_key, keyless }
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// What each rule is, for people to turn them on and off.
    pub fn rules(&self) -> Vec<RuleInfo> {
        self.rules
            .iter()
            .map(|r| RuleInfo { id: r.id.clone(), selector: r.selector_text.clone(), message: r.message.0.clone(), group: r.group.clone(), severity: r.severity })
            .collect()
    }

    /// Rules firing on `p`.
    pub fn check(&self, ds: &DataSet, p: Prim) -> Vec<Hit> {
        self.check_some(ds, p, &|_| true)
    }

    /// Rules firing on `p`, among those `on` lets through (by rule id).
    pub fn check_some(&self, ds: &DataSet, p: Prim, on: &dyn Fn(&str) -> bool) -> Vec<Hit> {
        let tags: Vec<(&str, &str)> = ds.tag_pairs(p).collect();
        let mut cand = self.keyless.clone();
        for (k, _) in &tags {
            if let Some(v) = self.by_key.get(*k) {
                cand.extend_from_slice(v);
            }
        }
        cand.sort_unstable();
        cand.dedup();
        let mut out = Vec::new();
        for i in cand {
            let r = &self.rules[i as usize];
            if !on(&r.id) {
                continue;
            }
            if let Some(sel) = r.selectors.iter().find(|s| s.matches(ds, p, &tags, &[])) {
                out.push(hit(r, sel, &tags));
            }
        }
        out
    }

    /// Run the rules' own assertMatch/assertNoMatch examples:
    /// (passed, failed, a few failure descriptions).
    pub fn self_test(&self) -> (usize, usize, Vec<String>) {
        let (mut pass, mut fail, mut why) = (0, 0, Vec::new());
        for (ri, r) in self.rules.iter().enumerate() {
            for (expect, example) in &r.asserts {
                let Some((ds, p)) = example_object(example) else { continue };
                let tags: Vec<(&str, &str)> = ds.tag_pairs(p).collect();
                let got = r.selectors.iter().any(|s| s.matches(&ds, p, &tags, &[]));
                if got == *expect {
                    pass += 1;
                } else {
                    fail += 1;
                    if why.len() < 10 {
                        why.push(format!("rule {ri} \"{}\": {} expected {}", r.message.0, example, if *expect { "match" } else { "no match" }));
                    }
                }
            }
        }
        (pass, fail, why)
    }
}

/// A selector a check can run: no classes (set by other rules, which a
/// check doesn't apply), no style settings, no subparts.
fn checkable(s: &Selector) -> bool {
    fn styling(c: &Cond) -> bool {
        match c {
            Cond::Class(..) | Cond::Setting(..) => true,
            Cond::Not(inner) => styling(inner),
            _ => false,
        }
    }
    s.subpart == "default" && !s.all_conds().any(styling)
}

/// "way highway=primary name=\"A B\"" → a one-object data set.
fn example_object(s: &str) -> Option<(DataSet, Prim)> {
    let parts = mapache_core::text::words(s);
    let kind = parts.first()?.clone();
    let kv: Vec<(String, String)> = parts[1..].iter().filter_map(|t| t.split_once('=').map(|(k, v)| (k.to_string(), v.to_string()))).collect();
    let mut ds = DataSet::new();
    let tags = ds.make_tags(kv.iter());
    let m = |id| mapache_core::Meta { id, version: 1, ..Default::default() };
    let at = mapache_core::LatLon::from_degrees(0.0, 0.0);
    let p = match kind.as_str() {
        "node" => Prim::Node(ds.load_node(m(1), tags, at)),
        "way" => {
            let a = ds.load_node(m(1), Default::default(), at);
            let b = ds.load_node(m(2), Default::default(), mapache_core::LatLon::from_degrees(0.0, 0.001));
            Prim::Way(ds.load_way(m(3), tags, vec![a, b]))
        }
        "relation" => Prim::Relation(ds.load_relation(m(4), tags, Vec::new())),
        _ => return None,
    };
    ds.finish_load();
    Some((ds, p))
}

/// Expand `{0.key}`, `{1.value}`, `{2.tag}` against the matched selector.
fn expand(s: &str, sel: &Selector, tags: &[(&str, &str)]) -> String {
    let mut out = s.to_string();
    for (i, c) in sel.conds.iter().enumerate() {
        let k = match c {
            Cond::KeyRegex(re, false) => tags.iter().map(|(k, _)| *k).find(|k| re.is_match(k)),
            _ => c.key(),
        };
        let Some(k) = k else { continue };
        let v = tags.iter().find(|(tk, _)| *tk == k).map(|(_, v)| *v).unwrap_or("");
        out = out.replace(&format!("{{{i}.key}}"), k).replace(&format!("{{{i}.value}}"), v).replace(&format!("{{{i}.tag}}"), &format!("{k}={v}"));
    }
    out
}

fn hit(r: &Rule, sel: &Selector, tags: &[(&str, &str)]) -> Hit {
    let (fmt, args) = &r.message;
    let mut msg = fmt.replace("''", "'");
    for (i, a) in args.iter().enumerate() {
        msg = msg.replace(&format!("{{{i}}}"), &expand(a, sel, tags));
    }
    let msg = expand(&msg, sel, tags);
    let fix = (!r.fixes.is_empty()).then(|| {
        let mut changes: BTreeMap<String, Option<String>> = BTreeMap::new();
        for f in &r.fixes {
            match f {
                FixOp::Add(t) => {
                    if let Some((k, v)) = expand(t, sel, tags).split_once('=') {
                        changes.insert(k.trim().to_string(), Some(v.trim().to_string()));
                    }
                }
                FixOp::Remove(k) => {
                    changes.insert(expand(k, sel, tags), None);
                }
                FixOp::ChangeKey(a, b) => {
                    let (a, b) = (expand(a, sel, tags), expand(b, sel, tags));
                    if let Some((_, v)) = tags.iter().find(|(k, _)| *k == a) {
                        changes.insert(a.clone(), None);
                        changes.insert(b, Some(v.to_string()));
                    }
                }
            }
        }
        changes
    });
    Hit {
        rule: r.id.clone(),
        severity: r.severity,
        message: msg,
        group: r.group.clone(),
        suggestion: r.suggestion.as_deref().map(|s| expand(s, sel, tags)),
        fix: fix.filter(|f| !f.is_empty()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Rules written for these tests (JOSM's rule files are GPL: none of
    // their text here, ADR 0005).
    const RULES: &str = r#"
meta { title: "test"; }
/* outdated */
*[playground=old_swing] {
  throwWarning: tr("{0} is outdated", "{0.tag}");
  group: tr("outdated tags");
  suggestAlternative: "playground=swing + swing:type=basket";
  fixAdd: "playground=swing";
  fixAdd: "swing:type=basket";
  assertMatch: "node playground=old_swing";
  assertNoMatch: "node playground=swing";
}
way[tracktype][!highway] {
  throwWarning: tr("{0} without {1}", "{0.key}", "{1.key}");
  fixRemove: "{0.key}";
  assertMatch: "way tracktype=grade1";
}
*[name=~/^\s|\s$/] { throwError: tr("{0} has leading or trailing space", "{0.key}"); assertMatch: "node name=\" x\""; }
*[maxspeed][maxspeed>200] { throwWarning: "very high maxspeed"; assertMatch: "way maxspeed=250"; assertNoMatch: "way maxspeed=50"; }
*[fixme_old] { fixChangeKey: "fixme_old => fixme"; throwOther: "rename"; }
*[x] { set .foo; }
way > node[y] { throwWarning: "child"; }
*[z] { throwWarning: tr("{0}", eval(tag("z"))); }
@supports (min-josm-version: 1) { *[q] { throwWarning: "q"; } }
"#;

    #[test]
    fn parses_matches_fixes_and_skips() {
        let rs = RuleSet::parse("test", RULES);
        assert_eq!(rs.len(), 6);
        assert_eq!(rs.skipped, 3, "set, eval and @supports");
        let (pass, fail, why) = rs.self_test();
        assert_eq!(fail, 0, "{why:?}");
        assert_eq!(pass, 6);

        let (ds, p) = example_object("node playground=old_swing").unwrap();
        let h = &rs.check(&ds, p)[0];
        assert_eq!(h.message, "playground=old_swing is outdated");
        let f = h.fix.as_ref().unwrap();
        assert_eq!(f["playground"].as_deref(), Some("swing"));
        assert_eq!(f["swing:type"].as_deref(), Some("basket"));

        let (ds, p) = example_object("way tracktype=grade2").unwrap();
        let h = &rs.check(&ds, p)[0];
        assert_eq!(h.message, "tracktype without highway");
        assert_eq!(h.fix.as_ref().unwrap()["tracktype"], None);

        let (ds, p) = example_object("node fixme_old=check").unwrap();
        let f = rs.check(&ds, p)[0].fix.clone().unwrap();
        assert_eq!(f["fixme"].as_deref(), Some("check"));
        assert_eq!(f["fixme_old"], None);

        // A child selector: a node of a way.
        let mut ds = DataSet::new();
        let m = |id| mapache_core::Meta { id, version: 1, ..Default::default() };
        let t = ds.make_tags([("y", "1")]);
        let n = ds.load_node(m(1), t.clone(), mapache_core::LatLon::from_degrees(0.0, 0.0));
        let other = ds.load_node(m(2), Default::default(), mapache_core::LatLon::from_degrees(0.0, 0.001));
        ds.load_way(m(3), Default::default(), vec![n, other]);
        let lone = ds.load_node(m(4), t, mapache_core::LatLon::from_degrees(1.0, 0.0));
        ds.finish_load();
        assert!(rs.check(&ds, Prim::Node(n)).iter().any(|h| h.message == "child"));
        assert!(!rs.check(&ds, Prim::Node(lone)).iter().any(|h| h.message == "child"), "not in a way");
    }

    #[test]
    fn messages_fill_regex_keys_and_unescape_quotes() {
        let rs = RuleSet::parse("t", "*[!wikipedia][/^wikipedia:/] { throwWarning: tr(\"''{0}'' tag is set, but no ''{1}'' tag.\", \"{1.key}\", \"{0.key}\"); }");
        let (ds, p) = example_object("node wikipedia:en=a").unwrap();
        assert_eq!(rs.check(&ds, p)[0].message, "'wikipedia:en' tag is set, but no 'wikipedia' tag.");
    }

    #[test]
    fn rules_never_fire_on_guesses_or_styling() {
        let rs = RuleSet::parse("t", "way:righthandtraffic[oneway] { throwWarning: \"a\"; } way.x { throwWarning: \"b\"; } way[setting(\"s\")] { throwWarning: \"c\"; } way::casing { throwWarning: \"d\"; } node:connection[k] { throwWarning: \"e\"; }");
        assert_eq!((rs.len(), rs.skipped), (1, 4));
    }

}
