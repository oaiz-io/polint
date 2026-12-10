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
use foldhash::HashMap;
use std::cell::RefCell;
use std::sync::{OnceLock, RwLock};

/// Process-wide memo of compiled glob matchers, keyed by pattern text.
///
/// Rules call [`file_in_scope`] once per fact row (every file, function, and
/// literal they inspect). The cache is bounded by the number of distinct
/// patterns in `.polint.toml`. Invalid patterns memoize as `None` so the
/// substring fallback stays cheap too.
fn matcher_cache() -> &'static RwLock<HashMap<String, Option<CompiledGlob>>> {
    static CACHE: OnceLock<RwLock<HashMap<String, Option<CompiledGlob>>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::default()))
}

#[derive(Default)]
struct MatchScratch {
    dot_slash: String,
    curr: Vec<usize>,
    next: Vec<usize>,
    stack: Vec<usize>,
    seen: Vec<u32>,
    gen_id: u32,
}

thread_local! {
    /// Per-thread scratch buffers for `./`-prefixed candidates and NFA state
    /// sets so repeated matches allocate nothing.
    static MATCH_SCRATCH: RefCell<MatchScratch> = RefCell::new(MatchScratch::default());
}

/// Match `value` against a single glob `pattern`.
///
/// Falls back to substring matching if the pattern is not a valid glob; this preserves
/// permissive `.polint.toml` semantics where users sometimes write plain prefixes.
/// The `./` prefix variant is also tried so configs that include or omit a leading
/// `./` behave identically.
#[must_use]
pub fn glob_matches(pattern: &str, value: &str) -> bool {
    let cache = matcher_cache();
    if let Ok(read) = cache.read()
        && let Some(cached) = read.get(pattern)
    {
        return matches_memoized(cached.as_ref(), pattern, value);
    }
    let compiled = CompiledGlob::compile(pattern);
    let Ok(mut write) = cache.write() else {
        return matches_memoized(compiled.as_ref(), pattern, value);
    };
    let cached = write.entry(pattern.to_string()).or_insert(compiled);
    matches_memoized(cached.as_ref(), pattern, value)
}

/// Decide a single match from a memo entry: `Some` is a compiled matcher tried
/// against `value` and its `./`-prefixed variant, `None` is a pattern that failed
/// to compile and falls back to a substring test.
fn matches_memoized(matcher: Option<&CompiledGlob>, pattern: &str, value: &str) -> bool {
    match matcher {
        Some(matcher) => MATCH_SCRATCH.with_borrow_mut(|scratch| {
            if matcher.is_match(value, scratch) {
                return true;
            }
            scratch.dot_slash.clear();
            scratch.dot_slash.push_str("./");
            scratch.dot_slash.push_str(value);
            // Borrow `dot_slash` separately by swapping out temporarily would
            // complicate lifetimes; pass a stack copy for short paths or swap.
            let candidate = std::mem::take(&mut scratch.dot_slash);
            let matched = matcher.is_match(&candidate, scratch);
            scratch.dot_slash = candidate;
            matched
        }),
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

#[derive(Debug, Clone)]
enum NfaInst {
    Char(char),
    Any,
    Class(usize),
    Split(usize, usize),
    Jump(usize),
    Match,
}

#[derive(Debug, Clone)]
struct CharClass {
    negated: bool,
    ranges: Vec<(char, char)>,
}

impl CharClass {
    #[inline]
    fn matches(&self, ch: char) -> bool {
        let hit = self.ranges.iter().any(|&(lo, hi)| ch >= lo && ch <= hi);
        if self.negated { !hit } else { hit }
    }
}

#[derive(Debug, Clone)]
enum CompiledGlob {
    AnyMatch,
    Exact(String),
    Prefix(String),
    Suffix(String),
    Nfa {
        insts: Vec<NfaInst>,
        classes: Vec<CharClass>,
    },
}

impl CompiledGlob {
    fn compile(pattern: &str) -> Option<Self> {
        let tokens = parse_glob_tokens(pattern)?;
        // Special case matching `globset`: a standalone `**` (or `**/**`)
        // matches every path.
        if matches!(
            tokens.as_slice(),
            [GlobToken::RecursivePrefix] | [GlobToken::ZeroOrMore]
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
        if tokens
            .iter()
            .all(|tok| matches!(tok, GlobToken::Literal(_)))
        {
            let literal: String = tokens
                .iter()
                .map(|tok| match *tok {
                    GlobToken::Literal(c) => c,
                    _ => unreachable!(),
                })
                .collect();
            return Some(Self::Exact(literal));
        }
        // Pure `prefix*` or `prefix/**` (matches any string with that prefix).
        if let Some((last, head)) = tokens.split_last()
            && head.iter().all(|tok| matches!(tok, GlobToken::Literal(_)))
        {
            match last {
                GlobToken::ZeroOrMore => {
                    let mut prefix: String = head
                        .iter()
                        .map(|tok| match *tok {
                            GlobToken::Literal(c) => c,
                            _ => unreachable!(),
                        })
                        .collect();
                    if !prefix.is_empty() {
                        prefix.shrink_to_fit();
                        return Some(Self::Prefix(prefix));
                    }
                }
                GlobToken::RecursiveSuffix => {
                    let mut prefix: String = head
                        .iter()
                        .map(|tok| match *tok {
                            GlobToken::Literal(c) => c,
                            _ => unreachable!(),
                        })
                        .collect();
                    prefix.push('/');
                    return Some(Self::Prefix(prefix));
                }
                _ => {}
            }
        }
        // Pure `*suffix` (since `literal_separator` is false, `*` matches `.*`).
        if let Some((GlobToken::ZeroOrMore, tail)) = tokens.split_first()
            && !tail.is_empty()
            && tail.iter().all(|tok| matches!(tok, GlobToken::Literal(_)))
        {
            let suffix: String = tail
                .iter()
                .map(|tok| match *tok {
                    GlobToken::Literal(c) => c,
                    _ => unreachable!(),
                })
                .collect();
            return Some(Self::Suffix(suffix));
        }
        None
    }

    fn is_match(&self, value: &str, scratch: &mut MatchScratch) -> bool {
        #[cfg(windows)]
        let owned;
        #[cfg(windows)]
        let value = if value.contains('\\') {
            owned = value.replace('\\', "/");
            owned.as_str()
        } else {
            value
        };

        match self {
            Self::AnyMatch => true,
            Self::Exact(literal) => value == literal,
            Self::Prefix(prefix) => value.starts_with(prefix.as_str()),
            Self::Suffix(suffix) => value.ends_with(suffix.as_str()),
            Self::Nfa { insts, classes } => run_nfa(insts, classes, value, scratch),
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

fn compile_tokens(tokens: &[GlobToken], insts: &mut Vec<NfaInst>, classes: &mut Vec<CharClass>) {
    for tok in tokens {
        match tok {
            GlobToken::Literal(c) => insts.push(NfaInst::Char(*c)),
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
                insts.push(NfaInst::Char('/'));
                let j1 = insts.len();
                insts.push(NfaInst::Jump(0));
                // Branch 2: `.*/`
                let b2 = insts.len();
                emit_any_star(insts);
                insts.push(NfaInst::Char('/'));
                let end = insts.len();
                insts[split_pc] = NfaInst::Split(b1, b2);
                insts[opt_slash] = NfaInst::Split(opt_slash + 1, end);
                insts[j1] = NfaInst::Jump(end);
            }
            GlobToken::RecursiveSuffix => {
                // `/.*`
                insts.push(NfaInst::Char('/'));
                emit_any_star(insts);
            }
            GlobToken::RecursiveZeroOrMore => {
                // `(?:/|/.*/)` == `/` followed by optional `.*/`
                insts.push(NfaInst::Char('/'));
                let split_pc = insts.len();
                insts.push(NfaInst::Split(0, 0));
                let loop_start = insts.len();
                emit_any_star(insts);
                insts.push(NfaInst::Char('/'));
                let end = insts.len();
                insts[split_pc] = NfaInst::Split(end, loop_start);
            }
            GlobToken::Class { negated, ranges } => {
                let idx = classes.len();
                classes.push(CharClass {
                    negated: *negated,
                    ranges: ranges.clone(),
                });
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
    classes: &[CharClass],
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

    for ch in value.chars() {
        if scratch.curr.is_empty() {
            return false;
        }
        let gen_id = next_gen(scratch, insts.len());
        scratch.next.clear();
        for i in 0..scratch.curr.len() {
            let pc = scratch.curr[i];
            let matched = match insts[pc] {
                NfaInst::Char(expected) => ch == expected,
                NfaInst::Any => true,
                NfaInst::Class(idx) => classes[idx].matches(ch),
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
    (options.files.is_empty()
        || options
            .files
            .iter()
            .any(|pattern| glob_matches(pattern, file)))
        && !options
            .allow_files
            .iter()
            .any(|pattern| glob_matches(pattern, file))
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

    /// Compile, try the value, try an allocated `./` variant, else substring —
    /// the formulation [`glob_matches`] replaced, kept as an oracle so the memo
    /// and the zero-dep matcher cannot drift from `globset::Glob::new` semantics.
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
            "src/**/a.ts".to_string(),
            "src/**".to_string(),
            "src/*".to_string(),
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
            "src/a.ts".to_string(),
            "src/x/y/a.ts".to_string(),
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
    }
}
