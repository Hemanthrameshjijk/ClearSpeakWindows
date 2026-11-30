//! Transcripts to the Admin Server (`POST /v2/agent/transcripts`), masked on this PC first: card numbers, phone
//! numbers, 12-digit ids and emails become "[masked]" (the server masks again).

use serde_json::{json, Value};

pub const MASK: &str = "[masked]";
/// A run of this many digits or more (with spaces, dashes, dots or brackets between them) is a phone number, an id or
/// a card number: 7-15 digit phone numbers, 12-digit ids and 13-19 digit cards are all covered.
const MIN_DIGITS: usize = 7;

fn is_email(word: &str) -> bool {
    let w = word.trim_matches(|c: char| !c.is_alphanumeric());
    match w.split_once('@') {
        Some((user, domain)) => !user.is_empty() && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.'),
        None => false,
    }
}

/// Masks emails, then long digit runs (digits with at most two separators between groups). Pure.
pub fn mask(text: &str) -> String {
    // Emails, word by word (keeping the spacing).
    let mut words = String::with_capacity(text.len());
    for (i, w) in text.split(' ').enumerate() {
        if i > 0 {
            words.push(' ');
        }
        words.push_str(if is_email(w) { MASK } else { w });
    }
    // Digit runs: digits with at most one separator between groups.
    let chars: Vec<char> = words.chars().collect();
    let mut out = String::with_capacity(words.len());
    let mut i = 0;
    while i < chars.len() {
        let sep = |c: char| matches!(c, ' ' | '-' | '.' | '(' | ')' | '+');
        let digit_at = |k: usize| chars.get(k).is_some_and(|c| c.is_ascii_digit());
        let starts = chars[i].is_ascii_digit() || (matches!(chars[i], '+' | '(') && digit_at(i + 1));
        if !starts {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let (mut j, mut digits, mut last_digit) = (i, 0, i);
        while j < chars.len() {
            let c = chars[j];
            if c.is_ascii_digit() {
                digits += 1;
                last_digit = j;
                j += 1;
            } else if sep(c) && (digit_at(j + 1) || (chars.get(j + 1).is_some_and(|&n| sep(n)) && digit_at(j + 2))) {
                // At most two separators between digit groups ("(212) 555", "98765-43210").
                j += 1;
            } else {
                break;
            }
        }
        let end = last_digit + 1;
        if digits >= MIN_DIGITS {
            out.push_str(MASK);
        } else {
            out.extend(&chars[i..end]);
        }
        i = end;
    }
    out
}

/// A call's transcript file (`<call>.jsonl`: `{"at":"00:05","secs":5,"side":"Agent","text":"..."}` lines, plus
/// `{"meta":...}` lines that are skipped) as the contract's segments, masked. A line ends where the next one starts
/// (the last one 2 s after it starts). Pure.
pub fn segments(jsonl: &str) -> Vec<Value> {
    let lines: Vec<(u64, String, String)> = jsonl
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| {
            let secs = v.get("secs")?.as_u64()?;
            let text = v.get("text")?.as_str()?.to_string();
            let side = v.get("side").and_then(Value::as_str).unwrap_or("Agent");
            Some((secs, if side.eq_ignore_ascii_case("caller") { "caller" } else { "agent" }.to_string(), text))
        })
        .collect();
    lines
        .iter()
        .enumerate()
        .map(|(i, (secs, speaker, text))| {
            let start_ms = secs * 1000;
            let end_ms = lines.get(i + 1).map_or(start_ms + 2000, |n| (n.0 * 1000).max(start_ms));
            json!({"speaker": speaker, "start_ms": start_ms, "end_ms": end_ms, "text": mask(text)})
        })
        .collect()
}

pub fn body(call_id: &str, jsonl: &str) -> Value {
    json!({"call_id": call_id, "lang": "en", "segments": segments(jsonl)})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_numbers_phones_ids_and_emails_are_masked() {
        assert_eq!(mask("my card is 4111 1111 1111 1111 ok"), "my card is [masked] ok");
        assert_eq!(mask("4111111111111111"), MASK);
        assert_eq!(mask("call me on +91 98765-43210 please"), "call me on [masked] please");
        assert_eq!(mask("(212) 555-0199"), "[masked]");
        assert_eq!(mask("my id 123456789012."), "my id [masked].");
        assert_eq!(mask("mail ravi.k@example.com, thanks"), "mail [masked] thanks");
    }

    #[test]
    fn ordinary_numbers_and_words_stay() {
        assert_eq!(mask("order 2026 costs 1500 dollars at 10.30"), "order 2026 costs 1500 dollars at 10.30");
        assert_eq!(mask("no @ here and a@b"), "no @ here and a@b");
        assert_eq!(mask(""), "");
        assert_eq!(mask("naïve café 12"), "naïve café 12");
    }

    #[test]
    fn transcript_lines_become_segments() {
        let j = "{\"meta\":\"Call x\"}\n{\"at\":\"00:01\",\"secs\":1,\"side\":\"Agent\",\"text\":\"hello\"}\n{\"at\":\"00:04\",\"secs\":4,\"side\":\"Caller\",\"text\":\"my number is 9876543210\"}\n";
        let s = segments(j);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0], json!({"speaker": "agent", "start_ms": 1000, "end_ms": 4000, "text": "hello"}));
        assert_eq!(s[1]["speaker"], "caller");
        assert_eq!(s[1]["text"], "my number is [masked]");
        assert_eq!(s[1]["end_ms"], 6000);
        assert_eq!(body("c1", j)["lang"], "en");
    }
}
