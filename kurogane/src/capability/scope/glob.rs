//! Deny globs matched against root-relative path keys.
//!
//! Matching uses literal separators and leading-dot components with `**`
//! matching zero or more components including hidden ones. Thus `*`, `?` and
//! `[...]` cannot cross a component boundary and never match a leading `.`
//! unless the pattern component starts with a literal `.` (`\.env` is one).
//! `**/.git` can exclude `.git` from a recursive allow.
//!
//! `?` and `[...]` consume one whole character including one whose fold
//! spans several (`ß` folds to `ss` on macOS and Linux). Names are decoded
//! strictly. A byte that does not start a valid character is one unit of its
//! own. `?`, `*` and negated classes match it and no literal does.
//!
//! Case follows the platform. Literals are compared through the same fold as
//! [`NameKey`] values (case-insensitive on Windows, macOS and Linux); class
//! ranges keep the characters the pattern names and match a folded name
//! character through every character that folds to it. Patterns are relative
//! to each allow root, use `/` as the separator on every platform and use `\`
//! to escape the next character. A pattern matching a directory denies its
//! entire subtree ([`Glob::covers`]).
//!
//! Globs only ever deny. Wherever matching cannot be exact it errs toward
//! matching more. Matching is a state-set simulation linear in the path and
//! pattern lengths. A hostile path cannot make it backtrack.
//!
//! These matching rules preserve the behavior required to avoid the
//! traversal issue addressed by CVE-2022-46171.

use std::cell::OnceCell;
use std::ffi::OsStr;

use crate::capability::fold::{is_starter, Inverse, Rules, MAX_FOLD_STARTERS};
use crate::capability::path::{fold, NameKey};

/// Most parts (components and `**`) a pattern may have. A `u64` holds one
/// bit per part plus the accepting position.
const MAX_PARTS: usize = 63;
/// Most tokens one pattern component may have. The cap bounds matching cost.
const MAX_TOKENS: usize = 1024;

/// Base of the units standing for bytes that do not start a valid (WTF-8)
/// character. Units of a decoded name are code points or `INVALID + byte`
/// for such a byte.
const INVALID: u32 = 0x11_0000;
const DOT: u32 = '.' as u32;

/// A parsed deny glob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Glob {
    parts: Vec<GlobPart>,
    /// Rules that folded the names it matches.
    rules: Rules,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GlobPart {
    /// Zero or more components (`**`).
    AnyDepth,
    Component(ComponentGlob),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ComponentGlob {
    tokens: Vec<Token>,
    /// Whether the pattern component starts with a literal `.`.
    literal_dot: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    /// One folded unit.
    Lit(u32),
    /// Any run of units within one component (`*`).
    Any,
    /// Exactly one unit (`?`).
    One,
    /// Exactly one unit of a class (`[...]` or `[!...]`).
    Class(Class),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Class {
    negated: bool,
    /// Inclusive unfolded ranges of the characters the pattern names.
    ranges: Vec<(char, char)>,
}

/// What a glob still requires after part of a path. `Covered` requires
/// nothing; the path or an ancestor matched and everything beneath is denied.
/// `Live` holds the pattern positions still live. `Live(0)` means nothing
/// beneath can ever match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Residual {
    Covered,
    Live(u64),
}

impl Glob {
    pub(crate) fn parse(pattern: &str) -> Result<Glob, &'static str> {
        Glob::parse_under(Rules::NATIVE, pattern)
    }

    /// Parses `pattern` to match keys folded as `rules` fold them. Tests pass
    /// another platform's rules; they run every platform's rules on every
    /// host.
    pub(crate) fn parse_under(rules: Rules, pattern: &str) -> Result<Glob, &'static str> {
        if pattern.starts_with('/') {
            return Err("patterns are relative to the scope's allow roots");
        }
        let mut parts = Vec::new();
        for component in pattern.split('/').filter(|c| !c.is_empty()) {
            if component == "." || component == ".." {
                return Err("pattern components may not be '.' or '..'");
            }
            if component == "**" {
                // `**/**` means what `**` means
                if parts.last() != Some(&GlobPart::AnyDepth) {
                    parts.push(GlobPart::AnyDepth);
                }
            } else {
                parts.push(GlobPart::Component(parse_component(rules, component)?));
            }
        }
        if parts.is_empty() {
            return Err("pattern is empty");
        }
        if parts.len() > MAX_PARTS {
            return Err("pattern has too many components");
        }
        Ok(Glob { parts, rules })
    }

    /// Returns whether matching reads the inverted fold. It does when the
    /// pattern has a `?` or a class.
    pub(crate) fn unfolds(&self) -> bool {
        self.parts.iter().any(|part| {
            matches!(part, GlobPart::Component(c)
                if c.tokens.iter().any(|t| matches!(t, Token::One | Token::Class(_))))
        })
    }

    /// Returns whether the pattern matches `rel` or one of its ancestors.
    pub(crate) fn covers(&self, rel: &[NameKey]) -> bool {
        self.residual(rel) == Residual::Covered
    }

    /// Returns what the pattern still requires beneath `rel`.
    pub(crate) fn residual(&self, rel: &[NameKey]) -> Residual {
        let mut live = self.close(1);
        for key in rel {
            if live & self.accept() != 0 {
                return Residual::Covered;
            }
            if live == 0 {
                return Residual::Live(0);
            }
            live = self.step(live, key);
        }
        if live & self.accept() != 0 {
            Residual::Covered
        } else {
            Residual::Live(live)
        }
    }

    /// Returns the bit of the accepting position (after the last part).
    fn accept(&self) -> u64 {
        1 << self.parts.len()
    }

    /// Adds the positions reachable without consuming a component. They lie
    /// past each `**`; a `**` may match zero components.
    fn close(&self, mut live: u64) -> u64 {
        for (i, part) in self.parts.iter().enumerate() {
            if live & (1 << i) != 0 && *part == GlobPart::AnyDepth {
                live |= 1 << (i + 1);
            }
        }
        live
    }

    /// Consumes one component.
    fn step(&self, live: u64, key: &NameKey) -> u64 {
        let units = decode(key.as_bytes());
        let mut next = 0;
        for (i, part) in self.parts.iter().enumerate() {
            if live & (1 << i) == 0 {
                continue;
            }
            match part {
                GlobPart::AnyDepth => next |= 1 << i,
                GlobPart::Component(c) if c.matches(&units, self.rules) => next |= 1 << (i + 1),
                GlobPart::Component(_) => {}
            }
        }
        self.close(next)
    }
}

impl ComponentGlob {
    /// Returns whether `name` matches this component by simulating the token
    /// automaton. `live[i]` means "token `i` is next" and `live[len]` means
    /// the whole component matched.
    fn matches(&self, name: &[u32], rules: Rules) -> bool {
        if name.first() == Some(&DOT) && !self.literal_dot {
            return false;
        }
        let len = self.tokens.len();
        let mut live = vec![false; len + 1];
        let mut next = vec![false; len + 1];
        // Pairs of the last unit a `?` or class consumes and the position it
        // reaches past a character whose fold spans several base characters
        let mut ahead: Vec<(usize, usize)> = Vec::new();
        let inverse = Unfolder::new(rules);
        live[0] = true;
        self.close(&mut live);
        for (at, &unit) in name.iter().enumerate() {
            next.fill(false);
            for (i, token) in self.tokens.iter().enumerate() {
                if !live[i] {
                    continue;
                }
                match token {
                    Token::Any => next[i] = true,
                    Token::One => next[i + 1] = true,
                    Token::Lit(lit) if *lit == unit => next[i + 1] = true,
                    Token::Class(class) if class.matches(unit, &inverse) => next[i + 1] = true,
                    Token::Lit(_) | Token::Class(_) => {}
                }
                if matches!(token, Token::One | Token::Class(_)) {
                    reach_spanning(&inverse, token, name, at, i + 1, &mut ahead);
                }
            }
            // A combining mark belongs to the character before it. After `?`
            // or a class the mark may be absorbed too; a decomposed `é`
            // (`e` + U+0301) is one character there. This only ever adds
            // matches
            if is_mark(unit) {
                for (i, token) in self.tokens.iter().enumerate() {
                    if live[i + 1] && matches!(token, Token::One | Token::Class(_)) {
                        next[i + 1] = true;
                    }
                }
            }
            ahead.retain(|&(last, position)| {
                if last == at {
                    next[position] = true;
                }
                last != at
            });
            self.close(&mut next);
            if !next.contains(&true) && ahead.is_empty() {
                return false;
            }
            std::mem::swap(&mut live, &mut next);
        }
        live[len]
    }

    /// Adds the positions past each `*`; a `*` may match nothing.
    fn close(&self, live: &mut [bool]) {
        for (i, token) in self.tokens.iter().enumerate() {
            if live[i] && *token == Token::Any {
                live[i + 1] = true;
            }
        }
    }
}

/// Inverted fold of a glob's rules for one name's match. It is looked up
/// once per name on the first lookup that needs it. A pattern without `?` or
/// a class never builds it.
struct Unfolder {
    rules: Rules,
    inverse: OnceCell<&'static Inverse>,
}

impl Unfolder {
    fn new(rules: Rules) -> Self {
        Unfolder {
            rules,
            inverse: OnceCell::new(),
        }
    }

    fn get(&self) -> &'static Inverse {
        self.inverse.get_or_init(|| self.rules.inverse())
    }
}

/// Queues where the `?` or class `token` live at unit `at` lands by
/// consuming one character whose fold spans several base characters (macOS
/// and Linux fold `ß` to `ss` and a Hangul syllable to its jamo). It lands
/// past each run of two or three base characters from `at` (the combining
/// marks between them skipped) that is the fold of a character `token`
/// admits.
fn reach_spanning(
    inverse: &Unfolder,
    token: &Token,
    name: &[u32],
    at: usize,
    position: usize,
    ahead: &mut Vec<(usize, usize)>,
) {
    let mut starters = ['\0'; MAX_FOLD_STARTERS];
    let mut count = 0;
    for (last, &unit) in name.iter().enumerate().skip(at) {
        // An invalid byte is no character's fold
        let Some(c) = char::from_u32(unit) else {
            return;
        };
        if !is_starter(c) {
            if count == 0 {
                // A fold starts with a base character
                return;
            }
            continue;
        }
        starters[count] = c;
        count += 1;
        if count > 1 && token.admits_any(inverse.get().unfold_starters(&starters[..count])) {
            ahead.push((last, position));
        }
        if count == MAX_FOLD_STARTERS {
            return;
        }
    }
}

impl Token {
    /// Returns whether this `?` or class admits one of `chars`.
    fn admits_any(&self, chars: &[char]) -> bool {
        match self {
            Token::One => !chars.is_empty(),
            Token::Class(class) => chars.iter().any(|&c| class.admits(c)),
            Token::Lit(_) | Token::Any => false,
        }
    }
}

impl Class {
    /// Returns whether the folded unit `unit` may stand for a character this
    /// class admits. It over-matches where folding is ambiguous; some character
    /// that folds to `unit` is enough.
    fn matches(&self, unit: u32, inverse: &Unfolder) -> bool {
        let Some(folded) = char::from_u32(unit) else {
            // An invalid byte is no character the pattern can name
            return self.negated;
        };
        inverse.get().unfold(folded).any(|c| self.admits(c))
    }

    fn admits(&self, c: char) -> bool {
        self.contains(c) != self.negated
    }

    fn contains(&self, c: char) -> bool {
        self.ranges.iter().any(|&(lo, hi)| lo <= c && c <= hi)
    }
}

fn parse_component(rules: Rules, component: &str) -> Result<ComponentGlob, &'static str> {
    let mut tokens = Vec::new();
    let mut chars = component.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                let next = chars.next().ok_or("dangling '\\' at end of a component")?;
                push_literal(rules, &mut tokens, next);
            }
            '*' => {
                if tokens.last() != Some(&Token::Any) {
                    tokens.push(Token::Any);
                }
            }
            '?' => tokens.push(Token::One),
            '[' => tokens.push(Token::Class(parse_class(&mut chars)?)),
            other => push_literal(rules, &mut tokens, other),
        }
    }
    if tokens.len() > MAX_TOKENS {
        return Err("pattern component is too long");
    }
    if let Some(Token::Class(class)) = tokens.first()
        && !class.negated
        && class.contains('.')
    {
        return Err("a leading '[...]' never matches a leading '.'; write a literal '.'");
    }
    Ok(ComponentGlob {
        literal_dot: tokens.first() == Some(&Token::Lit(DOT)),
        tokens,
    })
}

/// Parses a class after its `[`.
fn parse_class(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> Result<Class, &'static str> {
    const UNTERMINATED: &str = "unterminated character class";
    let negated = chars.next_if_eq(&'!').is_some();
    let mut ranges = Vec::new();
    loop {
        let c = chars.next().ok_or(UNTERMINATED)?;
        if c == ']' && !ranges.is_empty() {
            return Ok(Class { negated, ranges });
        }
        let lo = if c == '\\' {
            chars.next().ok_or(UNTERMINATED)?
        } else {
            c
        };
        let mut ahead = chars.clone();
        if ahead.next() == Some('-')
            && let Some(hi) = ahead.next().filter(|&hi| hi != ']')
        {
            chars.next();
            chars.next();
            let hi = if hi == '\\' {
                chars.next().ok_or(UNTERMINATED)?
            } else {
                hi
            };
            ranges.push((lo.min(hi), lo.max(hi)));
        } else {
            ranges.push((lo, lo));
        }
    }
}

/// Returns whether `unit` is a combining mark (a nonzero canonical combining
/// class).
fn is_mark(unit: u32) -> bool {
    char::from_u32(unit)
        .is_some_and(|c| unicode_normalization::char::canonical_combining_class(c) != 0)
}

/// Pushes the literal `c` onto `tokens` as the units of its fold.
fn push_literal(rules: Rules, tokens: &mut Vec<Token>, c: char) {
    let mut buf = [0; 4];
    let folded = fold(rules, OsStr::new(c.encode_utf8(&mut buf)));
    tokens.extend(decode(&folded).into_iter().map(Token::Lit));
}

/// Decodes a key into units. Units are the code points of a strict (WTF-8)
/// decoding. Every byte that does not start a valid character is a unit of
/// its own.
fn decode(bytes: &[u8]) -> Vec<u32> {
    let continuation = |b: Option<&u8>| {
        b.filter(|&&b| b & 0xC0 == 0x80)
            .map(|&b| u32::from(b & 0x3F))
    };
    let mut units = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b0 = bytes[i];
        let (unit, len) = match b0 {
            0x00..=0x7F => (u32::from(b0), 1),
            0xC2..=0xDF => match continuation(bytes.get(i + 1)) {
                Some(c1) => ((u32::from(b0 & 0x1F) << 6) | c1, 2),
                None => (INVALID + u32::from(b0), 1),
            },
            0xE0..=0xEF => match (
                continuation(bytes.get(i + 1)),
                continuation(bytes.get(i + 2)),
            ) {
                (Some(c1), Some(c2)) => {
                    let cp = (u32::from(b0 & 0x0F) << 12) | (c1 << 6) | c2;
                    // Overlong forms are invalid; surrogates (WTF-8) are kept
                    if cp >= 0x800 {
                        (cp, 3)
                    } else {
                        (INVALID + u32::from(b0), 1)
                    }
                }
                _ => (INVALID + u32::from(b0), 1),
            },
            0xF0..=0xF4 => match (
                continuation(bytes.get(i + 1)),
                continuation(bytes.get(i + 2)),
                continuation(bytes.get(i + 3)),
            ) {
                (Some(c1), Some(c2), Some(c3)) => {
                    let cp = (u32::from(b0 & 0x07) << 18) | (c1 << 12) | (c2 << 6) | c3;
                    if (0x1_0000..=0x10_FFFF).contains(&cp) {
                        (cp, 4)
                    } else {
                        (INVALID + u32::from(b0), 1)
                    }
                }
                _ => (INVALID + u32::from(b0), 1),
            },
            _ => (INVALID + u32::from(b0), 1),
        };
        units.push(unit);
        i += len;
    }
    units
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVERY_PLATFORM: [Rules; 3] = [Rules::Uppercase, Rules::Normalized, Rules::Exact];

    fn keys_under(rules: Rules, path: &str) -> Vec<NameKey> {
        path.split('/')
            .filter(|c| !c.is_empty())
            .map(|c| NameKey::under(rules, OsStr::new(c)))
            .collect()
    }

    fn keys(path: &str) -> Vec<NameKey> {
        keys_under(Rules::NATIVE, path)
    }

    fn covers_under(rules: Rules, pattern: &str, path: &str) -> bool {
        Glob::parse_under(rules, pattern)
            .expect("valid pattern")
            .covers(&keys_under(rules, path))
    }

    fn covers(pattern: &str, path: &str) -> bool {
        covers_under(Rules::NATIVE, pattern, path)
    }

    #[test]
    fn literal_components_respect_boundaries() {
        assert!(covers("notes/secret", "notes/secret"));
        assert!(!covers("notes/secret", "notes/secrets"));
        assert!(!covers("notes/secret", "notes"));
    }

    #[test]
    fn a_matched_directory_denies_its_subtree() {
        assert!(covers("secret*", "secret-dir/inner/file.txt"));
        assert!(covers("**/.git", "a/.git/objects/pack"));
        assert!(!covers("**/.git", "a/git/objects"));
    }

    #[test]
    fn star_does_not_cross_separators() {
        assert!(covers("*.key", "secret.key"));
        assert!(!covers("*.key", "sub/secret.key"));
        assert!(covers("**/*.key", "sub/deeper/secret.key"));
    }

    #[test]
    fn wildcards_never_match_a_leading_dot() {
        assert!(!covers("*.key", ".key"));
        assert!(!covers("?oobar", ".oobar"));
        assert!(!covers("[!a]oobar", ".oobar"));
        assert!(!covers("*", ".hidden"));
        assert!(covers(".*", ".key"));
        assert!(covers(".o*", ".oobar"));
    }

    #[test]
    fn escaped_leading_dot_matches() {
        assert!(covers(r"\.env", ".env"));
        assert!(covers(r"**/\.secrets", "a/b/.secrets/token"));
        assert!(!covers(r"\.env", "env"));
    }

    #[test]
    fn a_leading_class_naming_a_dot_is_rejected() {
        for bad in ["[.]env", "**/[.a]git", "[+-/]x"] {
            assert!(Glob::parse(bad).is_err(), "{bad:?}");
        }
        assert!(
            Glob::parse("x[.]env").is_ok(),
            "a class after the first token is fine"
        );
    }

    #[test]
    fn double_star_matches_any_depth() {
        assert!(covers("**", ""));
        assert!(covers("a/**/z", "a/z"));
        assert!(covers("a/**/z", "a/b/c/z"));
        assert!(covers("a/**", "a"));
        assert!(covers("**/**/z", "z"));
        assert!(!covers("*/x", "a/b/x"));
    }

    #[test]
    fn question_mark_and_classes() {
        assert!(covers("?.txt", "b.txt"));
        assert!(!covers("?.txt", "bb.txt"));
        assert!(covers("[ab].txt", "a.txt"));
        assert!(!covers("[ab].txt", "c.txt"));
        assert!(covers("[!ab].txt", "c.txt"));
        assert!(covers("[a-c].txt", "b.txt"));
        assert!(covers("[]].txt", "].txt"));
        assert!(covers(r"[\]x].txt", "].txt"));
    }

    #[test]
    fn classes_match_whole_characters() {
        assert!(covers("secret?.txt", "secretФ.txt"));
        assert!(!covers("secret?.txt", "secretAB.txt"));
        assert!(covers("secret[!a].txt", "secretФ.txt"));
        assert!(covers("note[äö].md", "noteä.md"));
        assert!(!covers("note[äö].md", "noteü.md"));
        assert!(covers("[а-я]*", "файл"), "a range of Cyrillic characters");
    }

    #[test]
    fn escaped_metacharacters_are_literal() {
        assert!(covers(r"a\*b", "a*b"));
        assert!(!covers(r"a\*b", "aXb"));
        assert!(covers(r"x\[1\]", "x[1]"));
    }

    #[test]
    fn malformed_patterns_are_rejected() {
        for bad in ["", "/abs/*.key", "a/../b", "foo[1", "foo\\", "[!", "a[b-"] {
            assert!(Glob::parse(bad).is_err(), "{bad:?}");
        }
        let too_many = vec!["a"; MAX_PARTS + 1].join("/");
        assert!(Glob::parse(&too_many).is_err());
        let too_long = "?".repeat(MAX_TOKENS + 1);
        assert!(Glob::parse(&too_long).is_err());
    }

    #[test]
    fn matching_does_not_backtrack() {
        // Exponential for a backtracking matcher; one pass here
        let name = "a".repeat(250);
        let deep = vec![name.as_str(); 1024].join("/");
        for pattern in [
            "*a*a*a*a*a*a*a*a*a*b",
            "**/*a*a*a*a*b/**",
            "**/**/**/x/**/y",
        ] {
            assert!(!covers(pattern, &deep), "{pattern}");
        }
    }

    #[test]
    fn only_question_marks_and_classes_read_the_inverted_fold() {
        for (pattern, unfolds) in [
            ("*.key", false),
            ("**/.git", false),
            (r"\?x", false),
            ("secret?", true),
            ("**/[Tt]emp*", true),
        ] {
            assert_eq!(
                Glob::parse(pattern).unwrap().unfolds(),
                unfolds,
                "{pattern}"
            );
        }
    }

    #[test]
    fn residuals_report_what_remains() {
        let glob = Glob::parse("vault/*.key").unwrap();
        assert_eq!(glob.residual(&keys("vault/a.key")), Residual::Covered);
        assert!(matches!(glob.residual(&keys("vault")), Residual::Live(live) if live != 0));
        assert_eq!(glob.residual(&keys("other")), Residual::Live(0));
        let any = Glob::parse("**/*.key").unwrap();
        assert_eq!(
            any.residual(&keys("a")),
            any.residual(&keys("b/c")),
            "`**/` is location-independent"
        );
    }

    #[cfg(unix)]
    #[test]
    fn invalid_bytes_are_units_of_their_own() {
        use std::os::unix::ffi::OsStrExt;
        let key = |bytes: &[u8]| NameKey::of(OsStr::from_bytes(bytes));
        let glob = Glob::parse("?.key").unwrap();
        assert!(
            glob.covers(&[key(b"\xC3.key")]),
            "`?` swallowed the dot after an invalid lead byte"
        );
        assert!(Glob::parse("a?b").unwrap().covers(&[key(b"a\xE2b")]));
        assert!(
            !Glob::parse("a\u{e9}b").unwrap().covers(&[key(b"a\xC3b")]),
            "an invalid byte matched a literal"
        );
    }

    #[test]
    fn uppercase_matching_folds_case() {
        let covers = |pattern, path| covers_under(Rules::Uppercase, pattern, path);
        assert!(covers("*.key", "SECRET.KEY"));
        assert!(covers("**/.GIT", "a/.git/config"));
        assert!(covers("[a-c].txt", "B.TXT"));
    }

    #[test]
    fn uppercase_class_ranges_keep_their_members() {
        // `[A-z]` spans `[\]^_\``; folding the pattern first would shrink it
        let covers = |pattern, path| covers_under(Rules::Uppercase, pattern, path);
        assert!(covers("x[A-z].txt", "x_.txt"));
        assert!(covers("y[Z-a].txt", "y_.txt"));
        assert!(covers("secret[!a].txt", "secretB.txt"));
    }

    #[test]
    fn a_decomposed_character_is_one_character() {
        // `e` + COMBINING ACUTE ACCENT is one character for `?` and classes
        for rules in EVERY_PLATFORM {
            let covers = |pattern, path| covers_under(rules, pattern, path);
            assert!(covers("caf?.txt", "cafe\u{301}.txt"), "{rules:?}");
            assert!(covers("caf[a-z].txt", "cafe\u{301}.txt"), "{rules:?}");
            assert!(
                covers("secret?.txt", "secreto\u{308}\u{301}.txt"),
                "several marks, {rules:?}"
            );
            assert!(
                !covers("caf?.txt", "cafee.txt"),
                "still one base character, {rules:?}"
            );
        }
    }

    #[test]
    fn a_character_whose_fold_spans_several_is_one_character() {
        // The macOS and Linux rules fold `ß` to `ss` and `가` to two jamo;
        // the others fold neither and it holds there trivially
        for rules in EVERY_PLATFORM {
            let covers = |pattern, path| covers_under(rules, pattern, path);
            assert!(covers("secret?.txt", "secret\u{df}.txt"), "{rules:?}");
            assert!(covers("key[!a].pem", "key\u{df}.pem"), "{rules:?}");
            assert!(covers("note[\u{df}].md", "note\u{df}.md"), "{rules:?}");
            assert!(
                covers("[\u{ac00}-\u{d7a3}].txt", "\u{ac00}.txt"),
                "{rules:?}"
            );
            assert!(covers("??.doc", "\u{be44}\u{bc00}.doc"), "{rules:?}");
            assert!(
                !covers("[\u{df}].txt", "s.txt"),
                "a class matches a whole fold, not its first character, {rules:?}"
            );
        }
    }

    #[test]
    fn exact_matching_compares_names_as_they_are() {
        let covers = |pattern, path| covers_under(Rules::Exact, pattern, path);
        assert!(covers("*.key", "secret.key"));
        assert!(!covers("*.key", "SECRET.KEY"));
        assert!(!covers("caf\u{e9}.txt", "cafe\u{301}.txt"));
    }

    #[test]
    fn normalized_matching_folds_case_and_normalization() {
        let covers = |pattern, path| covers_under(Rules::Normalized, pattern, path);
        assert!(
            covers("stra\u{df}e.txt", "STRA\u{1e9e}E.TXT"),
            "a capital sharp s"
        );
        assert!(covers("*.key", "SECRET.KEY"));
        assert!(
            covers("caf\u{e9}.txt", "CAFE\u{301}.TXT"),
            "NFC pattern, NFD name"
        );
        assert!(
            covers("cafe\u{301}.txt", "caf\u{e9}.txt"),
            "NFD pattern, NFC name"
        );
        assert!(
            covers("note[\u{e4}].md", "note\u{c4}.md"),
            "a class across case"
        );
        assert!(
            covers("note[\u{e4}].md", "notea\u{308}.md"),
            "a class across normalization"
        );
    }
}
