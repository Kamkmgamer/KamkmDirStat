//! fzf-style fuzzy matching of names. Port of `internal/search/fuzzy.go`.
//!
//! The letters of each query word must appear in order. Matches that are consecutive or
//! start words rank first, and an exact occurrence of the whole word ranks above a
//! scattered one. Every word of the query must match. Matching works on bytes; names with
//! letters outside ASCII are lowered with Unicode simple case mapping first, as Go's
//! `bytes.ToLower` does.

// The UI moves to this API in a later round; until then parts of it are only used by tests.
#![allow(dead_code)]

/// One word of the query, in lower case. Every word must match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub(crate) b: Vec<u8>,
    /// Has bytes outside ASCII.
    pub(crate) wide: bool,
}

/// Lowers `s` one character at a time with simple case mapping, like Go's
/// `strings.ToLower` (a character whose full lower case is several characters, such as
/// 'İ', keeps only the first, as Go's `unicode.ToLower` does).
pub fn go_lower(s: &str) -> String {
    if s.is_ascii() {
        return s.to_ascii_lowercase();
    }
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        out.push(c.to_lowercase().next().unwrap_or(c));
    }
    out
}

/// Appends `name` lowered as `go_lower` does to `dst`. Bytes that are not UTF-8 are kept.
pub(crate) fn append_lower(dst: &mut Vec<u8>, name: &[u8]) {
    let mut rest = name;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(s) => {
                push_lower(dst, s);
                return;
            }
            Err(e) => {
                let (good, bad) = rest.split_at(e.valid_up_to());
                push_lower(dst, std::str::from_utf8(good).unwrap_or(""));
                let skip = e.error_len().unwrap_or(bad.len()).max(1).min(bad.len());
                dst.extend_from_slice(&bad[..skip]);
                rest = &bad[skip..];
            }
        }
    }
}

fn push_lower(dst: &mut Vec<u8>, s: &str) {
    let mut buf = [0u8; 4];
    for c in s.chars() {
        if c.is_ascii() {
            dst.push((c as u8).to_ascii_lowercase());
        } else {
            let l = c.to_lowercase().next().unwrap_or(c);
            dst.extend_from_slice(l.encode_utf8(&mut buf).as_bytes());
        }
    }
}

/// Splits a query into lower-case words.
pub fn parse_tokens(text: &str) -> Vec<Token> {
    go_lower(text)
        .split_whitespace()
        .map(|w| Token {
            b: w.as_bytes().to_vec(),
            wide: !w.is_ascii(),
        })
        .collect()
}

// Scores, close to fzf's: each matched character earns SCORE_MATCH, gaps cost, and
// characters that start a word or continue a run earn bonuses.
const SCORE_MATCH: i32 = 16;
const SCORE_GAP_START: i32 = -3;
const SCORE_GAP_EXTEND: i32 = -1;
const BONUS_BOUNDARY: i32 = 8; // after a separator such as a space, dot or dash
const BONUS_CAMEL: i32 = 7; // an upper case letter after a lower case one, or a digit after a letter
const BONUS_START: i32 = 10;
const BONUS_CONSECUTIVE: i32 = 5;
const BONUS_EXACT: i32 = 24; // the word appears as written

/// Scores every token against one name and adds their scores. `s` is `name`, or `name` in
/// lower case when a token has letters outside ASCII. With `pos`, the matched byte offsets
/// are appended to it.
pub(crate) fn match_all(
    name: &[u8],
    s: &[u8],
    toks: &[Token],
    mut pos: Option<&mut Vec<usize>>,
) -> Option<i32> {
    let mut total = 0;
    for t in toks {
        total += match_token(name, s, &t.b, pos.as_deref_mut())?;
    }
    Some(total)
}

#[inline]
fn lower_ascii(c: u8) -> u8 {
    if c.wrapping_sub(b'A') < 26 { c + (b'a' - b'A') } else { c }
}

#[inline]
fn is_separator(c: u8) -> bool {
    matches!(
        c,
        b' ' | b'_'
            | b'-'
            | b'.'
            | b'('
            | b')'
            | b'['
            | b']'
            | b'{'
            | b'}'
            | b'/'
            | b'\\'
            | b','
            | b'+'
            | b'&'
            | b'\''
            | b'~'
            | b'@'
            | b'#'
            | b'='
    )
}

/// The bonus for matching the character at `i` of `s`. `name` supplies letter case for
/// camel case words when it lines up with `s`.
#[inline]
fn bonus_at(name: &[u8], s: &[u8], i: usize) -> i32 {
    if i == 0 {
        return BONUS_START;
    }
    let (prev, cur) = (s[i - 1], s[i]);
    if is_separator(prev) {
        return BONUS_BOUNDARY;
    }
    if name.len() == s.len() {
        let (p, c) = (name[i - 1], name[i]);
        if p.wrapping_sub(b'a') < 26 && c.wrapping_sub(b'A') < 26 {
            return BONUS_CAMEL;
        }
    }
    if cur.wrapping_sub(b'0') < 10 && prev.wrapping_sub(b'0') >= 10 {
        return BONUS_CAMEL;
    }
    0
}

/// Finds `tok`'s letters in order in `s`. It first finds the shortest window that ends at
/// the earliest possible place, as fzf's fast algorithm does, then prefers an exact
/// occurrence of the whole word when there is one.
pub(crate) fn match_token(
    name: &[u8],
    s: &[u8],
    tok: &[u8],
    pos: Option<&mut Vec<usize>>,
) -> Option<i32> {
    let (n, m) = (s.len(), tok.len());
    if m == 0 {
        return Some(0);
    }
    if m > n {
        return None;
    }
    let mut pi = 0;
    let mut end = None;
    for (i, &c) in s.iter().enumerate() {
        if lower_ascii(c) == tok[pi] {
            pi += 1;
            if pi == m {
                end = Some(i + 1);
                break;
            }
        }
    }
    let end = end?;
    let mut start = 0;
    let mut pi = m as isize - 1;
    for i in (0..end).rev() {
        if lower_ascii(s[i]) == tok[pi as usize] {
            pi -= 1;
            if pi < 0 {
                start = i;
                break;
            }
        }
    }
    let mut best = score_window(name, s, tok, start, end, None);
    let mut best_at: Option<usize> = None;
    // An exact occurrence, preferring one at a word start, usually beats a scattered match.
    let mut i = start;
    while i + m <= n {
        if lower_ascii(s[i]) == tok[0] && has_at(s, tok, i) {
            let score = score_window(name, s, tok, i, i + m, None) + BONUS_EXACT;
            if score > best {
                best = score;
                best_at = Some(i);
            }
            if bonus_at(name, s, i) > 0 {
                break;
            }
        }
        i += 1;
    }
    if let Some(pos) = pos {
        match best_at {
            Some(at) => pos.extend(at..at + m),
            None => {
                score_window(name, s, tok, start, end, Some(pos));
            }
        }
    }
    Some(best)
}

#[inline]
fn has_at(s: &[u8], tok: &[u8], i: usize) -> bool {
    (1..tok.len()).all(|k| lower_ascii(s[i + k]) == tok[k])
}

/// Matches `tok` from the left of `s[start..end]` and scores it.
fn score_window(
    name: &[u8],
    s: &[u8],
    tok: &[u8],
    start: usize,
    end: usize,
    mut pos: Option<&mut Vec<usize>>,
) -> i32 {
    let mut score = 0;
    let mut pi = 0;
    let mut last: Option<usize> = None;
    let mut i = start;
    while i < end && pi < tok.len() {
        if lower_ascii(s[i]) != tok[pi] {
            i += 1;
            continue;
        }
        let mut b = bonus_at(name, s, i);
        if pi == 0 {
            b *= 2;
        }
        if let Some(l) = last {
            let gap = i - l - 1;
            if gap > 0 {
                score += SCORE_GAP_START + SCORE_GAP_EXTEND * (gap as i32 - 1);
            } else {
                b = b.max(BONUS_CONSECUTIVE);
            }
        }
        score += SCORE_MATCH + b;
        if let Some(p) = pos.as_deref_mut() {
            p.push(i);
        }
        last = Some(i);
        pi += 1;
        i += 1;
    }
    score
}

/// Width in bytes of the UTF-8 sequence at the start of `b`, or 1 for a byte that does not
/// start a valid sequence (as Go's `utf8.DecodeRune` reports).
fn rune_width(b: &[u8]) -> usize {
    let w = match b[0] {
        0x00..=0x7F => return 1,
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return 1,
    };
    if b.len() >= w && std::str::from_utf8(&b[..w]).is_ok() { w } else { 1 }
}

/// The matched characters of `name` for the hit list, counted in Unicode code points.
pub fn match_positions(name: &[u8], toks: &[Token]) -> Vec<usize> {
    let lowered;
    let mut s = name;
    if toks.iter().any(|t| t.wide) {
        let mut l = Vec::with_capacity(name.len());
        append_lower(&mut l, name);
        if l.len() != name.len() {
            return Vec::new(); // lower case changed the length, so offsets would not line up
        }
        lowered = l;
        s = &lowered;
    }
    let mut pos = Vec::new();
    if match_all(name, s, toks, Some(&mut pos)).is_none() || pos.is_empty() {
        return Vec::new();
    }
    pos.sort_unstable();
    pos.dedup();
    let mut out = Vec::with_capacity(pos.len());
    let (mut i, mut r, mut j) = (0, 0, 0);
    while i < name.len() && j < pos.len() {
        let w = rune_width(&name[i..]);
        while j < pos.len() && pos[j] < i + w {
            if pos[j] >= i && out.last() != Some(&r) {
                out.push(r);
            }
            j += 1;
        }
        i += w;
        r += 1;
    }
    out
}

/// Scores one name against a query (every word must match). Returns `None` when it does
/// not match. A convenience for callers that match single names.
pub fn score(name: &str, toks: &[Token]) -> Option<i32> {
    let nb = name.as_bytes();
    if toks.iter().any(|t| t.wide) && !name.is_ascii() {
        let mut l = Vec::with_capacity(nb.len());
        append_lower(&mut l, nb);
        return match_all(nb, &l, toks, None);
    }
    match_all(nb, nb, toks, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sc(name: &str, q: &str) -> Option<i32> {
        score(name, &parse_tokens(q))
    }

    #[test]
    fn letters_in_order() {
        assert!(sc("HolidayPlanner.go", "hp").is_some());
        assert!(sc("HolidayPlanner.go", "ph").is_none());
        assert!(sc("report.pdf", "holiday").is_none());
        assert!(sc("abc", "abcd").is_none());
        assert_eq!(sc("anything", ""), Some(0));
    }

    #[test]
    fn whole_words_and_word_starts_rank_first() {
        // An exact word beats a scattered match of the same letters.
        assert!(sc("holiday", "holiday").unwrap() > sc("Hollow Knight day", "holiday").unwrap());
        // A word start beats a match in the middle of a word.
        assert!(sc("my-report", "rep").unwrap() > sc("prepare", "rep").unwrap());
        // Camel case initials earn bonuses.
        assert!(sc("HolidayPlanner", "hp").unwrap() > sc("ahelp", "hp").unwrap());
    }

    #[test]
    fn every_word_must_match() {
        assert!(sc("holiday-notes.txt", "holiday txt").is_some());
        assert!(sc("Holiday 2024.mp4", "holiday txt").is_none());
    }

    #[test]
    fn unicode_case_folding_and_positions() {
        let toks = parse_tokens("är");
        assert!(score("Ölbild ÄRGER.png", &toks).is_some());
        assert_eq!(match_positions("Ölbild ÄRGER.png".as_bytes(), &toks), vec![7, 8]);
        let toks = parse_tokens("ées");
        assert_eq!(match_positions("données.txt".as_bytes(), &toks), vec![4, 5, 6]);
        let toks = parse_tokens("donn");
        assert_eq!(match_positions("données.txt".as_bytes(), &toks), vec![0, 1, 2, 3]);
        assert_eq!(go_lower("İSTANBUL Σ"), "istanbul σ");
    }

    #[test]
    fn positions_prefer_exact_word() {
        let toks = parse_tokens("img");
        assert_eq!(match_positions(b"IMG_0001.JPG", &toks), vec![0, 1, 2]);
        let toks = parse_tokens("hp");
        assert_eq!(match_positions(b"HolidayPlanner.go", &toks), vec![0, 7]);
    }

    #[test]
    fn invalid_utf8_is_kept() {
        let mut out = Vec::new();
        append_lower(&mut out, b"A\xffB");
        assert_eq!(out, b"a\xffb");
    }
}
