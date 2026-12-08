//! Version comparison: ordering artifacts and matching a declared version window.
//!
//! Deliberately conservative. It compares plain dotted-numeric versions, with
//! semver build metadata dropped as the specification requires; anything with a
//! classifier or an embedded prefix is left unanswered rather than risk a false
//! "out of window", because the whole value of the validator is that a flag it
//! raises is real. A caller never acts on a guess about a version string it
//! could not actually read.
//!
//! Lives in the registry (the lower layer) because both the resolver's window
//! check and the registry's own artifact ordering ride on it.

use std::cmp::Ordering;

/// Compare two versions iff both are plain dotted-numeric (`1`, `1.2`,
/// `1.12.2`, an optional leading `v`), ignoring any `+build` metadata. Any
/// non-numeric segment (a `-beta` classifier, an embedded MC prefix such as
/// `1.12.2-4.1.0`, a git hash) yields `None`. Missing trailing components read
/// as 0, so `1.2` == `1.2.0`.
pub fn cmp(a: &str, b: &str) -> Option<Ordering> {
    let (pa, pb) = (parse(a)?, parse(b)?);
    let n = pa.len().max(pb.len());
    for i in 0..n {
        match pa
            .get(i)
            .copied()
            .unwrap_or(0)
            .cmp(&pb.get(i).copied().unwrap_or(0))
        {
            Ordering::Equal => continue,
            ord => return Some(ord),
        }
    }
    Some(Ordering::Equal)
}

fn parse(s: &str) -> Option<Vec<u64>> {
    let s = s.trim();
    // Semver build metadata, which the specification requires be ignored when
    // comparing. Minecraft mods use it to carry the game version they were
    // built for -- `0.6.13+mc1.21.1` -- and both the declared version and the
    // range a dependant writes carry it, so refusing to read it left the
    // commonest real comparison unanswered. A pack shipped Sodium 0.6.13 under
    // a dependant demanding `[0.8.12+mc1.21.1,)` and the mirror said nothing,
    // because neither side parsed; the loader refused to start the game.
    let s = s.split('+').next().unwrap_or(s);
    let s = s.strip_prefix(['v', 'V']).unwrap_or(s);
    if s.is_empty() {
        return None;
    }
    s.split('.').map(|seg| seg.parse::<u64>().ok()).collect()
}

enum Op {
    Ge,
    Gt,
    Le,
    Lt,
    Eq,
    /// `~x` / `^x` -- treated as a lower bound only. Their upper bound is
    /// skipped so a newer-but-fine version is never falsely flagged.
    Lower,
}

/// `Some(true/false)` when both the version and the window are comparable;
/// `None` when the constraint is absent (`*`, empty) or either side is not
/// plainly comparable. Supports a single Maven interval, the comparator forms
/// (`>=x`, `>x`, `<=x`, `<x`, `=x`), a bare version (Maven's soft `>=`), and
/// `~x`/`^x` as a lower bound.
pub fn in_range(version: &str, range: &str) -> Option<bool> {
    let r = range.trim();
    if r.is_empty() || r == "*" || r.eq_ignore_ascii_case("any") {
        return None;
    }
    if r.starts_with('[') || r.starts_with('(') {
        return interval(version, r);
    }
    let (op, bound) = split_op(r);
    let ord = cmp(version, bound.trim())?;
    Some(match op {
        Op::Ge | Op::Lower => ord != Ordering::Less,
        Op::Gt => ord == Ordering::Greater,
        Op::Le => ord != Ordering::Greater,
        Op::Lt => ord == Ordering::Less,
        Op::Eq => ord == Ordering::Equal,
    })
}

fn split_op(r: &str) -> (Op, &str) {
    for (p, op) in [(">=", Op::Ge), ("<=", Op::Le), ("==", Op::Eq)] {
        if let Some(rest) = r.strip_prefix(p) {
            return (op, rest);
        }
    }
    for (c, op) in [
        ('>', Op::Gt),
        ('<', Op::Lt),
        ('=', Op::Eq),
        ('~', Op::Lower),
        ('^', Op::Lower),
    ] {
        if let Some(rest) = r.strip_prefix(c) {
            return (op, rest);
        }
    }
    (Op::Ge, r) // bare -> Maven's soft lower bound
}

fn interval(version: &str, r: &str) -> Option<bool> {
    let lower_inc = r.starts_with('[');
    let upper_inc = r.ends_with(']');
    if !(r.ends_with(']') || r.ends_with(')')) {
        return None;
    }
    let inner = &r[1..r.len() - 1];
    let mut parts = inner.splitn(2, ',');
    let lo = parts.next()?.trim();
    let Some(hi) = parts.next() else {
        // a bracketed single value "[x]" pins exactly x
        return Some(cmp(version, lo)? == Ordering::Equal);
    };
    let hi = hi.trim();
    if !lo.is_empty() {
        let ok = match cmp(version, lo)? {
            Ordering::Less => false,
            Ordering::Equal => lower_inc,
            Ordering::Greater => true,
        };
        if !ok {
            return Some(false);
        }
    }
    if !hi.is_empty() {
        let ok = match cmp(version, hi)? {
            Ordering::Greater => false,
            Ordering::Equal => upper_inc,
            Ordering::Less => true,
        };
        if !ok {
            return Some(false);
        }
    }
    Some(true)
}

// ── the loader's own rule ──
//
// Forge and NeoForge hold a dependency to its `versionRange` with Maven's
// version ordering, against the version the installed mod declares in its own
// manifest. Where both strings are that loader's, applying that ordering is not
// a guess about what a version means: it is the comparison the loader makes.
// `1.21.1-1.5.1` against `[1.21.1-1.5.2,)` is the commonest shape there, and the
// plain reading above cannot answer it.
//
// One corner is left unanswered on purpose. Maven releases disagree on a
// segment that runs letters straight into digits (`1.0rc1`), so a version with
// such a segment is not compared at all.

/// One parsed component, after Maven's `ComparableVersion`.
#[derive(Debug, Clone)]
enum Item {
    Int(u64),
    Str(String),
    List(Vec<Item>),
}

/// Qualifiers Maven orders by name; anything else sorts after `sp`, by text.
const QUALIFIERS: [&str; 7] = ["alpha", "beta", "milestone", "rc", "snapshot", "", "sp"];

/// The position a release (no qualifier) takes in [`QUALIFIERS`].
const RELEASE: usize = 5;

fn qualifier_key(q: &str) -> String {
    let q = match q {
        "ga" | "final" | "release" => "",
        "cr" => "rc",
        other => other,
    };
    match QUALIFIERS.iter().position(|x| *x == q) {
        Some(i) => i.to_string(),
        None => format!("{}-{q}", QUALIFIERS.len()),
    }
}

impl Item {
    fn is_null(&self) -> bool {
        match self {
            Item::Int(n) => *n == 0,
            Item::Str(s) => qualifier_key(s) == RELEASE.to_string(),
            Item::List(l) => l.is_empty(),
        }
    }

    /// Against an absent component, as Maven pads the shorter side.
    fn cmp_null(&self) -> Ordering {
        match self {
            Item::Int(n) => n.cmp(&0),
            Item::Str(s) => qualifier_key(s).cmp(&RELEASE.to_string()),
            Item::List(l) => l.first().map_or(Ordering::Equal, Item::cmp_null),
        }
    }

    fn cmp_item(&self, other: &Item) -> Ordering {
        match (self, other) {
            (Item::Int(a), Item::Int(b)) => a.cmp(b),
            (Item::Int(_), _) => Ordering::Greater,
            (Item::Str(_), Item::Int(_)) => Ordering::Less,
            (Item::Str(a), Item::Str(b)) => qualifier_key(a).cmp(&qualifier_key(b)),
            (Item::Str(_), Item::List(_)) => Ordering::Less,
            (Item::List(_), Item::Int(_)) => Ordering::Less,
            (Item::List(_), Item::Str(_)) => Ordering::Greater,
            (Item::List(a), Item::List(b)) => cmp_lists(a, b),
        }
    }
}

fn cmp_lists(a: &[Item], b: &[Item]) -> Ordering {
    for i in 0..a.len().max(b.len()) {
        let ord = match (a.get(i), b.get(i)) {
            (Some(x), Some(y)) => x.cmp_item(y),
            (Some(x), None) => x.cmp_null(),
            (None, Some(y)) => y.cmp_null().reverse(),
            (None, None) => Ordering::Equal,
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

/// Drop trailing components that mean nothing (`1.0.0` is `1`), as Maven does
/// before comparing.
fn normalize(list: &mut Vec<Item>) {
    while let Some(last) = list.last() {
        match last {
            Item::List(_) => break,
            item if item.is_null() => {
                list.pop();
            }
            _ => break,
        }
    }
}

fn maven_parse(version: &str) -> Option<Vec<Item>> {
    // Build metadata goes first, as in the plain reading above. Mods carry the
    // game version there (`0.8.13+mc1.21.1`) on both sides of a comparison, and
    // left in, its letters running into digits would leave every such pair
    // unanswered.
    let v = version.trim().to_ascii_lowercase();
    let v = v.split('+').next().unwrap_or(&v).to_string();
    if v.is_empty() {
        return None;
    }
    // the corner Maven releases disagree on: letters running into digits
    let bytes = v.as_bytes();
    if bytes
        .windows(2)
        .any(|w| w[0].is_ascii_alphabetic() && w[1].is_ascii_digit())
    {
        return None;
    }
    let token = |s: &str, digit: bool| -> Item {
        if digit {
            match s.parse::<u64>() {
                Ok(n) => Item::Int(n),
                Err(_) => Item::Str(s.to_string()),
            }
        } else {
            Item::Str(s.to_string())
        }
    };
    // A stack of open lists: `-` opens a sublist, and so does a switch from
    // digits to letters, each nested in the one before.
    let mut stack: Vec<Vec<Item>> = vec![Vec::new()];
    let mut start = 0usize;
    let mut digit = false;
    let chars: Vec<char> = v.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        let seg = || chars[start..i].iter().collect::<String>();
        if c == '.' {
            let item = if i == start {
                Item::Int(0)
            } else {
                token(&seg(), digit)
            };
            stack.last_mut()?.push(item);
            start = i + 1;
        } else if c == '-' {
            let item = if i == start {
                Item::Int(0)
            } else {
                token(&seg(), digit)
            };
            stack.last_mut()?.push(item);
            start = i + 1;
            stack.push(Vec::new());
        } else if c.is_ascii_digit() {
            digit = true;
        } else {
            if digit && i > start {
                stack.last_mut()?.push(token(&seg(), true));
                start = i;
                stack.push(Vec::new());
            }
            digit = false;
        }
    }
    if chars.len() > start {
        let seg: String = chars[start..].iter().collect();
        stack.last_mut()?.push(token(&seg, digit));
    }
    // close the nested lists from the inside out, each normalized on the way
    while stack.len() > 1 {
        let mut inner = stack.pop()?;
        normalize(&mut inner);
        stack.last_mut()?.push(Item::List(inner));
    }
    let mut root = stack.pop()?;
    normalize(&mut root);
    Some(root)
}

/// Compare two versions the way Maven, and so Forge and NeoForge, order them.
/// `None` only for the segment shape Maven releases disagree on.
pub fn maven_cmp(a: &str, b: &str) -> Option<Ordering> {
    Some(cmp_lists(&maven_parse(a)?, &maven_parse(b)?))
}

/// Whether `version` falls inside a Maven `versionRange`, as Forge and NeoForge
/// test it: one or more intervals separated by commas, any of which may hold
/// it. A bare version is only a recommendation and holds everything. `None`
/// when a bound or the version cannot be ordered.
pub fn maven_in_range(version: &str, range: &str) -> Option<bool> {
    let r = range.trim();
    if r.is_empty() || r == "*" {
        return None;
    }
    if !(r.starts_with('[') || r.starts_with('(')) {
        return Some(true);
    }
    let mut rest = r;
    let mut any = false;
    while !rest.is_empty() {
        let close = rest.find([']', ')'])?;
        let interval_text = &rest[..=close];
        if maven_interval(version, interval_text)? {
            any = true;
        }
        rest = rest[close + 1..].trim_start_matches([',', ' ']);
    }
    Some(any)
}

fn maven_interval(version: &str, r: &str) -> Option<bool> {
    let lower_inc = r.starts_with('[');
    let upper_inc = r.ends_with(']');
    let inner = r.get(1..r.len().checked_sub(1)?)?;
    let mut parts = inner.splitn(2, ',');
    let lo = parts.next()?.trim();
    let Some(hi) = parts.next() else {
        return Some(maven_cmp(version, lo)? == Ordering::Equal);
    };
    let hi = hi.trim();
    if !lo.is_empty() {
        let ok = match maven_cmp(version, lo)? {
            Ordering::Less => false,
            Ordering::Equal => lower_inc,
            Ordering::Greater => true,
        };
        if !ok {
            return Some(false);
        }
    }
    if !hi.is_empty() {
        let ok = match maven_cmp(version, hi)? {
            Ordering::Greater => false,
            Ordering::Equal => upper_inc,
            Ordering::Less => true,
        };
        if !ok {
            return Some(false);
        }
    }
    Some(true)
}

#[cfg(test)]
mod tests {
    use super::{cmp, in_range, maven_cmp, maven_in_range};
    use std::cmp::Ordering;

    // What reached a player: Simple Voice Chat holds Sound Physics Remastered
    // to `[1.21.1-1.5.2,)`, the pack shipped `1.21.1-1.5.1`, and NeoForge
    // stopped the game while loading.
    #[test]
    fn the_shape_mods_version_themselves_in_is_ordered() {
        assert_eq!(
            maven_in_range("1.21.1-1.5.1", "[1.21.1-1.5.2,)"),
            Some(false)
        );
        assert_eq!(
            maven_in_range("1.21.1-1.5.2", "[1.21.1-1.5.2,)"),
            Some(true)
        );
        assert_eq!(
            maven_in_range("1.21.1-1.5.10", "[1.21.1-1.5.2,)"),
            Some(true)
        );
        assert_eq!(
            maven_in_range("1.21.1-2.6.27", "[1.21-2.4.11,)"),
            Some(true)
        );
    }

    // Maven's own ordering, the cases its documentation lists.
    #[test]
    fn maven_orders_qualifiers_and_padding_as_maven_does() {
        let lt = |a: &str, b: &str| assert_eq!(maven_cmp(a, b), Some(Ordering::Less), "{a} < {b}");
        let eq = |a: &str, b: &str| assert_eq!(maven_cmp(a, b), Some(Ordering::Equal), "{a} = {b}");
        eq("1", "1.0.0");
        eq("1.0", "1-0");
        eq("1.0-final", "1.0");
        eq("1.0-ga", "1");
        lt("1.0-alpha", "1.0-beta");
        lt("1.0-beta", "1.0-milestone");
        lt("1.0-milestone", "1.0-rc");
        lt("1.0-rc", "1.0-snapshot");
        lt("1.0-snapshot", "1.0");
        lt("1.0", "1.0-sp");
        lt("1.0-sp", "1.0-whatever");
        lt("1.0", "1.0.1");
        lt("1.9", "1.10");
        lt("0.8.12+mc1.21.1", "0.8.13+mc1.21.1");
        eq("1.0-RC", "1.0-cr");
    }

    #[test]
    fn maven_ranges_take_every_form_a_manifest_writes() {
        assert_eq!(maven_in_range("2.0", "[1.0,2.0)"), Some(false));
        assert_eq!(maven_in_range("2.0", "[1.0,2.0]"), Some(true));
        assert_eq!(maven_in_range("1.5", "(,2.0]"), Some(true));
        assert_eq!(maven_in_range("1.0", "[1.0]"), Some(true));
        assert_eq!(maven_in_range("1.1", "[1.0]"), Some(false));
        // a union holds what either side holds
        assert_eq!(maven_in_range("3.1", "[1.0,2.0),[3.0,)"), Some(true));
        assert_eq!(maven_in_range("2.5", "[1.0,2.0),[3.0,)"), Some(false));
        // a bare version is a recommendation, not a bound
        assert_eq!(maven_in_range("0.1", "1.0"), Some(true));
    }

    // Letters running into digits are ordered differently by different Maven
    // releases, so the answer would be a guess about which one the loader has.
    #[test]
    fn the_corner_maven_releases_disagree_on_is_left_unanswered() {
        assert_eq!(maven_cmp("1.0rc1", "1.0"), None);
        assert_eq!(maven_in_range("1.0", "[1.0rc1,)"), None);
    }

    #[test]
    fn maven_intervals() {
        assert_eq!(in_range("1.2.0", "[1.0,)"), Some(true));
        assert_eq!(in_range("0.9", "[1.0,)"), Some(false));
        assert_eq!(in_range("2.0", "[1.0,2.0)"), Some(false)); // upper exclusive
        assert_eq!(in_range("2.0", "[1.0,2.0]"), Some(true)); // upper inclusive
        assert_eq!(in_range("1.5", "(,2.0]"), Some(true)); // open lower
        assert_eq!(in_range("1.0", "[1.0]"), Some(true)); // pinned
        assert_eq!(in_range("1.1", "[1.0]"), Some(false));
    }

    #[test]
    fn comparators_and_bare() {
        assert_eq!(in_range("1.2.0", ">=1.0.0"), Some(true));
        assert_eq!(in_range("1.0.0", ">1.0.0"), Some(false));
        assert_eq!(in_range("1.0.0", "<=1.0.0"), Some(true));
        assert_eq!(in_range("1.0.1", "<1.0.0"), Some(false));
        assert_eq!(in_range("1.0.0", "=1.0.0"), Some(true));
        assert_eq!(in_range("1.4", "1.2"), Some(true)); // bare == soft >=
        assert_eq!(in_range("1.1", "1.2"), Some(false));
    }

    #[test]
    fn tilde_caret_are_lower_bound_only() {
        // a newer version under ~/^ is never flagged (upper bound skipped)
        assert_eq!(in_range("9.9.9", "~1.2.0"), Some(true));
        assert_eq!(in_range("9.9.9", "^1.2.0"), Some(true));
        assert_eq!(in_range("1.1.0", "^1.2.0"), Some(false));
    }

    #[test]
    fn incomparable_is_unchecked() {
        // classifier / embedded-prefix / wildcard -> None, never a false flag
        assert_eq!(in_range("1.12.2-4.1.0", "[4.0,)"), None);
        assert_eq!(in_range("4.1.0-beta", "[4.0,)"), None);
        assert_eq!(in_range("1.0", "[abc,)"), None);
        assert_eq!(in_range("1.0", "*"), None);
        assert_eq!(in_range("1.0", ""), None);
        assert_eq!(in_range("rv6", ">=1.0"), None);
    }

    #[test]
    fn shorter_version_pads_with_zero() {
        assert_eq!(in_range("1.2", "[1.2.0,)"), Some(true));
        assert_eq!(in_range("1.2.0", "[1.2,)"), Some(true));
    }

    // The case that reached a player: a pack shipped Sodium 0.6.13 while a
    // dependant demanded [0.8.12,), and neither string parsed, so the mirror
    // reported nothing and the loader refused to start. Both sides carry the
    // game version as semver build metadata, which the specification says to
    // ignore when comparing.
    #[test]
    fn build_metadata_is_ignored_the_way_semver_says() {
        assert_eq!(in_range("0.6.13+mc1.21.1", "[0.8.12,)"), Some(false));
        assert_eq!(
            in_range("0.6.13+mc1.21.1", "[0.8.12+mc1.21.1,)"),
            Some(false)
        );
        assert_eq!(
            in_range("0.8.12+mc1.21.1", "[0.8.12+mc1.21.1,)"),
            Some(true)
        );
        assert_eq!(
            cmp("0.6.13+mc1.21.1", "0.6.13"),
            Some(std::cmp::Ordering::Equal)
        );
    }

    // A Modrinth file label is not a declared version, and reading one would be
    // the guess this module exists to refuse. It stays unanswered.
    #[test]
    fn a_file_label_is_still_not_a_version() {
        assert_eq!(in_range("mc1.21.1-0.6.13-neoforge", "[0.8.12,)"), None);
        assert_eq!(cmp("mc1.21.1-0.6.13-neoforge", "0.8.12"), None);
    }
}
