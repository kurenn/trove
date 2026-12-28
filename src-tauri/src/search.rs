// search.rs — ranks models by how well their NAME matches what was typed,
// tolerating separators, joined words, accents and one wrong letter. Pure: it
// knows only `std`, so every rule is testable with hand-built entries.
//
// Two forms of a text are compared. The KEY form is folded (lowercase, accents
// off) with each run of separators turned into one space; the COMPACT form is
// the key form without the spaces, which is what lets "koiflexi" meet
// "Koi Flexi". An offset is only ever used on the buffer it was computed on,
// and every index and slice is checked: a release build aborts on a panic.

/// A word this long filters results; a shorter one only hints at the order.
const TERM_CHARS: usize = 3;
/// A compacted term this long may match across the separators of any field;
/// a shorter one would turn up inside unrelated joined words.
const JOINED_CHARS: usize = 5;
/// This many prefix or word-start matches make a typo guess unnecessary.
const NEAR_STRONG: usize = 3;
const NEAR_MAX_CHARS: usize = 64;
const NEAR_MAX_WORDS: usize = 6;
const NEAR_CAP: usize = 8;

/// Raw text of one model.
pub struct Entry {
    pub id: String,
    pub added: String, // "YYYY-MM-DD"; ordering key only
    pub name: String,
    pub folder_parts: Vec<String>, // components under the library root
    pub tags: Vec<String>,
    pub creator: String,    // display name, "" if none
    pub collection: String, // display name, "" if none
    pub files: Vec<String>, // every file name, parts and non-parts
}

/// How well a model matches. The declaration order IS the ranking, best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    ExactName,
    CompactName,
    NamePrefix,
    WordStarts,
    Near,
    NameSubstring,
    Mixed,
    Other,
}

pub struct Hit<'a> {
    pub id: &'a str,
    #[cfg_attr(not(test), allow(dead_code))]
    pub tier: Tier,
}

/// One model with its text already folded.
struct Model {
    id: String,
    name_key: String,
    name: Vec<char>,    // compact form of the name
    starts: Vec<usize>, // where a word begins, as indices into `name`
    // Every field, name first, joined only by '\n'. No folded term can hold
    // one, so no match spans two fields or two files.
    hay: String,   // in key form
    joint: String, // in compact form
}

/// All models, newest first and then by id: the order of ties.
pub struct Snapshot {
    models: Vec<Model>,
}

/// A piece of the query. A model matches literally when it shows every term
/// somewhere, or when its name begins with the whole query. A near match may
/// miss one.
struct Term {
    key: String,
    compact: String,
    chars: Vec<char>, // `compact` again, for matching against names
}

struct Query {
    key: String,
    compact: Vec<char>,
    terms: Vec<Term>,
    long: Vec<Vec<char>>,  // words of TERM_CHARS or more
    short: Vec<Vec<char>>, // the others
}

fn is_separator(c: char) -> bool {
    c.is_whitespace() || matches!(c, '-' | '_' | '/' | '\\')
}

/// Lowercase without accents. May give several chars, or none for a combining
/// mark. The accent list is closed: a letter outside it stays as it is.
fn fold(c: char) -> impl Iterator<Item = char> {
    c.to_lowercase()
        .map(|l| if l == 'ς' { 'σ' } else { l })
        .filter(|l| !('\u{300}'..='\u{36f}').contains(l))
        .map(|l| match l {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
            'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => 'c',
            'ď' => 'd',
            'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => 'e',
            'ĝ' | 'ğ' | 'ġ' | 'ģ' => 'g',
            'ĥ' => 'h',
            'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' => 'i',
            'ĵ' => 'j',
            'ķ' => 'k',
            'ĺ' | 'ļ' | 'ľ' => 'l',
            'ñ' | 'ń' | 'ņ' | 'ň' => 'n',
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ō' | 'ŏ' | 'ő' => 'o',
            'ŕ' | 'ŗ' | 'ř' => 'r',
            'ś' | 'ŝ' | 'ş' | 'š' => 's',
            'ţ' | 'ť' => 't',
            'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => 'u',
            'ŵ' => 'w',
            'ý' | 'ÿ' | 'ŷ' => 'y',
            'ź' | 'ż' | 'ž' => 'z',
            other => other,
        })
}

fn key(s: &str) -> String {
    let mut out = String::new();
    let mut gap = false;
    for c in s.chars() {
        if is_separator(c) {
            gap = true;
            continue;
        }
        for f in fold(c) {
            if gap && !out.is_empty() {
                out.push(' ');
            }
            gap = false;
            out.push(f);
        }
    }
    out
}

/// A name in compact form, with the positions where its words begin: after a
/// separator, after punctuation ("(Foldable)") and at a camel-case hump.
fn name_words(name: &str) -> (Vec<char>, Vec<usize>) {
    let mut chars = Vec::new();
    let mut starts = Vec::new();
    let mut gap = true;
    // Original and folded form of the last char that emitted anything, so a
    // combining mark does not hide the letter before a hump.
    let mut previous: Option<(char, char)> = None;
    for c in name.chars() {
        if is_separator(c) {
            gap = true;
            continue;
        }
        for f in fold(c) {
            let begins = gap
                || previous.is_some_and(|(original, folded)| {
                    (f.is_alphanumeric() && !folded.is_alphanumeric())
                        || (c.is_uppercase() && original.is_lowercase())
                });
            if begins {
                starts.push(chars.len());
            }
            chars.push(f);
            gap = false;
            previous = Some((c, f));
        }
    }
    (chars, starts)
}

impl Term {
    fn new(key: String) -> Term {
        let compact = key.replace(' ', "");
        let chars = compact.chars().collect();
        Term { key, compact, chars }
    }
}

impl Query {
    /// None for a query with nothing but separators.
    fn parse(raw: &str) -> Option<Query> {
        let qkey = key(raw);
        if qkey.is_empty() {
            return None;
        }
        let compact = qkey.chars().filter(|&c| c != ' ').collect();
        let (long, short): (Vec<Vec<char>>, Vec<Vec<char>>) = qkey
            .split(' ')
            .map(|w| w.chars().collect::<Vec<char>>())
            .partition(|w| w.len() >= TERM_CHARS);
        let mut terms: Vec<String> = long.iter().map(|w| w.iter().collect()).collect();
        if terms.is_empty() {
            // Only short words: what was typed as one token ("ab-cd") is still
            // long enough to filter by.
            terms = raw
                .split_whitespace()
                .map(key)
                .filter(|k| k.chars().count() >= TERM_CHARS)
                .collect();
        }
        if terms.is_empty() {
            terms.push(qkey.clone());
        }
        let terms = terms.into_iter().map(Term::new).collect();
        Some(Query { key: qkey, compact, terms, long, short })
    }

    /// Whether the query is specific enough to guess at a typo.
    fn allows_near(&self) -> bool {
        if self.compact.len() > NEAR_MAX_CHARS || self.long.len() > NEAR_MAX_WORDS {
            return false;
        }
        match self.long.as_slice() {
            [word] => word.len() >= 4 && word.iter().all(|c| c.is_alphanumeric()),
            words => words.len() >= 2 && words.iter().map(Vec::len).sum::<usize>() >= 7,
        }
    }
}

/// Whether `w` is at most one missing, extra, wrong or swapped letter away
/// from a prefix of `s`. `strict` also requires the first three letters right.
fn one_edit_prefix(w: &[char], s: &[char], strict: bool) -> bool {
    let i = w.iter().zip(s).take_while(|(a, b)| a == b).count();
    if i == w.len() {
        return true;
    }
    if s.len() + 1 < w.len() || (strict && i < 3) {
        return false;
    }
    // Whether `s` from `at` on begins with `w` from `from` on. A start past the
    // end of either is "no".
    let resumes = |from: usize, at: usize| match (w.get(from..), s.get(at..)) {
        (Some(rest), Some(tail)) => tail.starts_with(rest),
        _ => false,
    };
    resumes(i, i + 1) // missing letter
        || resumes(i + 1, i) // extra letter
        || resumes(i + 1, i + 1) // wrong letter
        || (w.get(i) == s.get(i + 1) && w.get(i + 1) == s.get(i) && resumes(i + 2, i + 2)) // swap
}

/// Whether `b` is `a` with one pair of neighbouring letters exchanged.
fn adjacent_swap(a: &[char], b: &[char]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).position(|(x, y)| x != y).is_some_and(|i| {
            a.get(i) == b.get(i + 1) && a.get(i + 1) == b.get(i) && a.get(i + 2..) == b.get(i + 2..)
        })
}

/// Whole words at most one edit apart.
fn within_one_edit(a: &[char], b: &[char]) -> bool {
    if a.len() == b.len() {
        return a.iter().zip(b).filter(|(x, y)| x != y).count() <= 1 || adjacent_swap(a, b);
    }
    let (short, long) = if a.len() < b.len() { (a, b) } else { (b, a) };
    long.len() == short.len() + 1
        && (0..long.len()).any(|i| short.get(..i) == long.get(..i) && short.get(i..) == long.get(i + 1..))
}

/// Three letters say little, so a mistyped one must be close to a whole word of
/// the name, or be that word's first three letters with two swapped.
fn close_to_token(w: &[char], token: &str) -> bool {
    let x: Vec<char> = token.chars().collect();
    x.len() >= TERM_CHARS
        && (within_one_edit(w, &x) || x.get(..3).is_some_and(|head| adjacent_swap(w, head)))
}

impl Model {
    fn new(e: Entry) -> Model {
        let (name, starts) = name_words(&e.name);
        let keys: Vec<String> = std::iter::once(&e.name)
            .chain(&e.folder_parts)
            .chain(&e.tags)
            .chain([&e.creator, &e.collection])
            .chain(&e.files)
            .map(|field| key(field))
            .collect();
        let joint = keys.iter().map(|k| k.replace(' ', "")).collect::<Vec<_>>().join("\n");
        let hay = keys.join("\n");
        Model { id: e.id, name_key: key(&e.name), name, starts, hay, joint }
    }

    fn begins_word(&self, w: &[char]) -> bool {
        self.starts.iter().any(|&i| self.name.get(i..).is_some_and(|s| s.starts_with(w)))
    }

    fn evidences(&self, t: &Term) -> bool {
        self.hay.contains(&t.key)
            || self.name.starts_with(&t.chars)
            || (t.chars.len() >= JOINED_CHARS && self.joint.contains(&t.compact))
    }

    fn name_holds(&self, t: &Term) -> bool {
        self.name_key.contains(&t.key)
            || (t.chars.len() >= JOINED_CHARS
                && self.joint.split('\n').next().is_some_and(|name| name.contains(&t.compact)))
    }

    /// The literal match: the query begins the name, or the model shows every term.
    fn matches(&self, q: &Query) -> bool {
        self.name.starts_with(&q.compact) || q.terms.iter().all(|t| self.evidences(t))
    }

    /// Only meaningful for a model that `matches`.
    fn tier(&self, q: &Query) -> Tier {
        if self.name_key == q.key {
            Tier::ExactName
        } else if self.name == q.compact {
            Tier::CompactName
        } else if self.name.starts_with(&q.compact) {
            Tier::NamePrefix
        } else if q.terms.iter().all(|t| self.begins_word(&t.chars)) {
            Tier::WordStarts
        } else if q.terms.iter().all(|t| self.name_holds(t)) {
            Tier::NameSubstring
        } else if q.terms.iter().any(|t| self.name_key.contains(&t.key)) {
            Tier::Mixed
        } else {
            Tier::Other
        }
    }

    /// The word to read as mistyped: the only long word of the query, or the
    /// one long word out of several that begins no word of the name.
    fn edited_word<'q>(&self, q: &'q Query) -> Option<&'q [char]> {
        match q.long.as_slice() {
            [only] => Some(only),
            words => {
                let mut missing = words.iter().filter(|w| !self.begins_word(w));
                let w = missing.next()?;
                if missing.next().is_some() || !w.iter().all(|c| c.is_alphanumeric()) {
                    return None;
                }
                if w.len() == 3 && !self.name_key.split(' ').any(|x| close_to_token(w, x)) {
                    return None;
                }
                Some(w)
            }
        }
    }

    /// Order among near matches, or None if the name is not one edit away:
    /// accepted at the first word before later ones, then the shorter rest.
    fn near_order(&self, q: &Query) -> Option<(bool, usize)> {
        let w = self.edited_word(q)?;
        let strict = q.long.len() == 1 && w.len() == 4;
        self.starts.iter().find_map(|&i| {
            let rest = self.name.get(i..)?;
            one_edit_prefix(w, rest, strict).then(|| (i != 0, rest.len()))
        })
    }
}

/// The best names one edit away, in order. `candidates` come in snapshot order
/// and the sort is stable, so that order settles what is left.
fn near_matches<'a>(q: &Query, candidates: Vec<&'a Model>) -> Vec<&'a Model> {
    let mut close: Vec<((bool, usize), &Model)> = candidates
        .into_iter()
        .filter_map(|m| m.near_order(q).map(|order| (order, m)))
        .collect();
    close.sort_by_key(|&(order, _)| order);
    close.into_iter().take(NEAR_CAP).map(|(_, m)| m).collect()
}

impl Snapshot {
    pub fn build(mut entries: Vec<Entry>) -> Snapshot {
        entries.sort_by(|a, b| b.added.cmp(&a.added).then_with(|| a.id.cmp(&b.id)));
        Snapshot { models: entries.into_iter().map(Model::new).collect() }
    }

    /// The best `limit` models for `query`.
    pub fn rank(&self, query: &str, limit: usize) -> Vec<Hit<'_>> {
        let Some(q) = Query::parse(query) else {
            return Vec::new();
        };
        // (tier, place inside the tier, model). Pushed in snapshot order and
        // sorted stably.
        let mut found: Vec<(Tier, usize, &Model)> = Vec::new();
        let mut unmatched = Vec::new();
        for m in &self.models {
            if !m.matches(&q) {
                unmatched.push(m);
                continue;
            }
            let tier = m.tier(&q);
            // "v2 boat": among word-start matches, those that also have the
            // short words come first.
            let later = tier == Tier::WordStarts && !q.short.iter().all(|w| m.begins_word(w));
            found.push((tier, usize::from(later), m));
        }
        let named = found.iter().any(|f| matches!(f.0, Tier::ExactName | Tier::CompactName));
        let strong = found
            .iter()
            .filter(|f| matches!(f.0, Tier::NamePrefix | Tier::WordStarts))
            .count();
        // A typo is only guessed at when no name answers the query well.
        if !named && strong < NEAR_STRONG && q.allows_near() {
            for (place, m) in near_matches(&q, unmatched).into_iter().enumerate() {
                found.push((Tier::Near, place, m));
            }
        }
        found.sort_by_key(|&(tier, place, _)| (tier, place));
        // Truncation comes last: a cap applied earlier would drop an old model
        // with the best name in favour of newer weak matches.
        found
            .into_iter()
            .take(limit)
            .map(|(tier, _, m)| Hit { id: &m.id, tier })
            .collect()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.models.len()
    }

    #[cfg(test)]
    pub fn heap_bytes(&self) -> usize {
        use std::mem::size_of;
        let owned: usize = self
            .models
            .iter()
            .map(|m| {
                m.id.capacity()
                    + m.name_key.capacity()
                    + m.name.capacity() * size_of::<char>()
                    + m.starts.capacity() * size_of::<usize>()
                    + m.hay.capacity()
                    + m.joint.capacity()
            })
            .sum();
        self.models.capacity() * size_of::<Model>() + owned
    }
}

#[cfg(test)]
mod tests {
    use super::Tier::*;
    use super::*;

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn entry(id: &str, added: &str, name: &str) -> Entry {
        Entry {
            id: id.into(),
            added: added.into(),
            name: name.into(),
            folder_parts: Vec::new(),
            tags: Vec::new(),
            creator: String::new(),
            collection: String::new(),
            files: Vec::new(),
        }
    }

    /// An entry whose id is its name, all of one date, so ties go by name.
    fn named(name: &str) -> Entry {
        entry(name, "2026-01-01", name)
    }

    fn all_named(names: &[&str]) -> Vec<Entry> {
        names.iter().map(|n| named(n)).collect()
    }

    fn with_file(name: &str, file: &str) -> Entry {
        Entry { files: strings(&[file]), ..named(name) }
    }

    fn hits<'a>(s: &'a Snapshot, query: &str) -> Vec<(&'a str, Tier)> {
        s.rank(query, 500).iter().map(|h| (h.id, h.tier)).collect()
    }

    /// Each row: label, query, expected ids and tiers in order.
    fn check(s: &Snapshot, rows: &[(&str, &str, &[(&str, Tier)])]) {
        for &(label, query, want) in rows {
            assert_eq!(hits(s, query), want, "{label} query {query:?}");
        }
    }

    #[test]
    fn tiers_follow_the_documented_order() {
        // Dated so that date order is the reverse of tier order.
        let s = Snapshot::build(vec![
            entry("exact", "2026-01-01", "Batman Helmet"),
            entry("compact", "2026-01-02", "BatmanHelmet"),
            entry("prefix", "2026-01-03", "Batman Helmet V2"),
            entry("starts", "2026-01-04", "Helmet of Batman"),
            entry("substring", "2026-01-05", "Superbatman Helmets"),
            Entry {
                files: strings(&["batman_cowl.stl"]),
                ..entry("mixed", "2026-01-06", "Helmet Stand")
            },
            Entry {
                folder_parts: strings(&["Batman Helmet"]),
                ..entry("other", "2026-01-07", "Cowl Display")
            },
        ]);
        assert_eq!(
            hits(&s, "batman helmet"),
            [
                ("exact", ExactName),
                ("compact", CompactName),
                ("prefix", NamePrefix),
                ("starts", WordStarts),
                ("substring", NameSubstring),
                ("mixed", Mixed),
                ("other", Other),
            ],
            "[tiers] one model per tier"
        );
        assert_eq!(s.len(), 7, "[tiers/len] one model per entry");
        assert!(s.heap_bytes() > 0, "[tiers/heap] the snapshot owns its text");

        check(
            &Snapshot::build(all_named(&["Red Gizmo"])),
            &[("[same start]", "gizmo giz", &[("Red Gizmo", WordStarts)])],
        );

        let worked = Snapshot::build(vec![
            entry("a", "2026-03-01", "Batman Helmet"),
            entry("b", "2026-04-01", "BatmanHelmet V2"),
            Entry {
                files: strings(&["batman_cowl.stl"]),
                ..entry("c", "2026-05-01", "Helmet Stand")
            },
            Entry {
                folder_parts: strings(&["Props", "Batman Helmet", "STLs"]),
                ..entry("d", "2026-06-01", "Cowl Display")
            },
            entry("e", "2026-02-01", "Batmobile"),
            Entry { tags: strings(&["bat", "man"]), ..entry("f", "2026-07-01", "Wall Bracket") },
        ]);
        check(
            &worked,
            &[
                (
                    "[worked/two words]",
                    "batman helmet",
                    &[("a", ExactName), ("b", NamePrefix), ("c", Mixed), ("d", Other)],
                ),
                (
                    "[worked/joined]",
                    "batmanhelmet",
                    &[("a", CompactName), ("b", NamePrefix), ("d", Other)],
                ),
                (
                    "[worked/reversed]",
                    "helmet batman",
                    &[("b", WordStarts), ("a", WordStarts), ("c", Mixed), ("d", Other)],
                ),
                (
                    "[worked/bat]",
                    "bat",
                    &[
                        ("b", NamePrefix),
                        ("a", NamePrefix),
                        ("e", NamePrefix),
                        ("f", Other),
                        ("d", Other),
                        ("c", Other),
                    ],
                ),
                ("[worked/missing]", "batmn helmet", &[("a", Near), ("b", Near)]),
                ("[worked/first letter]", "xatman helmet", &[("a", Near), ("b", Near)]),
                ("[worked/swap]", "wall brakcet", &[("f", Near)]),
            ],
        );
    }

    #[test]
    fn cap_applies_after_ordering() {
        let mut entries: Vec<Entry> = (0..600)
            .map(|n| Entry {
                files: strings(&["gizmo.stl", "wodget.stl"]),
                ..entry(&format!("part{n:03}"), "2026-05-01", &format!("Part {n}"))
            })
            .collect();
        entries.extend((0..12).map(|n| {
            entry(&format!("widget{n:02}"), "2021-01-01", &format!("Widget {n}"))
        }));
        entries.push(entry("gizmo", "2020-01-01", "Gizmo"));
        let s = Snapshot::build(entries);

        let all = hits(&s, "gizmo");
        assert_eq!(
            (all.len(), all.first().copied()),
            (500, Some(("gizmo", ExactName))),
            "[cap/first] the oldest model has the best name"
        );
        let near = hits(&s, "wodget");
        assert_eq!(
            near.iter().filter(|h| h.1 == Near).count(),
            8,
            "[cap/near control] the third query has near hits"
        );
        for (reached, query, cuts) in [
            ("[cap/exact reached]", "gizmo", [("[cap/exact 5]", 5), ("[cap/exact 10]", 10)]),
            ("[cap/prefix reached]", "part", [("[cap/prefix 5]", 5), ("[cap/prefix 10]", 10)]),
            ("[cap/near reached]", "wodget", [("[cap/near 5]", 5), ("[cap/near 10]", 10)]),
        ] {
            let full = s.rank(query, 500);
            assert_eq!(full.len(), 500, "{reached} the cap is reached");
            for (label, limit) in cuts {
                let cut: Vec<&str> = s.rank(query, limit).iter().map(|h| h.id).collect();
                let head: Vec<&str> = full.iter().take(limit).map(|h| h.id).collect();
                assert_eq!(cut, head, "{label} limit {limit}");
            }
        }
    }

    #[test]
    fn every_word_must_match_the_same_model() {
        let apart = Snapshot::build(all_named(&["Red Dragon", "Blue Castle", "Dragon Castle"]));
        check(&apart, &[("[and/two models]", "dragon castle", &[("Dragon Castle", ExactName)])]);

        let owning = Snapshot::build(vec![with_file("Dragon", "castle_wall.stl")]);
        check(&owning, &[("[and/name and file]", "dragon castle", &[("Dragon", Mixed)])]);
    }

    #[test]
    fn no_match_spans_two_fields_or_files() {
        let s = Snapshot::build(vec![
            Entry {
                files: strings(&["sun", "set"]),
                tags: strings(&["ab", "cd"]),
                folder_parts: strings(&["storm", "rider"]),
                ..named("Apart")
            },
            Entry {
                files: strings(&["sunset"]),
                tags: strings(&["ab_cd"]),
                folder_parts: strings(&["storm rider"]),
                ..named("Control")
            },
        ]);
        check(
            &s,
            &[
                ("[fields/sunset]", "sunset", &[("Control", Other)]),
                ("[fields/stormrider]", "stormrider", &[("Control", Other)]),
                ("[fields/ab cd]", "ab cd", &[("Control", Other)]),
                // Two terms may come from two files.
                ("[fields/sun set]", "sun set", &[("Apart", Other), ("Control", Other)]),
            ],
        );
    }

    #[test]
    fn separators_and_joined_forms() {
        let koi = Snapshot::build(vec![
            entry("spaced", "2026-01-02", "Koi Flexi"),
            entry("camel", "2026-01-01", "KoiFlexi"),
        ]);
        let spaced: &[(&str, Tier)] = &[("spaced", ExactName), ("camel", CompactName)];
        check(
            &koi,
            &[
                ("[forms/space]", "koi flexi", spaced),
                ("[forms/hyphen]", "koi-flexi", spaced),
                ("[forms/underscore]", "koi_flexi", spaced),
                ("[forms/slash]", "koi/flexi", spaced),
                ("[forms/backslash]", "koi\\flexi", spaced),
                ("[forms/joined]", "koiflexi", &[("camel", ExactName), ("spaced", CompactName)]),
                ("[forms/reversed]", "flexi koi", &[("spaced", WordStarts), ("camel", WordStarts)]),
            ],
        );

        let gap = Snapshot::build(all_named(&["Koi Big Flexi", "Koi Flexi"]));
        check(
            &gap,
            &[
                ("[gap/joined]", "koiflexi", &[("Koi Flexi", CompactName)]),
                (
                    "[gap/spaced]",
                    "koi flexi",
                    &[("Koi Flexi", ExactName), ("Koi Big Flexi", WordStarts)],
                ),
            ],
        );

        let folder = Snapshot::build(vec![Entry {
            folder_parts: strings(&["Sun Set"]),
            ..named("Shelf")
        }]);
        check(
            &folder,
            &[
                ("[folder/control]", "sun", &[("Shelf", Other)]),
                ("[folder/four]", "suns", &[]),
                ("[folder/five]", "sunse", &[("Shelf", Other)]),
            ],
        );

        check(
            &Snapshot::build(all_named(&["Ab Cd Ef"])),
            &[("[short words/joined]", "abc def", &[("Ab Cd Ef", CompactName)])],
        );
        // Too short to be found across the space, but a near match from "Ab".
        check(
            &Snapshot::build(all_named(&["Zz Ab Cd"])),
            &[("[unevidenced]", "abcd", &[("Zz Ab Cd", Near)])],
        );
        check(
            &Snapshot::build(all_named(&["Flexi Koi"])),
            &[
                ("[camel query/typed]", "KoiFlexi", &[]),
                ("[camel query/control]", "koi flexi", &[("Flexi Koi", WordStarts)]),
            ],
        );
        check(
            &Snapshot::build(all_named(&["Batman"])),
            &[
                ("[extra word/absent]", "batman helmet", &[]),
                ("[extra word/control]", "batman", &[("Batman", ExactName)]),
            ],
        );
        check(
            &Snapshot::build(all_named(&["Lamp (Foldable)"])),
            &[("[punctuation]", "foldable", &[("Lamp (Foldable)", WordStarts)])],
        );
    }

    #[test]
    fn ties_are_newest_first_then_id() {
        let three = || {
            [
                entry("b", "2026-01-01", "Gizmo One"),
                entry("a", "2026-01-01", "Gizmo Two"),
                entry("c", "2026-02-01", "Gizmo Six"),
            ]
        };
        let want: &[(&str, Tier)] = &[("c", NamePrefix), ("a", NamePrefix), ("b", NamePrefix)];
        let forward = Snapshot::build(three().into_iter().collect());
        let backward = Snapshot::build(three().into_iter().rev().collect());
        check(&forward, &[("[ties/forward]", "gizmo", want)]);
        check(&backward, &[("[ties/backward]", "gizmo", want)]);

        for (label, query, hinted, newer) in [
            ("[ties/short first]", "v2 boat", "Boat V2", "Boat"),
            ("[ties/short last]", "dragon v2", "Dragon Egg V2", "Dragon Egg"),
        ] {
            let s = Snapshot::build(vec![
                entry(hinted, "2026-01-01", hinted),
                entry(newer, "2026-02-01", newer),
            ]);
            check(&s, &[(label, query, &[(hinted, WordStarts), (newer, WordStarts)])]);
        }
    }

    #[test]
    fn folding_rows() {
        // Every letter of the closed accent list, and a few outside it.
        for (label, letters, folded) in [
            ("[fold/a]", "àáâãäåāăą", "aaaaaaaaa"),
            ("[fold/c]", "çćĉċč", "ccccc"),
            ("[fold/d]", "ď", "d"),
            ("[fold/e]", "èéêëēĕėęě", "eeeeeeeee"),
            ("[fold/g]", "ĝğġģ", "gggg"),
            ("[fold/h]", "ĥ", "h"),
            ("[fold/i]", "ìíîïĩīĭį", "iiiiiiii"),
            ("[fold/jk]", "ĵķ", "jk"),
            ("[fold/l]", "ĺļľ", "lll"),
            ("[fold/n]", "ñńņň", "nnnn"),
            ("[fold/o]", "òóôõöōŏő", "oooooooo"),
            ("[fold/r]", "ŕŗř", "rrr"),
            ("[fold/s]", "śŝşš", "ssss"),
            ("[fold/t]", "ţť", "tt"),
            ("[fold/u]", "ùúûüũūŭůűų", "uuuuuuuuuu"),
            ("[fold/wyz]", "ŵýÿŷźżž", "wyyyzzz"),
            ("[fold/upper]", "ÀÉÎÕÜŽ", "aeiouz"),
            ("[fold/unlisted]", "ßæœøðþđħłŀıĳĸŉŋŧſșțơư", "ßæœøðþđħłŀıĳĸŉŋŧſșțơư"),
        ] {
            assert_eq!(key(letters), folded, "{label}");
        }

        let mascara = Snapshot::build(vec![
            entry("composed", "2026-01-03", "M\u{e1}scara"),
            entry("decomposed", "2026-01-02", "Ma\u{301}scara"),
            entry("plain", "2026-01-01", "Mascara"),
        ]);
        let all: &[(&str, Tier)] =
            &[("composed", ExactName), ("decomposed", ExactName), ("plain", ExactName)];
        check(
            &mascara,
            &[
                ("[accent/plain query]", "mascara", all),
                ("[accent/composed query]", "m\u{e1}scara", all),
                ("[accent/decomposed query]", "ma\u{301}scara", all),
            ],
        );

        for (label, name, query, tier) in [
            ("[script/enye]", "Niño", "nino", ExactName),
            ("[script/final sigma]", "κος", "κοσ", ExactName),
            ("[script/greek capitals]", "κος", "ΚΟΣ", ExactName),
            ("[script/combining hump]", "Cafe\u{301}Boat", "boat cafe", WordStarts),
            ("[script/dotted capital]", "İstanbul Tower", "tower istanbul", WordStarts),
            ("[script/japanese start]", "ドラゴンの置物台", "ドラゴ", NamePrefix),
            ("[script/japanese inside]", "ドラゴンの置物台", "の置物", NameSubstring),
            ("[script/cyrillic case]", "Зимний Замок", "ЗИМНИЙ замок", ExactName),
            ("[script/cyrillic order]", "Зимний Замок", "замок зимний", WordStarts),
        ] {
            check(&Snapshot::build(all_named(&[name])), &[(label, query, &[(name, tier)])]);
        }
    }

    #[test]
    fn query_term_rows() {
        let s = Snapshot::build(vec![with_file("Shelf", "ab-cd.stl"), named("Gizmo")]);
        let words = "gizmo ".repeat(50);
        let longer = format!("{words}absentword");
        assert!(words.len() >= 300, "[terms/length] the absent word lies past 300 chars");
        check(
            &s,
            &[
                ("[terms/empty]", "", &[]),
                ("[terms/blank]", "  ", &[]),
                ("[terms/dashes]", "---", &[]),
                ("[terms/short words]", "ab-cd v2", &[("Shelf", Other)]),
                ("[terms/long control]", &words, &[("Gizmo", WordStarts)]),
                ("[terms/long absent]", &longer, &[]),
            ],
        );
    }

    #[test]
    fn one_edit_rows() {
        for (label, word, name, strict, want) in [
            ("[edit/missing]", "baman", "batman", false, true),
            ("[edit/extra]", "baatman", "batman", false, true),
            ("[edit/wrong]", "bxtman", "batman", false, true),
            ("[edit/swap]", "bamtan", "batman", false, true),
            ("[edit/one past the end]", "batmanx", "batman", false, true),
            ("[edit/two past the end]", "batmanxy", "batman", false, false),
            ("[edit/one char name]", "bx", "b", false, true),
            ("[edit/one char name, no]", "xy", "b", false, false),
            ("[edit/plain prefix]", "bat", "batman", false, true),
            ("[edit/strict late]", "batx", "batman", true, true),
            ("[edit/strict early]", "bxtm", "batman", true, false),
            ("[edit/loose early]", "bxtm", "batman", false, true),
            ("[edit/two edits]", "bxtmxn", "batman", false, false),
        ] {
            let w: Vec<char> = word.chars().collect();
            let s: Vec<char> = name.chars().collect();
            assert_eq!(one_edit_prefix(&w, &s, strict), want, "{label} {word} against {name}");
        }

        let helmet = Snapshot::build(all_named(&["Batman Helmet"]));
        let near: &[(&str, Tier)] = &[("Batman Helmet", Near)];
        check(
            &helmet,
            &[
                ("[typo/missing]", "batmn helmet", near),
                ("[typo/first letter]", "xatman helmet", near),
                ("[typo/one word]", "helmt", near),
                ("[typo/two in a word]", "btmn helmet", &[]),
                ("[typo/one in each]", "batmn helmt", &[]),
                ("[typo/four, first three right]", "batx", near),
                ("[typo/four, early]", "bxtm", &[]),
            ],
        );

        let three = Snapshot::build(all_named(&["Abd Boat", "Bacft Boat", "Abdft Boat", "Bcaft Boat"]));
        check(&three, &[("[typo/three letters]", "abc boat", &[("Abd Boat", Near), ("Bacft Boat", Near)])]);
    }

    #[test]
    fn near_gate() {
        let long = "q".repeat(70);
        let too_long = format!("{}z{}", "q".repeat(30), "q".repeat(34));
        let just_fits = format!("{}z{}", "q".repeat(30), "q".repeat(33));
        let seven = "Alpha Bravo Carol Delta Eagle Fabio Gamma";
        let pair = ["Batman Helmet", "Batmen Helmet"];
        let joined = ["Batman Helmet", "Batmenhelmet"];
        let rows: Vec<(&str, Vec<Entry>, &str, Vec<(&str, Tier)>)> = vec![
            (
                "[gate/exact]",
                all_named(&pair),
                "batman helmet",
                vec![("Batman Helmet", ExactName)],
            ),
            (
                "[gate/exact control]",
                all_named(&pair),
                "batmxn helmet",
                vec![("Batman Helmet", Near), ("Batmen Helmet", Near)],
            ),
            (
                "[gate/compact]",
                all_named(&joined),
                "batmanhelmet",
                vec![("Batman Helmet", CompactName)],
            ),
            (
                "[gate/compact control]",
                all_named(&joined),
                "batmxnhelmet",
                vec![("Batman Helmet", Near), ("Batmenhelmet", Near)],
            ),
            (
                "[gate/three strong]",
                all_named(&["Gizmo Box", "Gizmo Tray", "Red Gizmo", "Gizma Stand"]),
                "gizmo",
                vec![("Gizmo Box", NamePrefix), ("Gizmo Tray", NamePrefix), ("Red Gizmo", WordStarts)],
            ),
            (
                "[gate/two strong]",
                all_named(&["Gizmo Box", "Red Gizmo", "Gizma Stand"]),
                "gizmo",
                vec![("Gizmo Box", NamePrefix), ("Red Gizmo", WordStarts), ("Gizma Stand", Near)],
            ),
            (
                "[gate/weak matches]",
                vec![
                    named("Dragon Egg"),
                    named("Dragon Nest"),
                    with_file("Shelf", "dragon.stl"),
                    named("Dragn Cup"),
                ],
                "dragon",
                vec![
                    ("Dragon Egg", NamePrefix),
                    ("Dragon Nest", NamePrefix),
                    ("Dragn Cup", Near),
                    ("Shelf", Other),
                ],
            ),
            (
                "[gate/after punctuation]",
                all_named(&["Lamp (Foldable)", "Desk [Foldable]", "Box.Foldable", "Foldble Stand"]),
                "foldable",
                vec![
                    ("Box.Foldable", WordStarts),
                    ("Desk [Foldable]", WordStarts),
                    ("Lamp (Foldable)", WordStarts),
                ],
            ),
            (
                "[gate/after punctuation control]",
                all_named(&["Lamp (Foldable)", "Box.Foldable", "Foldble Stand"]),
                "foldable",
                vec![
                    ("Box.Foldable", WordStarts),
                    ("Lamp (Foldable)", WordStarts),
                    ("Foldble Stand", Near),
                ],
            ),
            (
                "[gate/literal file]",
                vec![with_file("Gizma Stand", "gizmo.stl")],
                "gizmo",
                vec![("Gizma Stand", Other)],
            ),
            (
                "[gate/literal file control]",
                all_named(&["Gizma Stand"]),
                "gizmo",
                vec![("Gizma Stand", Near)],
            ),
            ("[gate/three letters]", all_named(&["Widget"]), "wdg", vec![]),
            (
                "[gate/three letters control]",
                all_named(&["Widget"]),
                "wdget",
                vec![("Widget", Near)],
            ),
            ("[gate/six chars]", all_named(&["Abd Boxy"]), "abc box", vec![]),
            (
                "[gate/seven chars control]",
                all_named(&["Abd Boxy"]),
                "abc boxy",
                vec![("Abd Boxy", Near)],
            ),
            ("[gate/dotted word]", all_named(&["Gizmo V1.5"]), "gizmo v1.4", vec![]),
            (
                "[gate/dotted word control]",
                all_named(&["Gizmo V1.5"]),
                "gizmp v1.5",
                vec![("Gizmo V1.5", Near)],
            ),
            ("[gate/dotted alone]", all_named(&["Gizmo"]), "gizm.o", vec![]),
            (
                "[gate/dotted alone control]",
                all_named(&["Gizmo"]),
                "gizmxo",
                vec![("Gizmo", Near)],
            ),
            ("[gate/65 chars]", all_named(&[&long]), &too_long, vec![]),
            (
                "[gate/64 chars control]",
                all_named(&[&long]),
                &just_fits,
                vec![(long.as_str(), Near)],
            ),
            (
                "[gate/seven words]",
                all_named(&[seven]),
                "alpha bravo carol delta eagle fabio gammx",
                vec![],
            ),
            (
                "[gate/six words control]",
                all_named(&[seven]),
                "alpha bravo carol delta eagle gammx",
                vec![(seven, Near)],
            ),
        ];
        for (label, entries, query, want) in rows {
            check(&Snapshot::build(entries), &[(label, query, &want)]);
        }
    }

    #[test]
    fn near_reads_names_only() {
        let text = "Batman Helmet";
        let s = Snapshot::build(vec![
            Entry { folder_parts: strings(&[text]), ..entry("folder", "2026-01-01", "Shelf") },
            Entry { files: strings(&[text]), ..entry("file", "2026-01-01", "Shelf") },
            Entry { tags: strings(&[text]), ..entry("tag", "2026-01-01", "Shelf") },
            Entry { creator: text.into(), ..entry("creator", "2026-01-01", "Shelf") },
            Entry { collection: text.into(), ..entry("collection", "2026-01-01", "Shelf") },
            entry("named", "2026-01-01", text),
        ]);
        check(&s, &[("[names-only]", "batmn helmet", &[("named", Near)])]);
    }

    #[test]
    fn near_order_and_cap() {
        // Newest first. The best candidates are the oldest.
        let names = [
            "Red Gizmo",
            "Big Blue Gizmo",
            "Old Gizmo Box",
            "New Gizmo",
            "Gizmo Holder Wide",
            "Gizmo Holder",
            "Gizmo Stand",
            "Gizmo Clip",
            "Gizmo Box",
            "Gizmo Go",
            "Gizmo A",
            "Gizmo",
        ];
        let dated: Vec<(String, &str)> = names
            .iter()
            .enumerate()
            .map(|(n, name)| (format!("2026-01-{:02}", 28 - n), *name))
            .collect();
        let pick = |wanted: &[&str]| {
            Snapshot::build(
                dated
                    .iter()
                    .filter(|(_, name)| wanted.contains(name))
                    .map(|(added, name)| entry(name, added, name))
                    .collect(),
            )
        };
        check(
            &pick(&names),
            &[(
                "[near/cap]",
                "gizmp",
                &[
                    ("Gizmo", Near),
                    ("Gizmo A", Near),
                    ("Gizmo Go", Near),
                    ("Gizmo Box", Near),
                    ("Gizmo Clip", Near),
                    ("Gizmo Stand", Near),
                    ("Gizmo Holder", Near),
                    ("Gizmo Holder Wide", Near),
                ],
            )],
        );
        // A later word start loses to the first one however short its rest is;
        // equal rests keep snapshot order.
        let later = ["Red Gizmo", "Big Blue Gizmo", "Old Gizmo Box", "New Gizmo", "Gizmo Holder Wide"];
        check(
            &pick(&later),
            &[(
                "[near/later starts]",
                "gizmp",
                &[
                    ("Gizmo Holder Wide", Near),
                    ("Red Gizmo", Near),
                    ("Big Blue Gizmo", Near),
                    ("New Gizmo", Near),
                    ("Old Gizmo Box", Near),
                ],
            )],
        );
        // The rest is measured at the first start that accepts, not the shortest.
        let twice = Snapshot::build(vec![
            entry("twice", "2026-02-01", "Red Gizmo Gizmo"),
            entry("once", "2026-01-01", "Big Gizmo Cart"),
        ]);
        check(&twice, &[("[near/first start]", "gizmp", &[("once", Near), ("twice", Near)])]);

        let s = Snapshot::build(vec![
            entry("starts", "2026-01-01", "Tower Ragon"),
            entry("near", "2026-02-01", "Ragan Keep"),
            entry("substring", "2026-03-01", "Dragon Egg"),
        ]);
        check(
            &s,
            &[(
                "[near/place]",
                "ragon",
                &[("starts", WordStarts), ("near", Near), ("substring", NameSubstring)],
            )],
        );
    }
}
