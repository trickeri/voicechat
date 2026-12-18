//! User-editable vocabulary / term replacements applied to dictation after filler stripping.
//!
//! Fixes recurring ASR mishears for project names, tools, and jargon (e.g. `Critta => Krita`,
//! `null drums => Nuldrums`, `I'm gooey => ImGui`) at ~0 ms cost. Re-read on every dictation so
//! edits take effect immediately with no daemon restart, matching `rules.conf`.
//!
//! File location: `~/.config/voicechat/vocab.conf` (override with `VOICECHAT_VOCAB_FILE`; set
//! to empty `VOICECHAT_VOCAB_FILE=` to disable). Missing file = clean no-op.
//!
//! Format — one rule per line:
//!   wrong phrase => Right Phrase
//!
//! - Matching is case-insensitive on whole-word/phrase boundaries (substrings inside larger
//!   words are never touched, and contractions like `don't` won't trigger on the letter after `'`).
//! - Possessives and trailing punctuation still match (`Critta's` -> `Krita's`, `Critta.` -> `Krita.`).
//! - Longer patterns win over shorter ones (`null drums` before `null`, `clawed` before `claw`).
//! - Single left-to-right pass: a replacement's output is never re-matched by another rule.
//! - Comments: lines starting with `#`, or ` #` / `\t#` after whitespace (so `c sharp => C#` works).
//! - Casing: if the replacement is all-lowercase and the matched text started with an uppercase
//!   letter, the first letter of the replacement is capitalized (`Lurp` -> `Lerp`, `lurp` -> `lerp`).
//!   Otherwise the replacement's exact casing is used (`Krita`, `ImGui`, `VRAM`).

use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    from_lower: Vec<char>,
    to: String,
    to_is_all_lower: bool,
}

fn vocab_file() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("VOICECHAT_VOCAB_FILE") {
        let p = p.trim();
        if p.is_empty() {
            return None;
        }
        return Some(PathBuf::from(p));
    }
    let base = std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|_| std::env::var("HOME").map(|h| PathBuf::from(h).join(".config")))
        .ok()?;
    Some(base.join("voicechat").join("vocab.conf"))
}

/// Strip a `#` comment: either the whole line starts with `#`, or `#` is preceded by whitespace.
/// Preserves `#` inside tokens like `C#` or `F#`.
fn strip_comment(line: &str) -> &str {
    let trimmed = line.trim_start();
    if trimmed.starts_with('#') {
        return "";
    }
    let bytes = line.as_bytes();
    for i in 1..bytes.len() {
        if bytes[i] == b'#' && (bytes[i - 1] == b' ' || bytes[i - 1] == b'\t') {
            return &line[..i];
        }
    }
    line
}

/// Parse `wrong => right` rules from config text, sorted longest-pattern-first.
pub fn parse(content: &str) -> Vec<Rule> {
    let mut rules: Vec<(usize, Rule)> = Vec::new();
    for (idx, raw_line) in content.lines().enumerate() {
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        let Some((left, right)) = line.split_once("=>") else {
            continue;
        };
        let from = left.trim();
        let to = right.trim();
        if from.is_empty() || to.is_empty() {
            continue;
        }
        let from_lower: Vec<char> = from.chars().flat_map(char::to_lowercase).collect();
        let to_is_all_lower = !to.chars().any(char::is_uppercase);
        rules.push((
            idx,
            Rule {
                from_lower,
                to: to.to_string(),
                to_is_all_lower,
            },
        ));
    }
    // Longest patterns first; preserve file order on ties.
    rules.sort_by(|(ia, a), (ib, b)| b.from_lower.len().cmp(&a.from_lower.len()).then(ia.cmp(ib)));
    rules.into_iter().map(|(_, r)| r).collect()
}

fn is_word_start(chars: &[char], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = chars[idx - 1];
    if prev.is_alphanumeric() {
        return false;
    }
    // Don't start inside a contraction/possessive like `don't` or `Claude's`.
    if (prev == '\'' || prev == '\u{2019}') && idx >= 2 && chars[idx - 2].is_alphanumeric() {
        return false;
    }
    true
}

fn is_word_end(chars: &[char], end: usize) -> bool {
    end >= chars.len() || !chars[end].is_alphanumeric()
}

fn capitalize_first(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut done = false;
    for ch in s.chars() {
        if !done && ch.is_alphabetic() {
            out.extend(ch.to_uppercase());
            done = true;
        } else {
            out.push(ch);
        }
    }
    out
}

/// Apply parsed rules to `text` in a single left-to-right pass.
pub fn apply_rules(text: &str, rules: &[Rule]) -> String {
    if text.is_empty() || rules.is_empty() {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    // Precompute lowercase char stream aligned 1-to-1 for the common BMP/ASCII case;
    // fall back to direct char-by-char matching per rule so Unicode stays exact.
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let mut matched: Option<(usize, &Rule)> = None;
        if is_word_start(&chars, i) {
            for rule in rules {
                if let Some(end) = match_at(&chars, i, &rule.from_lower) {
                    if is_word_end(&chars, end) {
                        matched = Some((end, rule));
                        break;
                    }
                }
            }
        }
        if let Some((end, rule)) = matched {
            let src_upper = chars[i].is_uppercase();
            if rule.to_is_all_lower && src_upper {
                out.push_str(&capitalize_first(&rule.to));
            } else {
                out.push_str(&rule.to);
            }
            i = end;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// Case-insensitive match of `pattern_lower` starting at `chars[start]`.
/// Returns the ending index in `chars` on match.
fn match_at(chars: &[char], start: usize, pattern_lower: &[char]) -> Option<usize> {
    let mut ci = start;
    let mut pi = 0;
    while pi < pattern_lower.len() {
        if ci >= chars.len() {
            return None;
        }
        for lc in chars[ci].to_lowercase() {
            if pi >= pattern_lower.len() || lc != pattern_lower[pi] {
                return None;
            }
            pi += 1;
        }
        ci += 1;
    }
    Some(ci)
}

/// Load `~/.config/voicechat/vocab.conf` (if present) and apply all replacements to `text`.
pub fn apply(text: &str) -> String {
    let Some(path) = vocab_file() else {
        return text.to_string();
    };
    let Ok(content) = std::fs::read_to_string(&path) else {
        return text.to_string();
    };
    let rules = parse(&content);
    apply_rules(text, &rules)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_multiword_and_preserves_punctuation_and_possessives() {
        let rules = parse(
            "# comment\n\
             null drums => Nuldrums\n\
             critta => Krita\n\
             i'm gooey => ImGui\n\
             c sharp => C#   # inline comment\n",
        );
        assert_eq!(
            apply_rules("Open Critta's file for null drums and I'm gooey in c sharp.", &rules),
            "Open Krita's file for Nuldrums and ImGui in C#."
        );
    }

    #[test]
    fn longest_match_wins_and_no_re_matching() {
        let rules = parse(
            "claw => Claude\n\
             clawed => Claude\n\
             null mmo => NulMMO\n\
             null => Nul\n",
        );
        assert_eq!(
            apply_rules("clawed and claw in null mmo", &rules),
            "Claude and Claude in NulMMO"
        );
    }

    #[test]
    fn respects_word_and_contraction_boundaries() {
        let rules = parse(
            "claw => Claude\n\
             t => TEST\n",
        );
        assert_eq!(
            apply_rules("don't outlaw claw or claw's", &rules),
            "don't outlaw Claude or Claude's"
        );
    }

    #[test]
    fn lowercase_replacement_preserves_sentence_start_caps() {
        let rules = parse("lurp => lerp\nlurping => lerping\n");
        assert_eq!(
            apply_rules("Lurp it while lurping smoothly.", &rules),
            "Lerp it while lerping smoothly."
        );
    }

    #[test]
    fn single_pass_prevents_recursive_expansion() {
        let rules = parse("foo => foo bar\n");
        assert_eq!(apply_rules("foo baz", &rules), "foo bar baz");
    }
}
