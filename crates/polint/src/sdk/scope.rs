//! File-scoping helpers shared by rule packs.
//!
//! `RuleOptions` exposes three fields that decide whether a rule should look at a given
//! repo-relative path: `files` (allowlist globs), `allow_files` (skip globs), and
//! `allow` (exact-path skip list). Every example rule used to copy/paste this 15-line
//! helper, drifting on whether `allow` was honored. [`file_in_scope`] is the canonical
//! implementation that all path-scoping rules should call.
//!
//! Rules that use `RuleOptions::allow` for *literal-value* allowlists (e.g.
//! `examples/config-denied-literal`) must **not** call [`file_in_scope`] for that
//! purpose — `allow` would then incorrectly match against file paths.
//!
//! ```no_run
//! use polint::sdk::prelude::*;
//!
//! #[polint::rule(
//!     id = "local/literal-scope",
//!     description = "Example scoped literal rule.",
//!     severity = "warn"
//! )]
//! fn run_for_each_literal(
//!     ctx: &mut RuleCtx<'_>,
//!     literals: StringLiterals<'_>,
//! ) -> RuleResult {
//!     for literal in literals.iter() {
//!         let file = ctx.file_path(literal.file);
//!         if !file_in_scope(ctx.options(), &file) {
//!             continue;
//!         }
//!         // ...inspect literal...
//!     }
//!     Ok(())
//! }
//! ```

use crate::core::RuleOptions;
use foldhash::{HashMap, HashSet};
use std::cell::RefCell;

#[derive(Default)]
struct MatchScratch {
    dot_slash: String,
    curr: Vec<usize>,
    next: Vec<usize>,
    stack: Vec<usize>,
    seen: Vec<u32>,
    gen_id: u32,
}

#[derive(Default)]
struct ThreadGlobCache {
    /// Per-thread memo of compiled glob matchers keyed by pattern text.
    ///
    /// Rules call [`file_in_scope`] once per fact row across parallel rayon
    /// workers; keeping the small bounded pattern map thread-local avoids
    /// cross-core lock contention on every fact check.
    matchers: HashMap<String, Option<CompiledGlob>>,
    scratch: MatchScratch,
}

thread_local! {
    static GLOB_CACHE: RefCell<ThreadGlobCache> = RefCell::new(ThreadGlobCache::default());
}

/// Match `value` against a single glob `pattern`.
///
/// Falls back to substring matching if the pattern is not a valid glob; this preserves
/// permissive `.polint.toml` semantics where users sometimes write plain prefixes.
/// The `./` prefix variant is also tried so configs that include or omit a leading
/// `./` behave identically.
///
/// Matching follows `globset` and reads the value's UTF-8 bytes: `?` and a
/// bracket expression each match one byte, so `src/??.ts` matches `src/é.ts`
/// and `src/?.ts` does not.
#[must_use]
pub fn glob_matches(pattern: &str, value: &str) -> bool {
    GLOB_CACHE.with_borrow_mut(|cache| match_in_cache(cache, pattern, value))
}

fn match_in_cache(cache: &mut ThreadGlobCache, pattern: &str, value: &str) -> bool {
    let ThreadGlobCache { matchers, scratch } = cache;
    if let Some(entry) = matchers.get(pattern) {
        return matches_memoized(entry.as_ref(), pattern, value, scratch);
    }
    let compiled = CompiledGlob::compile(pattern);
    let matched = matches_memoized(compiled.as_ref(), pattern, value, scratch);
    matchers.insert(pattern.to_string(), compiled);
    matched
}

/// Decide a single match from a memo entry: `Some` is a compiled matcher tried
/// against `value` and its `./`-prefixed variant, `None` is a pattern that failed
/// to compile and falls back to a substring test.
fn matches_memoized(
    matcher: Option<&CompiledGlob>,
    pattern: &str,
    value: &str,
    scratch: &mut MatchScratch,
) -> bool {
    match matcher {
        Some(matcher) => matcher.is_match_or_dot_slash(value, scratch),
        None => value.contains(pattern.trim_matches('*')),
    }
}

#[derive(Debug, Clone)]
enum GlobToken {
    Literal(char),
    Any,
    ZeroOrMore,
    RecursivePrefix,
    RecursiveSuffix,
    RecursiveZeroOrMore,
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
    Alternates(Vec<Vec<GlobToken>>),
}

/// One step of the matching automaton. The automaton reads the value's UTF-8
/// bytes, as the `(?-u)` byte regex that `globset` builds does: a literal
/// character is its byte sequence and `?` is one byte of any value.
#[derive(Debug, Clone)]
enum NfaInst {
    Byte(u8),
    Any,
    Class(usize),
    Split(usize, usize),
    Jump(usize),
    Match,
}

/// The set of bytes a bracket expression accepts.
#[derive(Debug, Clone)]
struct ByteClass {
    bits: [u64; 4],
}

impl ByteClass {
    /// Build the byte set `globset` gives a bracket expression. It writes each
    /// endpoint as its escaped UTF-8 bytes inside one `(?-u)` regex class, so
    /// a multi-byte character adds each of its bytes, and a range spans from
    /// the last byte of its low endpoint to the first byte of its high one.
    /// The parser has already rejected a range whose endpoints are out of
    /// order, and that rejection leaves the byte span in order as well: a
    /// continuation byte (at most `0xBF`) is below every leading byte of a
    /// multi-byte character (at least `0xC2`).
    fn from_ranges(negated: bool, ranges: &[(char, char)]) -> Self {
        let mut class = Self { bits: [0; 4] };
        let mut low_buf = [0; 4];
        let mut high_buf = [0; 4];
        for &(low, high) in ranges {
            let low = low.encode_utf8(&mut low_buf).as_bytes();
            let high = high.encode_utf8(&mut high_buf).as_bytes();
            if low == high {
                for &byte in low {
                    class.insert(byte);
                }
                continue;
            }
            let (low_rest, span_low) = low.split_at(low.len() - 1);
            let (span_high, high_rest) = high.split_at(1);
            for &byte in low_rest.iter().chain(high_rest) {
                class.insert(byte);
            }
            for byte in span_low[0]..=span_high[0] {
                class.insert(byte);
            }
        }
        if negated {
            for word in &mut class.bits {
                *word = !*word;
            }
        }
        class
    }

    #[inline]
    fn insert(&mut self, byte: u8) {
        self.bits[usize::from(byte >> 6)] |= 1 << (byte & 63);
    }

    #[inline]
    fn contains(&self, byte: u8) -> bool {
        self.bits[usize::from(byte >> 6)] & (1 << (byte & 63)) != 0
    }
}

#[derive(Debug, Clone)]
enum CompiledGlob {
    AnyMatch,
    Exact(String),
    Prefix(String),
    Suffix(String),
    PrefixSuffix {
        prefix: String,
        suffix: String,
    },
    PrefixSuffixes {
        prefix: String,
        suffixes: Vec<String>,
    },
    RecursiveExact {
        prefix: Option<String>,
        exact: String,
        slash_exact: String,
    },
    ContainsSegment {
        seg_slash: String,
        slash_seg_slash: String,
    },
    /// Matches `prefix/(?:.*/)?mid/.*suffix` (covers `p/**/mid/**`,
    /// `p/**/mid/**/*.ext`, and `p/**/mid/*.ext`).
    PrefixMidSuffix {
        prefix: String,
        seg_slash: String,
        slash_seg_slash: String,
        suffix: String,
    },
    Nfa {
        insts: Vec<NfaInst>,
        classes: Vec<ByteClass>,
    },
}

fn collect_literals(tokens: &[GlobToken]) -> Option<String> {
    let mut out = String::with_capacity(tokens.len());
    for tok in tokens {
        match *tok {
            GlobToken::Literal(c) => out.push(c),
            _ => return None,
        }
    }
    Some(out)
}

/// Expands a tail of literals plus an optional single `Alternates` of literal
/// branches (e.g. `.{ts,tsx}` or `/*.{go,sql}`) into literal suffix strings.
fn collect_literal_suffixes(tokens: &[GlobToken]) -> Option<Vec<String>> {
    if let Some(lit) = collect_literals(tokens) {
        return Some(vec![lit]);
    }
    let alt_pos = tokens
        .iter()
        .position(|tok| matches!(tok, GlobToken::Alternates(_)))?;
    let head = collect_literals(&tokens[..alt_pos])?;
    let tail = collect_literals(&tokens[alt_pos + 1..])?;
    let GlobToken::Alternates(alts) = &tokens[alt_pos] else {
        return None;
    };
    let mut out = Vec::new();
    for alt in alts {
        if tokens_are_empty(alt) {
            continue;
        }
        let mid = collect_literals(alt)?;
        let mut combined = String::with_capacity(head.len() + mid.len() + tail.len());
        combined.push_str(&head);
        combined.push_str(&mid);
        combined.push_str(&tail);
        out.push(combined);
    }
    if out.is_empty() {
        let mut combined = String::with_capacity(head.len() + tail.len());
        combined.push_str(&head);
        combined.push_str(&tail);
        out.push(combined);
    }
    Some(out)
}

impl CompiledGlob {
    fn compile(pattern: &str) -> Option<Self> {
        let tokens = parse_glob_tokens(pattern)?;
        // Special case matching `globset`: a standalone `**` (or `*` or `**/*`)
        // matches every path.
        if matches!(
            tokens.as_slice(),
            [GlobToken::RecursivePrefix]
                | [GlobToken::ZeroOrMore]
                | [GlobToken::RecursivePrefix, GlobToken::ZeroOrMore]
        ) {
            return Some(Self::AnyMatch);
        }
        if let Some(fast) = Self::try_fast_path(&tokens) {
            return Some(fast);
        }
        let mut insts = Vec::with_capacity(tokens.len().saturating_mul(2).max(4));
        let mut classes = Vec::new();
        compile_tokens(&tokens, &mut insts, &mut classes);
        insts.push(NfaInst::Match);
        Some(Self::Nfa { insts, classes })
    }

    fn try_fast_path(tokens: &[GlobToken]) -> Option<Self> {
        if let Some(literal) = collect_literals(tokens) {
            return Some(Self::Exact(literal));
        }

        // `**/mid/**` -> matches `(?:/?|.*/)mid/.*`.
        if let [
            GlobToken::RecursivePrefix,
            mid @ ..,
            GlobToken::RecursiveSuffix,
        ] = tokens
            && !mid.is_empty()
            && let Some(segment) = collect_literals(mid)
        {
            return Some(Self::ContainsSegment {
                seg_slash: format!("{segment}/"),
                slash_seg_slash: format!("/{segment}/"),
            });
        }

        // `**/...` patterns.
        if let Some((GlobToken::RecursivePrefix, rest)) = tokens.split_first() {
            // `**/*suffix` or `**/*.{a,b}`: `(?:/?|.*/).*` simplifies to `.*`.
            if let Some((GlobToken::ZeroOrMore, tail)) = rest.split_first() {
                if let Some(mut suffixes) = collect_literal_suffixes(tail) {
                    if suffixes.len() == 1 {
                        let suffix = suffixes.pop().unwrap_or_default();
                        return Some(if suffix.is_empty() {
                            Self::AnyMatch
                        } else {
                            Self::Suffix(suffix)
                        });
                    }
                    return Some(Self::PrefixSuffixes {
                        prefix: String::new(),
                        suffixes,
                    });
                }
            } else if let Some(exact) = collect_literals(rest)
                && !exact.is_empty()
            {
                return Some(Self::RecursiveExact {
                    prefix: None,
                    slash_exact: format!("/{exact}"),
                    exact,
                });
            }
        }

        // Leading `*...` patterns (`*.go`, `*.{ts,tsx}`).
        if let Some((GlobToken::ZeroOrMore, tail)) = tokens.split_first()
            && let Some(mut suffixes) = collect_literal_suffixes(tail)
        {
            if suffixes.len() == 1 {
                let suffix = suffixes.pop().unwrap_or_default();
                return Some(if suffix.is_empty() {
                    Self::AnyMatch
                } else {
                    Self::Suffix(suffix)
                });
            }
            return Some(Self::PrefixSuffixes {
                prefix: String::new(),
                suffixes,
            });
        }

        // Find the first non-literal token to match `prefix + wildcard + tail` shapes.
        let split = tokens
            .iter()
            .position(|tok| !matches!(tok, GlobToken::Literal(_)))?;
        if split == 0 {
            return None;
        }
        let mut prefix = collect_literals(&tokens[..split])?;
        let rest = &tokens[split..];

        match rest {
            // `prefix*`
            [GlobToken::ZeroOrMore] => Some(Self::Prefix(prefix)),
            // `prefix/**` or `prefix/**/*`
            [GlobToken::RecursiveSuffix]
            | [GlobToken::RecursiveZeroOrMore, GlobToken::ZeroOrMore] => {
                prefix.push('/');
                Some(Self::Prefix(prefix))
            }
            // `prefix*suffix` or `prefix*.{a,b}`
            [GlobToken::ZeroOrMore, tail @ ..] => {
                let mut suffixes = collect_literal_suffixes(tail)?;
                if suffixes.len() == 1 {
                    let suffix = suffixes.pop().unwrap_or_default();
                    Some(Self::PrefixSuffix { prefix, suffix })
                } else {
                    Some(Self::PrefixSuffixes { prefix, suffixes })
                }
            }
            // `prefix/**/*suffix` or `prefix/**/*.{a,b}`: `(?:/|/.*/).*` simplifies to `/.*`.
            [
                GlobToken::RecursiveZeroOrMore,
                GlobToken::ZeroOrMore,
                tail @ ..,
            ] => {
                prefix.push('/');
                let mut suffixes = collect_literal_suffixes(tail)?;
                if suffixes.len() == 1 {
                    let suffix = suffixes.pop().unwrap_or_default();
                    Some(Self::PrefixSuffix { prefix, suffix })
                } else {
                    Some(Self::PrefixSuffixes { prefix, suffixes })
                }
            }
            // `prefix/**/exact` or `prefix/**/mid/**` or `prefix/**/mid/**/*suffix` or `prefix/**/mid/*suffix`
            [GlobToken::RecursiveZeroOrMore, tail @ ..] => {
                if let Some(exact) = collect_literals(tail)
                    && !exact.is_empty()
                {
                    prefix.push('/');
                    return Some(Self::RecursiveExact {
                        prefix: Some(prefix),
                        slash_exact: format!("/{exact}"),
                        exact,
                    });
                }
                let mid_end = tail
                    .iter()
                    .position(|tok| !matches!(tok, GlobToken::Literal(_)))?;
                if mid_end == 0 {
                    return None;
                }
                let mid = collect_literals(&tail[..mid_end])?;
                let after_mid = &tail[mid_end..];
                let (seg_slash, suffix) = match after_mid {
                    [GlobToken::RecursiveSuffix]
                    | [GlobToken::RecursiveZeroOrMore, GlobToken::ZeroOrMore] => {
                        (format!("{mid}/"), String::new())
                    }
                    [
                        GlobToken::RecursiveZeroOrMore,
                        GlobToken::ZeroOrMore,
                        s @ ..,
                    ] => {
                        let suffix = collect_literals(s)?;
                        (format!("{mid}/"), suffix)
                    }
                    [GlobToken::ZeroOrMore, s @ ..] if mid.ends_with('/') => {
                        let suffix = collect_literals(s)?;
                        (mid, suffix)
                    }
                    _ => return None,
                };
                prefix.push('/');
                let slash_seg_slash = format!("/{seg_slash}");
                Some(Self::PrefixMidSuffix {
                    prefix,
                    seg_slash,
                    slash_seg_slash,
                    suffix,
                })
            }
            _ => None,
        }
    }

    #[inline]
    fn try_match_without_scratch(&self, value: &str) -> Option<bool> {
        #[cfg(windows)]
        let owned;
        #[cfg(windows)]
        let value = if value.contains('\\') {
            owned = value.replace('\\', "/");
            owned.as_str()
        } else {
            value
        };

        if let Some(matched) = self.is_match_normalized_fast(value) {
            if matched {
                return Some(true);
            }
            return self.try_reject_dot_slash_without_scratch(value);
        }
        None
    }

    #[inline]
    fn try_reject_dot_slash_without_scratch(&self, value: &str) -> Option<bool> {
        match self {
            Self::AnyMatch => Some(true),
            Self::Exact(literal) => {
                Some(literal.strip_prefix("./").is_some_and(|rest| value == rest))
            }
            Self::Prefix(prefix) => Some(
                prefix == "."
                    || prefix == "./"
                    || prefix
                        .strip_prefix("./")
                        .is_some_and(|rest| value.starts_with(rest)),
            ),
            Self::Suffix(suffix) => (suffix.len() <= value.len()).then_some(false),
            Self::PrefixSuffix { prefix, suffix } => ((!prefix.is_empty()
                && !prefix.starts_with('.'))
                || (prefix.is_empty() && suffix.len() <= value.len()))
            .then_some(false),
            Self::PrefixSuffixes { prefix, suffixes } => ((!prefix.is_empty()
                && !prefix.starts_with('.'))
                || (prefix.is_empty() && suffixes.iter().all(|s| s.len() <= value.len())))
            .then_some(false),
            Self::RecursiveExact { prefix, exact, .. } => {
                let impossible = match prefix {
                    Some(p) => !p.starts_with('.'),
                    None => !exact.starts_with('.') && !exact.starts_with('/'),
                };
                impossible.then_some(false)
            }
            Self::ContainsSegment { seg_slash, .. } => {
                (!seg_slash.starts_with('.')).then_some(false)
            }
            Self::PrefixMidSuffix { prefix, .. } => (!prefix.starts_with('.')).then_some(false),
            Self::Nfa { .. } => None,
        }
    }

    #[inline]
    fn is_match_or_dot_slash(&self, value: &str, scratch: &mut MatchScratch) -> bool {
        #[cfg(windows)]
        let owned;
        #[cfg(windows)]
        let value = if value.contains('\\') {
            owned = value.replace('\\', "/");
            owned.as_str()
        } else {
            value
        };

        if self.is_match_normalized(value, scratch) {
            return true;
        }
        // Fast reject for `./value` without allocating when the matcher's
        // structure cannot possibly match a string starting with `./` unless
        // `value` itself already matched.
        if let Some(matched) = self.try_reject_dot_slash_without_scratch(value) {
            return matched;
        }
        self.match_with_dot_slash_scratch(value, scratch)
    }

    fn match_with_dot_slash_scratch(&self, value: &str, scratch: &mut MatchScratch) -> bool {
        scratch.dot_slash.clear();
        scratch.dot_slash.push_str("./");
        scratch.dot_slash.push_str(value);
        let candidate = std::mem::take(&mut scratch.dot_slash);
        let matched = self.is_match_normalized(&candidate, scratch);
        scratch.dot_slash = candidate;
        matched
    }

    #[inline]
    fn is_match_normalized_fast(&self, value: &str) -> Option<bool> {
        let matched = match self {
            Self::AnyMatch => true,
            Self::Exact(literal) => value == literal,
            Self::Prefix(prefix) => value.starts_with(prefix.as_str()),
            Self::Suffix(suffix) => value.ends_with(suffix.as_str()),
            Self::PrefixSuffix { prefix, suffix } => {
                value.len() >= prefix.len() + suffix.len()
                    && value.starts_with(prefix.as_str())
                    && value.ends_with(suffix.as_str())
            }
            Self::PrefixSuffixes { prefix, suffixes } => {
                value.starts_with(prefix.as_str())
                    && suffixes.iter().any(|suffix| {
                        value.len() >= prefix.len() + suffix.len()
                            && value.ends_with(suffix.as_str())
                    })
            }
            Self::RecursiveExact {
                prefix,
                exact,
                slash_exact,
            } => {
                let rest = match prefix {
                    Some(prefix) => match value.strip_prefix(prefix.as_str()) {
                        Some(rest) => rest,
                        None => return Some(false),
                    },
                    None => value,
                };
                rest == exact.as_str() || rest.ends_with(slash_exact.as_str())
            }
            Self::ContainsSegment {
                seg_slash,
                slash_seg_slash,
            } => value.starts_with(seg_slash.as_str()) || value.contains(slash_seg_slash.as_str()),
            Self::PrefixMidSuffix {
                prefix,
                seg_slash,
                slash_seg_slash,
                suffix,
            } => {
                let Some(rest) = value.strip_prefix(prefix.as_str()) else {
                    return Some(false);
                };
                let Some(before_suffix) = rest.strip_suffix(suffix.as_str()) else {
                    return Some(false);
                };
                before_suffix.starts_with(seg_slash.as_str())
                    || before_suffix.contains(slash_seg_slash.as_str())
            }
            Self::Nfa { .. } => return None,
        };
        Some(matched)
    }

    #[inline]
    fn is_match_normalized(&self, value: &str, scratch: &mut MatchScratch) -> bool {
        if let Some(matched) = self.is_match_normalized_fast(value) {
            return matched;
        }
        match self {
            Self::Nfa { insts, classes } => run_nfa(insts, classes, value, scratch),
            _ => unreachable!("non-NFA variants handled by is_match_normalized_fast"),
        }
    }
}

#[inline]
fn is_separator(c: char) -> bool {
    c == '/' || (cfg!(windows) && c == '\\')
}

fn parse_glob_tokens(pattern: &str) -> Option<Vec<GlobToken>> {
    let mut alternates_stack: Vec<usize> = Vec::new();
    let mut branches: Vec<Vec<GlobToken>> = vec![Vec::new()];
    let mut chars = pattern.chars().peekable();
    let mut prev: Option<char> = None;
    let mut cur: Option<char> = None;
    let backslash_escape = !cfg!(windows);

    let bump = |chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
                prev: &mut Option<char>,
                cur: &mut Option<char>|
     -> Option<char> {
        *prev = *cur;
        *cur = chars.next();
        *cur
    };

    while let Some(c) = bump(&mut chars, &mut prev, &mut cur) {
        match c {
            '?' => branches.last_mut()?.push(GlobToken::Any),
            '*' => {
                let prev_ch = prev;
                if chars.peek().copied() != Some('*') {
                    branches.last_mut()?.push(GlobToken::ZeroOrMore);
                    continue;
                }
                bump(&mut chars, &mut prev, &mut cur);
                let have_tokens = !branches.last()?.is_empty();
                if !have_tokens {
                    if !chars.peek().copied().is_none_or(is_separator) {
                        let out = branches.last_mut()?;
                        out.push(GlobToken::ZeroOrMore);
                        out.push(GlobToken::ZeroOrMore);
                    } else {
                        branches.last_mut()?.push(GlobToken::RecursivePrefix);
                        bump(&mut chars, &mut prev, &mut cur);
                    }
                    continue;
                }
                if !prev_ch.is_some_and(is_separator)
                    && (branches.len() <= 1 || (prev_ch != Some(',') && prev_ch != Some('{')))
                {
                    let out = branches.last_mut()?;
                    out.push(GlobToken::ZeroOrMore);
                    out.push(GlobToken::ZeroOrMore);
                    continue;
                }
                let is_suffix = match chars.peek().copied() {
                    None => {
                        bump(&mut chars, &mut prev, &mut cur);
                        true
                    }
                    Some(',') | Some('}') if branches.len() >= 2 => true,
                    Some(next_ch) if is_separator(next_ch) => {
                        bump(&mut chars, &mut prev, &mut cur);
                        false
                    }
                    _ => {
                        let out = branches.last_mut()?;
                        out.push(GlobToken::ZeroOrMore);
                        out.push(GlobToken::ZeroOrMore);
                        continue;
                    }
                };
                let last_tok = branches.last_mut()?.pop()?;
                let replacement = match last_tok {
                    GlobToken::RecursivePrefix => GlobToken::RecursivePrefix,
                    GlobToken::RecursiveSuffix => GlobToken::RecursiveSuffix,
                    _ if is_suffix => GlobToken::RecursiveSuffix,
                    _ => GlobToken::RecursiveZeroOrMore,
                };
                branches.last_mut()?.push(replacement);
            }
            '[' => {
                let negated = matches!(chars.peek().copied(), Some('!') | Some('^'));
                if negated {
                    bump(&mut chars, &mut prev, &mut cur);
                }
                let mut ranges: Vec<(char, char)> = Vec::new();
                let mut first = true;
                let mut in_range = false;
                loop {
                    let ch = bump(&mut chars, &mut prev, &mut cur)?;
                    match ch {
                        ']' if !first => break,
                        ']' => ranges.push((']', ']')),
                        '-' if first => ranges.push(('-', '-')),
                        '-' if in_range => {
                            let r = ranges.last_mut()?;
                            r.1 = '-';
                            if r.1 < r.0 {
                                return None;
                            }
                            in_range = false;
                        }
                        '-' => {
                            in_range = true;
                        }
                        other => {
                            if in_range {
                                let r = ranges.last_mut()?;
                                r.1 = other;
                                if r.1 < r.0 {
                                    return None;
                                }
                                in_range = false;
                            } else {
                                ranges.push((other, other));
                            }
                        }
                    }
                    first = false;
                }
                if in_range {
                    ranges.push(('-', '-'));
                }
                branches
                    .last_mut()?
                    .push(GlobToken::Class { negated, ranges });
            }
            '{' => {
                alternates_stack.push(branches.len());
                branches.push(Vec::new());
            }
            '}' => {
                let start = alternates_stack.pop()?;
                let alts: Vec<Vec<GlobToken>> = branches.drain(start..).collect();
                branches.last_mut()?.push(GlobToken::Alternates(alts));
            }
            ',' => {
                if alternates_stack.is_empty() {
                    branches.last_mut()?.push(GlobToken::Literal(','));
                } else {
                    branches.push(Vec::new());
                }
            }
            '\\' => {
                if backslash_escape {
                    let escaped = bump(&mut chars, &mut prev, &mut cur)?;
                    branches.last_mut()?.push(GlobToken::Literal(escaped));
                } else if is_separator('\\') {
                    branches.last_mut()?.push(GlobToken::Literal('/'));
                } else {
                    branches.last_mut()?.push(GlobToken::Literal('\\'));
                }
            }
            other => branches.last_mut()?.push(GlobToken::Literal(other)),
        }
    }

    if !alternates_stack.is_empty() || branches.len() != 1 {
        return None;
    }
    branches.pop()
}

fn emit_any_star(insts: &mut Vec<NfaInst>) {
    let loop_pc = insts.len();
    insts.push(NfaInst::Split(loop_pc + 1, loop_pc + 3));
    insts.push(NfaInst::Any);
    insts.push(NfaInst::Jump(loop_pc));
}

fn compile_tokens(tokens: &[GlobToken], insts: &mut Vec<NfaInst>, classes: &mut Vec<ByteClass>) {
    for tok in tokens {
        match tok {
            GlobToken::Literal(c) => {
                let mut buf = [0; 4];
                insts.extend(c.encode_utf8(&mut buf).bytes().map(NfaInst::Byte));
            }
            GlobToken::Any => insts.push(NfaInst::Any),
            GlobToken::ZeroOrMore => emit_any_star(insts),
            GlobToken::RecursivePrefix => {
                // `(?:/?|.*/)` — empty, `/`, or `.*` followed by `/`.
                let split_pc = insts.len();
                insts.push(NfaInst::Split(0, 0));
                // Branch 1: `/?`
                let b1 = insts.len();
                let opt_slash = insts.len();
                insts.push(NfaInst::Split(opt_slash + 1, 0));
                insts.push(NfaInst::Byte(b'/'));
                let j1 = insts.len();
                insts.push(NfaInst::Jump(0));
                // Branch 2: `.*/`
                let b2 = insts.len();
                emit_any_star(insts);
                insts.push(NfaInst::Byte(b'/'));
                let end = insts.len();
                insts[split_pc] = NfaInst::Split(b1, b2);
                insts[opt_slash] = NfaInst::Split(opt_slash + 1, end);
                insts[j1] = NfaInst::Jump(end);
            }
            GlobToken::RecursiveSuffix => {
                // `/.*`
                insts.push(NfaInst::Byte(b'/'));
                emit_any_star(insts);
            }
            GlobToken::RecursiveZeroOrMore => {
                // `(?:/|/.*/)` == `/` followed by optional `.*/`
                insts.push(NfaInst::Byte(b'/'));
                let split_pc = insts.len();
                insts.push(NfaInst::Split(0, 0));
                let loop_start = insts.len();
                emit_any_star(insts);
                insts.push(NfaInst::Byte(b'/'));
                let end = insts.len();
                insts[split_pc] = NfaInst::Split(end, loop_start);
            }
            GlobToken::Class { negated, ranges } => {
                let idx = classes.len();
                classes.push(ByteClass::from_ranges(*negated, ranges));
                insts.push(NfaInst::Class(idx));
            }
            GlobToken::Alternates(alts) => {
                // Mirror `globset` default (`empty_alternates: false`): ignore
                // alternatives that compile to empty token streams.
                let non_empty: Vec<&[GlobToken]> = alts
                    .iter()
                    .filter(|alt| !tokens_are_empty(alt))
                    .map(Vec::as_slice)
                    .collect();
                if non_empty.is_empty() {
                    continue;
                }
                if non_empty.len() == 1 {
                    compile_tokens(non_empty[0], insts, classes);
                    continue;
                }
                let mut end_jumps = Vec::with_capacity(non_empty.len());
                let mut pending_split: Option<usize> = None;
                for (index, branch) in non_empty.iter().enumerate() {
                    let is_last = index + 1 == non_empty.len();
                    if let Some(prev_split) = pending_split.take() {
                        let here = insts.len();
                        if let NfaInst::Split(first, _) = insts[prev_split] {
                            insts[prev_split] = NfaInst::Split(first, here);
                        }
                    }
                    if !is_last {
                        let split_pc = insts.len();
                        insts.push(NfaInst::Split(split_pc + 1, 0));
                        pending_split = Some(split_pc);
                    }
                    compile_tokens(branch, insts, classes);
                    if !is_last {
                        let jmp = insts.len();
                        insts.push(NfaInst::Jump(0));
                        end_jumps.push(jmp);
                    }
                }
                let end = insts.len();
                for jmp in end_jumps {
                    insts[jmp] = NfaInst::Jump(end);
                }
            }
        }
    }
}

fn tokens_are_empty(tokens: &[GlobToken]) -> bool {
    tokens.iter().all(|tok| match tok {
        GlobToken::Alternates(alts) => alts.iter().all(|alt| tokens_are_empty(alt)),
        _ => false,
    })
}

fn add_closure(
    start: usize,
    insts: &[NfaInst],
    out: &mut Vec<usize>,
    stack: &mut Vec<usize>,
    seen: &mut [u32],
    gen_id: u32,
) {
    stack.clear();
    stack.push(start);
    while let Some(pc) = stack.pop() {
        if seen[pc] == gen_id {
            continue;
        }
        seen[pc] = gen_id;
        match insts[pc] {
            NfaInst::Jump(target) => stack.push(target),
            NfaInst::Split(a, b) => {
                stack.push(b);
                stack.push(a);
            }
            _ => out.push(pc),
        }
    }
}

fn next_gen(scratch: &mut MatchScratch, len: usize) -> u32 {
    if scratch.seen.len() < len {
        scratch.seen.resize(len, 0);
    }
    scratch.gen_id = scratch.gen_id.wrapping_add(1);
    if scratch.gen_id == 0 {
        scratch.seen.fill(0);
        scratch.gen_id = 1;
    }
    scratch.gen_id
}

fn run_nfa(
    insts: &[NfaInst],
    classes: &[ByteClass],
    value: &str,
    scratch: &mut MatchScratch,
) -> bool {
    let gen_id = next_gen(scratch, insts.len());
    scratch.curr.clear();
    add_closure(
        0,
        insts,
        &mut scratch.curr,
        &mut scratch.stack,
        &mut scratch.seen,
        gen_id,
    );

    for byte in value.bytes() {
        if scratch.curr.is_empty() {
            return false;
        }
        let gen_id = next_gen(scratch, insts.len());
        scratch.next.clear();
        for i in 0..scratch.curr.len() {
            let pc = scratch.curr[i];
            let matched = match insts[pc] {
                NfaInst::Byte(expected) => byte == expected,
                NfaInst::Any => true,
                NfaInst::Class(idx) => classes[idx].contains(byte),
                NfaInst::Match | NfaInst::Split(_, _) | NfaInst::Jump(_) => false,
            };
            if matched {
                add_closure(
                    pc + 1,
                    insts,
                    &mut scratch.next,
                    &mut scratch.stack,
                    &mut scratch.seen,
                    gen_id,
                );
            }
        }
        std::mem::swap(&mut scratch.curr, &mut scratch.next);
    }

    scratch
        .curr
        .iter()
        .any(|&pc| matches!(insts[pc], NfaInst::Match))
}

/// Return `true` when `file` is in the rule's path scope per [`RuleOptions`].
///
/// Three clauses, all must hold:
/// 1. `files` is empty **or** at least one entry matches `file` (glob).
/// 2. `allow_files` does **not** match `file` (glob).
/// 3. `allow` does **not** contain `file` exactly (string equality).
///
/// Use this for path-based scoping. Rules that use `allow` for *non-path*
/// allowlists (e.g. literal-value rules) should call [`file_matches_globs`]
/// instead so a path entry never accidentally allowlists a file.
#[must_use]
pub fn file_in_scope(options: &RuleOptions, file: &str) -> bool {
    file_matches_globs(options, file) && !options.allow.iter().any(|allowed| allowed == file)
}

/// Return `true` when `file` matches the rule's `files` / `allow_files` globs.
///
/// Like [`file_in_scope`] but does **not** consult `RuleOptions::allow` — use
/// this from rules that interpret `allow` as something other than file paths
/// (literal allowlists, ID allowlists, etc.).
#[must_use]
pub fn file_matches_globs(options: &RuleOptions, file: &str) -> bool {
    path_matches_globs(&options.files, &options.allow_files, file)
}

pub(crate) fn path_matches_globs(files: &[String], allow_files: &[String], file: &str) -> bool {
    if files.is_empty() && allow_files.is_empty() {
        return true;
    }
    GLOB_CACHE.with_borrow_mut(|cache| {
        (files.is_empty()
            || files
                .iter()
                .any(|pattern| match_in_cache(cache, pattern, file)))
            && !allow_files
                .iter()
                .any(|pattern| match_in_cache(cache, pattern, file))
    })
}

/// Threshold below which exact `allow` paths stay in a contiguous slice rather
/// than allocating a hash set.
const SMALL_ALLOW_SET_LIMIT: usize = 8;

#[derive(Debug, Clone)]
enum CompiledPattern {
    Glob(CompiledGlob),
    InvalidSubstring(Box<str>),
}

impl CompiledPattern {
    fn compile(pattern: &str) -> Self {
        match CompiledGlob::compile(pattern) {
            Some(glob) => Self::Glob(glob),
            None => Self::InvalidSubstring(Box::from(pattern.trim_matches('*'))),
        }
    }

    #[inline]
    fn is_match(&self, value: &str) -> bool {
        match self {
            Self::Glob(glob) => {
                if let Some(matched) = glob.try_match_without_scratch(value) {
                    return matched;
                }
                GLOB_CACHE
                    .with_borrow_mut(|cache| glob.is_match_or_dot_slash(value, &mut cache.scratch))
            }
            Self::InvalidSubstring(needle) => value.contains(needle.as_ref()),
        }
    }
}

fn compile_patterns(patterns: &[String]) -> Box<[CompiledPattern]> {
    if patterns.is_empty() {
        return Box::default();
    }
    patterns
        .iter()
        .map(|pattern| CompiledPattern::compile(pattern))
        .collect::<Vec<_>>()
        .into_boxed_slice()
}

#[derive(Debug, Clone, Default)]
enum ExactAllowSet {
    #[default]
    Empty,
    Small(Box<[Box<str>]>),
    Hashed(HashSet<Box<str>>),
}

impl ExactAllowSet {
    fn compile(entries: &[String]) -> Self {
        if entries.is_empty() {
            return Self::Empty;
        }
        if entries.len() <= SMALL_ALLOW_SET_LIMIT {
            return Self::Small(
                entries
                    .iter()
                    .map(|entry| Box::<str>::from(entry.as_str()))
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            );
        }
        let mut set: HashSet<Box<str>> =
            HashSet::with_capacity_and_hasher(entries.len(), Default::default());
        for entry in entries {
            set.insert(Box::<str>::from(entry.as_str()));
        }
        Self::Hashed(set)
    }

    #[inline]
    fn contains(&self, path: &str) -> bool {
        match self {
            Self::Empty => false,
            Self::Small(items) => items.iter().any(|allowed| allowed.as_ref() == path),
            Self::Hashed(set) => set.contains(path),
        }
    }
}

/// Precompiled, immutable path scope built once from a resolved [`RuleOptions`]
/// set for repeated path filtering without per-file thread-local pattern
/// lookups or linear exact-allow scans.
///
/// Preserves exact [`file_in_scope`] and [`file_matches_globs`] semantics,
/// including UTF-8 byte matching, `./` prefix variants, invalid-glob substring
/// fallback, empty-set handling, and distinct `allow_files` (glob) vs `allow`
/// (exact path) matching.
#[derive(Debug, Clone, Default)]
pub(crate) struct CompiledRuleScope {
    files: Box<[CompiledPattern]>,
    allow_files: Box<[CompiledPattern]>,
    allow: ExactAllowSet,
}

impl CompiledRuleScope {
    pub(crate) fn compile(files: &[String], allow_files: &[String], allow: &[String]) -> Self {
        Self {
            files: compile_patterns(files),
            allow_files: compile_patterns(allow_files),
            allow: ExactAllowSet::compile(allow),
        }
    }

    pub(crate) fn compile_globs(files: &[String], allow_files: &[String]) -> Self {
        Self {
            files: compile_patterns(files),
            allow_files: compile_patterns(allow_files),
            allow: ExactAllowSet::Empty,
        }
    }

    pub(crate) fn from_options(options: &RuleOptions) -> Self {
        Self::compile(&options.files, &options.allow_files, &options.allow)
    }

    pub(crate) fn globs_from_options(options: &RuleOptions) -> Self {
        Self::compile_globs(&options.files, &options.allow_files)
    }

    #[inline]
    pub(crate) fn matches_globs(&self, file: &str) -> bool {
        (self.files.is_empty() || self.files.iter().any(|pattern| pattern.is_match(file)))
            && !self
                .allow_files
                .iter()
                .any(|pattern| pattern.is_match(file))
    }

    #[inline]
    pub(crate) fn in_scope(&self, file: &str) -> bool {
        self.matches_globs(file) && !self.allow.contains(file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "engine")]
    use proptest::prelude::*;

    fn opts(files: &[&str], allow_files: &[&str], allow: &[&str]) -> RuleOptions {
        RuleOptions {
            files: files.iter().map(|s| (*s).to_string()).collect(),
            allow_files: allow_files.iter().map(|s| (*s).to_string()).collect(),
            allow: allow.iter().map(|s| (*s).to_string()).collect(),
            ..RuleOptions::default()
        }
    }

    #[test]
    fn empty_files_admits_everything() {
        assert!(file_in_scope(&opts(&[], &[], &[]), "src/a.ts"));
    }

    #[test]
    fn files_glob_filters_in() {
        assert!(file_in_scope(&opts(&["src/**/*.ts"], &[], &[]), "src/a.ts"));
        assert!(!file_in_scope(
            &opts(&["src/**/*.ts"], &[], &[]),
            "vendor/a.ts"
        ));
    }

    #[test]
    fn allow_files_glob_filters_out() {
        assert!(!file_in_scope(
            &opts(&[], &["**/generated/**"], &[]),
            "src/generated/x.ts"
        ));
        assert!(file_in_scope(
            &opts(&[], &["**/generated/**"], &[]),
            "src/normal/x.ts"
        ));
    }

    #[test]
    fn allow_exact_path_filters_out() {
        assert!(!file_in_scope(
            &opts(&[], &[], &["src/skip.go"]),
            "src/skip.go"
        ));
        assert!(file_in_scope(
            &opts(&[], &[], &["src/skip.go"]),
            "src/keep.go"
        ));
    }

    #[test]
    fn file_matches_globs_ignores_allow_list() {
        let options = opts(&["src/**"], &[], &["src/some.go"]);
        assert!(file_matches_globs(&options, "src/some.go"));
        assert!(!file_in_scope(&options, "src/some.go"));
    }

    #[test]
    fn dot_prefix_in_pattern_tolerated() {
        // Pattern with leading `./`, value without (common when configs use `./src/**`).
        assert!(glob_matches("./src/**/*.ts", "src/a.ts"));
        // Plain match still works.
        assert!(glob_matches("src/**/*.ts", "src/a.ts"));
    }

    #[test]
    fn invalid_glob_falls_back_to_substring() {
        assert!(glob_matches("[unclosed", "x[unclosedy"));
    }

    /// Patterns whose answer depends on matching the value's UTF-8 bytes rather
    /// than its characters, with the answer `globset` gives: `?` and a bracket
    /// expression each consume one byte, a multi-byte character in a bracket
    /// expression adds each of its bytes, and a range with a multi-byte endpoint
    /// spans the bytes between the endpoints' adjacent bytes.
    const BYTE_SEMANTICS_CASES: &[(&str, &str, bool)] = &[
        ("?", "é", false),
        ("??", "é", true),
        ("??", "aé", false),
        ("???", "日", true),
        ("src/?.ts", "src/é.ts", false),
        ("src/??.ts", "src/é.ts", true),
        ("日?", "日é", false),
        ("?{a,é}", "éa", false),
        ("?", "\n", true),
        ("[é]", "é", false),
        ("[é][é]", "é", true),
        ("[é][é]", "éé", false),
        ("[!é]", "日", false),
        ("[!é][!é]", "a日", false),
        ("[!é][!é][!é]", "日", true),
        ("[!a][!a]", "é", true),
        ("[a-é]", "é", false),
        ("[a-é][a-é]", "é", true),
        ("*[a-é]", "日", true),
        ("[é-日]", "é", false),
        ("[é-日]", "日", false),
        ("[é-日][é-日]", "é", true),
    ];

    #[test]
    fn multi_byte_text_matches_byte_by_byte() {
        for &(pattern, value, expected) in BYTE_SEMANTICS_CASES {
            assert_eq!(
                glob_matches(pattern, value),
                expected,
                "pattern {pattern:?} against {value:?}"
            );
        }
    }

    #[cfg(feature = "engine")]
    #[test]
    fn multi_byte_cases_agree_with_the_reference() {
        for &(pattern, value, expected) in BYTE_SEMANTICS_CASES {
            assert_eq!(
                reference_glob_matches(pattern, value),
                expected,
                "pattern {pattern:?} against {value:?}"
            );
        }
    }

    /// Compile, try the value, try an allocated `./` variant, else substring —
    /// the formulation [`glob_matches`] replaced, kept as an oracle so the memo
    /// and the zero-dep matcher cannot drift from `globset::Glob::new` semantics.
    ///
    /// The oracle panics on a pattern that nests about 250 alternations, where
    /// `globset`'s regex exceeds the regex parser's nesting limit; the matcher
    /// answers such a pattern, so the generators keep nesting shallow.
    #[cfg(feature = "engine")]
    fn reference_glob_matches(pattern: &str, value: &str) -> bool {
        match globset::Glob::new(pattern)
            .ok()
            .map(|glob| glob.compile_matcher())
        {
            Some(matcher) => matcher.is_match(value) || matcher.is_match(format!("./{value}")),
            None => value.contains(pattern.trim_matches('*')),
        }
    }

    #[cfg(feature = "engine")]
    fn repo_root() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("canonical repo root")
    }

    #[cfg(feature = "engine")]
    fn shipped_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("readable example directory") {
            let path = entry.expect("directory entry").path();
            if path.is_dir() {
                shipped_files(&path, out);
            } else {
                out.push(path);
            }
        }
    }

    /// Every `files` / `allow_files` pattern shipped in `examples/**/.polint.toml`,
    /// plus edge-case and invalid patterns.
    #[cfg(feature = "engine")]
    fn scope_patterns() -> Vec<String> {
        let examples = repo_root().join("examples");
        let mut paths = Vec::new();
        shipped_files(&examples, &mut paths);
        let mut patterns = vec![
            "[unclosed".to_string(),
            "src/[a-".to_string(),
            "src/[z-a]".to_string(),
            "{unbalanced".to_string(),
            "unopened}".to_string(),
            "trailing\\".to_string(),
            "**".to_string(),
            "*".to_string(),
            "**/*".to_string(),
            "**/**".to_string(),
            "**/a/**".to_string(),
            "**/vendor/**".to_string(),
            "**/go.mod".to_string(),
            "**/*.go".to_string(),
            "**/*.{ts,tsx}".to_string(),
            "src/**/a.ts".to_string(),
            "src/**/adapters/**/*.go".to_string(),
            "src/**/ports/*.go".to_string(),
            "src/**/ports/docs/**".to_string(),
            "./src/**/ports/**/*.go".to_string(),
            "src/**/*.ts".to_string(),
            "src/**/*.{ts,tsx}".to_string(),
            "./src/**/*.ts".to_string(),
            "./src/*.ts".to_string(),
            "./a.ts".to_string(),
            "src/**".to_string(),
            "src/**/*".to_string(),
            "src/*".to_string(),
            "src/*.ts".to_string(),
            "*.{ts,tsx,js}".to_string(),
            "src/**/*.{go,ts,{tsx,jsx}}".to_string(),
            "{a,}".to_string(),
            "{,}".to_string(),
            "src/[a-z]*.ts".to_string(),
            "src/[!0-9]*.go".to_string(),
            "src/[^a-c]*.go".to_string(),
            "src/[]a]*.go".to_string(),
            "src/[-a]*.go".to_string(),
            "src/[a-]*.go".to_string(),
            "src/a?b.ts".to_string(),
            "src/a\\*b.ts".to_string(),
            "a**b".to_string(),
            "a,b".to_string(),
            String::new(),
        ];
        for path in paths
            .iter()
            .filter(|path| path.file_name().is_some_and(|name| name == ".polint.toml"))
        {
            let config = std::fs::read_to_string(path).expect("readable example config");
            for line in config.lines().map(str::trim) {
                let Some((key, list)) = line.split_once('=') else {
                    continue;
                };
                if !matches!(key.trim(), "files" | "allow_files") {
                    continue;
                }
                patterns.extend(
                    list.split('"')
                        .skip(1)
                        .step_by(2)
                        .map(std::string::ToString::to_string),
                );
            }
        }
        patterns.sort();
        patterns.dedup();
        assert!(
            patterns.len() > 25,
            "no scope patterns were read from examples/**/.polint.toml"
        );
        patterns
    }

    /// Every path shipped under `examples/`, relative to its example root — the
    /// shape rules actually pass in — in both bare and `./`-prefixed form, plus
    /// synthetic edge-case paths.
    #[cfg(feature = "engine")]
    fn corpus_paths() -> Vec<String> {
        let examples = repo_root().join("examples");
        let mut paths = Vec::new();
        shipped_files(&examples, &mut paths);
        let mut values = paths
            .iter()
            .filter_map(|path| path.strip_prefix(&examples).ok())
            .filter_map(|relative| {
                relative
                    .iter()
                    .skip(1)
                    .collect::<std::path::PathBuf>()
                    .to_str()
                    .map(str::to_string)
            })
            .filter(|relative| !relative.is_empty())
            .flat_map(|relative| [format!("./{relative}"), relative])
            .collect::<Vec<_>>();
        values.extend([
            "".to_string(),
            "/".to_string(),
            "a".to_string(),
            "a/b".to_string(),
            "a/b/c".to_string(),
            "a,b".to_string(),
            "src".to_string(),
            "src/".to_string(),
            "src/.ts".to_string(),
            "src.ts".to_string(),
            "src/a.ts".to_string(),
            "src/a.tsx".to_string(),
            "src/x/y/a.ts".to_string(),
            "src/x/y/.ts".to_string(),
            "src/adapters/a.go".to_string(),
            "src/x/adapters/y/a.go".to_string(),
            "src/x/myadapters/y/a.go".to_string(),
            "src/ports/a.go".to_string(),
            "src/x/ports/a.go".to_string(),
            "src/x/ports/docs/a.md".to_string(),
            "src/x/ports/docs".to_string(),
            "vendor".to_string(),
            "vendor/a.go".to_string(),
            "a/vendor/b.go".to_string(),
            "a/myvendor/b.go".to_string(),
            "go.mod".to_string(),
            "a/go.mod".to_string(),
            "a/mygo.mod".to_string(),
            "a.ts".to_string(),
            ".ts".to_string(),
            "src/a*b.ts".to_string(),
            "src/a1b.ts".to_string(),
            "src/0foo.go".to_string(),
            "src/zfoo.go".to_string(),
            "src/]foo.go".to_string(),
            "src/-foo.go".to_string(),
            "x[unclosedy".to_string(),
        ]);
        values.sort();
        values.dedup();
        assert!(
            !values.is_empty(),
            "no corpus paths were read from examples/"
        );
        values
    }

    /// Every shipped scope pattern against every shipped corpus path. The space is
    /// small enough to sweep exhaustively, which the sampled property below cannot
    /// promise.
    #[cfg(feature = "engine")]
    #[test]
    fn every_shipped_pattern_matches_every_corpus_path_as_the_reference_does() {
        let patterns = scope_patterns();
        let values = corpus_paths();
        let mut matched = 0;
        for pattern in &patterns {
            for value in &values {
                let actual = glob_matches(pattern, value);
                assert_eq!(
                    actual,
                    reference_glob_matches(pattern, value),
                    "pattern {pattern:?} against {value:?}"
                );
                matched += usize::from(actual);
            }
        }
        assert!(
            matched > 0,
            "the sweep matched nothing, so it proves nothing about the match path"
        );
    }

    #[cfg(feature = "engine")]
    proptest! {
        #[test]
        fn borrowed_matching_agrees_with_the_reference_semantics(
            (pattern, value) in (proptest::sample::select(scope_patterns()), proptest::sample::select(corpus_paths())),
        ) {
            prop_assert_eq!(
                glob_matches(&pattern, &value),
                reference_glob_matches(&pattern, &value),
                "pattern {:?} against {:?}",
                pattern,
                value
            );
        }

        #[test]
        fn random_patterns_agree_with_the_reference_on_any_text(
            pattern in glob_text(PATTERN_PIECES, 10),
            value in glob_text(VALUE_PIECES, 8),
        ) {
            prop_assert_eq!(
                glob_matches(&pattern, &value),
                reference_glob_matches(&pattern, &value),
                "pattern {:?} against {:?}",
                pattern,
                value
            );
        }

        #[test]
        fn shipped_patterns_agree_with_the_reference_on_any_text(
            pattern in proptest::sample::select(scope_patterns()),
            value in glob_text(VALUE_PIECES, 8),
            corpus in proptest::sample::select(corpus_paths()),
            splice in glob_text(VALUE_PIECES, 3),
        ) {
            let spliced = format!("{splice}{corpus}{splice}");
            for value in [value.as_str(), spliced.as_str()] {
                prop_assert_eq!(
                    glob_matches(&pattern, value),
                    reference_glob_matches(&pattern, value),
                    "pattern {:?} against {:?}",
                    pattern,
                    value
                );
            }
        }
    }

    /// Pattern pieces: single characters (multi-byte ones included), the glob
    /// operators, and composite forms that random concatenation rarely builds.
    #[cfg(feature = "engine")]
    const PATTERN_PIECES: &[&str] = &[
        "a", "b", "/", ".", "é", "日", "\n", "?", "*", "**", "[", "]", "!", "-", "{", "}", ",",
        "\\", "**/", "/**", "[é]", "[!é]", "[a-é]", "[é-日]", "[!a-b]", "[日a]", "{a,é}", "{é,}",
        "{,日}",
    ];

    /// Value pieces: path text including multi-byte characters, a newline and
    /// the characters that are glob operators in a pattern.
    #[cfg(feature = "engine")]
    const VALUE_PIECES: &[&str] = &[
        "a", "b", "/", ".", "é", "日", "\n", "?", "*", "[", "]", "!", "-", "{", "}", ",", "\\",
    ];

    #[cfg(feature = "engine")]
    fn glob_text(
        pieces: &'static [&'static str],
        max_pieces: usize,
    ) -> impl Strategy<Value = String> {
        proptest::collection::vec(proptest::sample::select(pieces), 0..=max_pieces)
            .prop_map(|pieces| pieces.concat())
    }

    #[test]
    fn compiled_rule_scope_preserves_byte_dot_slash_invalid_and_distinct_allow_semantics() {
        for &(pattern, value, expected) in BYTE_SEMANTICS_CASES {
            let options = opts(&[pattern], &[], &[]);
            let scope = CompiledRuleScope::from_options(&options);
            assert_eq!(scope.matches_globs(value), expected);
            assert_eq!(scope.in_scope(value), expected);
            assert_eq!(scope.in_scope(value), file_in_scope(&options, value));
        }

        // Invalid glob fallback, `./` variant, empty sets, and `allow_files` vs exact `allow`.
        let small_allow = opts(
            &["./src/**/*.ts", "*[unclosed*"],
            &["**/generated/**", "src/skip-*.ts"],
            &["src/exact.ts", "src/*.ts", "./src/dot_not_exact.ts"],
        );
        let small_scope = CompiledRuleScope::from_options(&small_allow);

        let large_allow_entries: Vec<String> = (0..16)
            .map(|i| format!("src/allowed_{i}.ts"))
            .chain(std::iter::once("src/exact.ts".to_string()))
            .collect();
        let large_allow = RuleOptions {
            files: small_allow.files.clone(),
            allow_files: small_allow.allow_files.clone(),
            allow: large_allow_entries,
            ..RuleOptions::default()
        };
        let large_scope = CompiledRuleScope::from_options(&large_allow);
        let empty_scope = CompiledRuleScope::from_options(&opts(&[], &[], &[]));

        let sample_paths = [
            "src/a.ts",
            "src/exact.ts",
            "src/*.ts",
            "src/dot_not_exact.ts",
            "./src/dot_not_exact.ts",
            "src/generated/out.ts",
            "src/skip-one.ts",
            "src/allowed_0.ts",
            "src/allowed_15.ts",
            "other/x[unclosedy",
            "other/plain.ts",
            "",
        ];

        for path in sample_paths {
            assert_eq!(
                small_scope.in_scope(path),
                file_in_scope(&small_allow, path)
            );
            assert_eq!(
                small_scope.matches_globs(path),
                file_matches_globs(&small_allow, path)
            );
            assert_eq!(
                large_scope.in_scope(path),
                file_in_scope(&large_allow, path)
            );
            assert_eq!(
                large_scope.matches_globs(path),
                file_matches_globs(&large_allow, path)
            );
            assert!(empty_scope.in_scope(path));
            assert!(empty_scope.matches_globs(path));
        }

        // `allow` is exact string equality (must not treat globs or `./` variants as wildcards).
        assert!(small_scope.in_scope("src/a.ts"));
        assert!(!small_scope.in_scope("src/*.ts"));
        assert!(small_scope.in_scope("src/dot_not_exact.ts"));
        assert!(!small_scope.in_scope("./src/dot_not_exact.ts"));
        assert!(!small_scope.in_scope("src/exact.ts"));
        assert!(small_scope.matches_globs("src/exact.ts"));
        assert!(!small_scope.matches_globs("src/skip-one.ts"));
        assert!(!large_scope.in_scope("src/allowed_11.ts"));
        assert!(large_scope.matches_globs("src/allowed_11.ts"));
    }

    #[test]
    fn compiled_rule_scope_isolates_differing_configs_across_reused_threads() {
        let configs = vec![
            opts(
                &["src/[a-m]?*.ts", "./packages/**/*.tsx"],
                &["**/generated/**"],
                &["src/alpha.ts"],
            ),
            opts(
                &["src/[n-z]?*.ts", "[broken"],
                &["**/*.test.ts"],
                &[
                    "src/n0.ts",
                    "src/n1.ts",
                    "src/n2.ts",
                    "src/n3.ts",
                    "src/n4.ts",
                    "src/n5.ts",
                    "src/n6.ts",
                    "src/n7.ts",
                    "src/n8.ts",
                    "src/omega.ts",
                ],
            ),
            opts(&[], &["vendor/**"], &["README.md"]),
        ];
        let compiled: Vec<CompiledRuleScope> = configs
            .iter()
            .map(CompiledRuleScope::from_options)
            .collect();
        let paths = vec![
            "src/alpha.ts",
            "src/beta.ts",
            "src/omega.ts",
            "src/zeta.ts",
            "src/zeta.test.ts",
            "src/generated/a.ts",
            "packages/ui/Button.tsx",
            "vendor/pkg/a.ts",
            "README.md",
            "has[broken_part",
            "src/éa.ts",
        ];

        // Interleave differing scopes and free API calls on reused worker threads.
        std::thread::scope(|scope| {
            let configs_ref = &configs;
            let compiled_ref = &compiled;
            let paths_ref = &paths;
            for worker in 0..4 {
                scope.spawn(move || {
                    for round in 0..8 {
                        let idx = (worker + round) % configs_ref.len();
                        let opts = &configs_ref[idx];
                        let compiled_scope = &compiled_ref[idx];
                        for &path in paths_ref {
                            assert_eq!(compiled_scope.in_scope(path), file_in_scope(opts, path));
                            assert_eq!(
                                compiled_scope.matches_globs(path),
                                file_matches_globs(opts, path)
                            );
                        }
                    }
                });
            }
        });
    }

    #[cfg(feature = "engine")]
    #[test]
    fn compiled_rule_scope_matches_free_api_across_every_shipped_pattern_and_path() {
        let patterns = scope_patterns();
        let values = corpus_paths();
        for pattern in &patterns {
            let options = opts(&[pattern.as_str()], &[], &[]);
            let compiled = CompiledRuleScope::from_options(&options);
            for value in &values {
                assert_eq!(
                    compiled.matches_globs(value),
                    file_matches_globs(&options, value)
                );
            }
        }
    }
}
