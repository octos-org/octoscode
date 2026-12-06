//! Fast subsequence fuzzy matcher for `@` file picker, `Ctrl+P` command
//! palette, and `Ctrl+R` reverse history search.

/// Result of a successful fuzzy match, including the match quality score
/// (higher is better) and the matched character indices in `candidate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzyMatch {
    pub score: i32,
    pub indices: Vec<usize>,
}

/// Score `query` as a case-insensitive subsequence of `candidate`.
///
/// Rewards:
/// - Consecutive character runs (+16 per consecutive char)
/// - Word/path-boundary hits (`/` `_` `-` `.` ` ` or camelCase transition: +14)
/// - Start of string (+12) and basename matches (+10)
/// - Exact-case match (+2)
/// - Shorter candidate tie-breaker
pub fn fuzzy_match(query: &str, candidate: &str) -> Option<FuzzyMatch> {
    let query = query.trim();
    if query.is_empty() {
        return Some(FuzzyMatch {
            score: 0,
            indices: Vec::new(),
        });
    }
    let q_chars: Vec<char> = query.chars().collect();
    let c_chars: Vec<char> = candidate.chars().collect();
    if q_chars.len() > c_chars.len() {
        return None;
    }

    let basename_start = candidate
        .rfind('/')
        .map(|byte_idx| candidate[..byte_idx + 1].chars().count())
        .unwrap_or(0);

    let mut indices = Vec::with_capacity(q_chars.len());
    let mut score: i32 = 0;
    let mut qi = 0usize;
    let mut prev_match: Option<usize> = None;

    for (ci, &ch) in c_chars.iter().enumerate() {
        if qi >= q_chars.len() {
            break;
        }
        let qch = q_chars[qi];
        if ch.eq_ignore_ascii_case(&qch) || ch.to_lowercase().eq(qch.to_lowercase()) {
            indices.push(ci);
            score += 10;
            if ch == qch {
                score += 2;
            }
            if ci == 0 {
                score += 12;
            } else {
                let prev = c_chars[ci - 1];
                let is_sep = matches!(prev, '/' | '\\' | '_' | '-' | '.' | ' ' | ':');
                let is_camel = prev.is_lowercase() && ch.is_uppercase();
                if is_sep || is_camel {
                    score += 14;
                }
            }
            if ci >= basename_start {
                score += 6;
            }
            if let Some(pm) = prev_match {
                if ci == pm + 1 {
                    score += 16;
                } else {
                    // Penalize gaps between matched characters so compact hits beat sprawling paths.
                    score -= (((ci - pm - 1) * 2).min(24)) as i32;
                }
            }
            prev_match = Some(ci);
            qi += 1;
        }
    }

    if qi != q_chars.len() {
        return None;
    }

    // Prefer exact substring / basename matches and shorter paths as tie-breaker.
    if candidate
        .to_ascii_lowercase()
        .contains(&query.to_ascii_lowercase())
    {
        score += 20;
    }
    score -= (c_chars.len().min(200) / 2) as i32;

    Some(FuzzyMatch { score, indices })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_match_ranks_basename_and_word_boundaries_higher() {
        let exact = fuzzy_match("evlp", "src/event_loop.rs").expect("matches");
        let scattered =
            fuzzy_match("evlp", "docs/everything_long_prefix_path.txt").expect("matches");
        assert!(
            exact.score > scattered.score,
            "expected event_loop ({}) > scattered ({})",
            exact.score,
            scattered.score
        );
        assert_eq!(exact.indices.len(), 4);
    }

    #[test]
    fn fuzzy_match_rejects_non_subsequence() {
        assert!(fuzzy_match("xyz", "src/main.rs").is_none());
    }

    #[test]
    fn fuzzy_match_handles_unicode() {
        let m = fuzzy_match("设计", "docs/架构设计说明.md").expect("matches unicode");
        assert_eq!(m.indices, vec![7, 8]);
    }
}
