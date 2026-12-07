//! Parallel, zero-allocation fzf-style fuzzy search engine ported from
//! `internal/search/fuzzy.go`.

use crate::backend::tree::ScanTree;
use rayon::prelude::*;
use std::cmp::Ordering;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchKind {
    #[default]
    All,
    Folders,
    Images,
    Videos,
    Audio,
    Documents,
    Archives,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchSort {
    #[default]
    BestMatch,
    Largest,
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub id: usize,
    pub parent_id: usize,
    pub name: String,
    pub full_path: String,
    pub size: u64,
    pub is_dir: bool,
    pub score: i32,
}

#[derive(Debug, Clone, Default)]
pub struct SearchResult {
    pub hits: Vec<SearchHit>,
    pub total_matched: usize,
    pub top_extensions: Vec<(String, u64)>,
}

const SCORE_MATCH: i32 = 16;
const SCORE_GAP_START: i32 = -3;
const SCORE_GAP_EXTEND: i32 = -1;
const BONUS_BOUNDARY: i32 = 8;
const BONUS_CAMEL: i32 = 7;
const BONUS_START: i32 = 10;
const BONUS_CONSECUTIVE: i32 = 5;
const BONUS_EXACT: i32 = 24;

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

#[inline]
fn bonus_at(nb: &[u8], i: usize) -> i32 {
    if i == 0 {
        return BONUS_START;
    }
    let prev = nb[i - 1];
    let cur = nb[i];
    if is_separator(prev) {
        return BONUS_BOUNDARY;
    }
    if prev.is_ascii_lowercase() && cur.is_ascii_uppercase() {
        return BONUS_CAMEL;
    }
    if cur.is_ascii_digit() && !prev.is_ascii_digit() {
        return BONUS_CAMEL;
    }
    0
}

#[inline]
fn find_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> Option<usize> {
    let m = needle_lower.len();
    if m == 0 {
        return Some(0);
    }
    if m > haystack.len() {
        return None;
    }
    let first = needle_lower[0];
    let limit = haystack.len() - m;
    let mut i = 0;
    while i <= limit {
        if haystack[i].to_ascii_lowercase() == first {
            let mut k = 1;
            while k < m && haystack[i + k].to_ascii_lowercase() == needle_lower[k] {
                k += 1;
            }
            if k == m {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

#[inline]
pub fn match_token(name: &str, tok_lower: &str) -> Option<i32> {
    let nb = name.as_bytes();
    let tb = tok_lower.as_bytes();
    let (n, m) = (nb.len(), tb.len());
    if m == 0 {
        return Some(0);
    }
    if m > n {
        return None;
    }

    // Fast zero-allocation exact substring check.
    if let Some(pos) = find_ascii_ci(nb, tb) {
        let mut score = BONUS_EXACT
            + (m as i32) * SCORE_MATCH
            + (m.saturating_sub(1) as i32) * BONUS_CONSECUTIVE
            + bonus_at(nb, pos) * 2;
        if pos == 0 && m == n {
            score += 32;
        }
        return Some(score);
    }

    // Forward pass: earliest end.
    let mut pi = 0usize;
    let mut end = None;
    for i in 0..n {
        if nb[i].to_ascii_lowercase() == tb[pi] {
            pi += 1;
            if pi == m {
                end = Some(i + 1);
                break;
            }
        }
    }
    let end = end?;

    // Backward pass: tightest window.
    let mut start = 0usize;
    pi = m - 1;
    for i in (0..end).rev() {
        if nb[i].to_ascii_lowercase() == tb[pi] {
            if pi == 0 {
                start = i;
                break;
            }
            pi -= 1;
        }
    }

    // Score forward inside [start..end).
    let mut score = 0i32;
    let mut prev_match: Option<usize> = None;
    pi = 0;
    for i in start..end {
        if nb[i].to_ascii_lowercase() == tb[pi] {
            score += SCORE_MATCH + bonus_at(nb, i);
            if let Some(pm) = prev_match {
                if i == pm + 1 {
                    score += BONUS_CONSECUTIVE;
                } else {
                    score += SCORE_GAP_START + ((i - pm - 2) as i32) * SCORE_GAP_EXTEND;
                }
            }
            prev_match = Some(i);
            pi += 1;
            if pi == m {
                break;
            }
        }
    }
    Some(score)
}

#[inline]
pub fn match_query(name: &str, tokens: &[String]) -> Option<i32> {
    let mut total = 0;
    for tok in tokens {
        total += match_token(name, tok)?;
    }
    Some(total)
}

#[inline]
fn ext_slice(name: &str) -> &str {
    let b = name.as_bytes();
    if let Some(i) = b.iter().rposition(|&c| c == b'.') {
        if i > 0 && b.len() - i <= 12 {
            return &name[i + 1..];
        }
    }
    ""
}

#[inline]
fn matches_ext_list(ext: &str, list: &[&str]) -> bool {
    list.iter().any(|&e| ext.eq_ignore_ascii_case(e))
}

#[inline]
pub fn matches_kind(is_dir: bool, ext: &str, kind: SearchKind) -> bool {
    match kind {
        SearchKind::All => true,
        SearchKind::Folders => is_dir,
        SearchKind::Images => {
            !is_dir
                && matches_ext_list(
                    ext,
                    &[
                        "png", "jpg", "jpeg", "gif", "webp", "bmp", "svg", "ico", "tif", "tiff",
                        "heic", "avif", "psd", "raw",
                    ],
                )
        }
        SearchKind::Videos => {
            !is_dir
                && matches_ext_list(
                    ext,
                    &[
                        "mp4", "mkv", "mov", "avi", "wmv", "webm", "flv", "m4v", "mpg", "mpeg",
                        "ts",
                    ],
                )
        }
        SearchKind::Audio => {
            !is_dir
                && matches_ext_list(
                    ext,
                    &["mp3", "wav", "flac", "aac", "ogg", "m4a", "wma", "opus", "aiff"],
                )
        }
        SearchKind::Documents => {
            !is_dir
                && matches_ext_list(
                    ext,
                    &[
                        "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "md", "rtf",
                        "csv", "json", "xml", "html", "epub",
                    ],
                )
        }
        SearchKind::Archives => {
            !is_dir
                && matches_ext_list(
                    ext,
                    &[
                        "zip", "7z", "rar", "tar", "gz", "bz2", "xz", "zst", "iso", "cab", "dmg",
                    ],
                )
        }
    }
}

#[derive(Clone, Copy)]
struct Candidate {
    score: i32,
    size: u64,
    id: usize,
}

pub fn search_tree(
    tree: &ScanTree,
    query: &str,
    kind: SearchKind,
    ext_filter: &str,
    sort: SearchSort,
    limit: usize,
) -> SearchResult {
    let tokens: Vec<String> = query
        .split_whitespace()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let ext_f = ext_filter.trim().trim_start_matches('.');
    let root_id = tree.root;
    let by_size = tokens.is_empty() || sort == SearchSort::Largest;

    // Parallel scan across all CPU cores collecting lightweight 16-byte candidates (zero String clones).
    let mut candidates: Vec<Candidate> = tree
        .nodes
        .par_chunks(2048)
        .flat_map_iter(|chunk| {
            let tokens = &tokens;
            chunk.iter().filter_map(move |node| {
                if node.deleted || node.id == root_id {
                    return None;
                }
                if kind != SearchKind::All || !ext_f.is_empty() {
                    let ext = if node.is_dir { "" } else { ext_slice(&node.name) };
                    if !matches_kind(node.is_dir, ext, kind) {
                        return None;
                    }
                    if !ext_f.is_empty() && !ext.eq_ignore_ascii_case(ext_f) {
                        return None;
                    }
                }
                let score = if tokens.is_empty() {
                    0
                } else {
                    match_query(&node.name, tokens)?
                };
                Some(Candidate {
                    score,
                    size: node.size,
                    id: node.id,
                })
            })
        })
        .collect();

    let total_matched = candidates.len();
    let cmp = |a: &Candidate, b: &Candidate| -> Ordering {
        if by_size {
            b.size
                .cmp(&a.size)
                .then_with(|| tree.nodes[a.id].name.cmp(&tree.nodes[b.id].name))
        } else {
            b.score
                .cmp(&a.score)
                .then_with(|| b.size.cmp(&a.size))
                .then_with(|| tree.nodes[a.id].name.cmp(&tree.nodes[b.id].name))
        }
    };

    if candidates.len() > limit && limit > 0 {
        candidates.select_nth_unstable_by(limit, cmp);
        candidates.truncate(limit);
    }
    candidates.sort_unstable_by(cmp);

    let mut ext_totals: HashMap<String, u64> = HashMap::new();
    let hits: Vec<SearchHit> = candidates
        .into_iter()
        .map(|c| {
            let node = &tree.nodes[c.id];
            if !node.is_dir {
                let ext = ext_slice(&node.name);
                if !ext.is_empty() {
                    *ext_totals.entry(ext.to_ascii_lowercase()).or_insert(0) += node.size;
                }
            }
            SearchHit {
                id: node.id,
                parent_id: node.parent.unwrap_or(root_id),
                name: node.name.clone(),
                full_path: node.full_path.clone(),
                size: node.size,
                is_dir: node.is_dir,
                score: c.score,
            }
        })
        .collect();

    let mut top_extensions: Vec<(String, u64)> = ext_totals.into_iter().collect();
    top_extensions.sort_by(|a, b| b.1.cmp(&a.1));
    top_extensions.truncate(20);

    SearchResult {
        hits,
        total_matched,
        top_extensions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_matches_camel_case_and_ranks_exact_higher() {
        let s1 = match_token("pnpmPkgJson.ts", "pkgjsn").unwrap();
        let s2 = match_token("package.json", "package").unwrap();
        assert!(s2 > s1);
        assert!(match_token("hello.txt", "xyz").is_none());
    }
}
