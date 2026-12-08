//! Transcripts to the Admin Server (`POST /v2/agent/transcripts`), masked on this PC first: card numbers, phone
//! numbers, 12-digit ids and emails become "[masked]" (the server masks again). Numbers count whether written in digits
//! or as spoken words, and also when read out over several lines of the same side.
//!
//! Not masked: a run of fewer than 7 digits, so a 3-digit CVV said alone, a zip code or a date of birth said as
//! "eight ten forty six" stays (masking every short number would also hide amounts, times and dates).

use serde_json::{json, Value};

pub const MASK: &str = "[masked]";
/// A run of this many digits or more (with spaces, dashes, dots or brackets between them, or spoken as words) is a
/// phone number, an id or a card number: 7-15 digit phone numbers, 12-digit ids and 13-19 digit cards are all covered.
const MIN_DIGITS: usize = 7;

fn is_email(word: &str) -> bool {
    let w = word.trim_matches(|c: char| !c.is_alphanumeric());
    match w.split_once('@') {
        Some((user, domain)) => !user.is_empty() && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.'),
        None => false,
    }
}

/// Spoken digit words, copied from `call_form.rs` (the speech model often writes a number out: "six one zero six six
/// two zero six one six", "two o three eight", "forty six").
const ONES: [&str; 10] = ["zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine"];
const TEENS: [&str; 10] = ["ten", "eleven", "twelve", "thirteen", "fourteen", "fifteen", "sixteen", "seventeen", "eighteen", "nineteen"];
const TENS: [&str; 8] = ["twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety"];
/// Two lines of the same side at most this far apart (seconds between their times) are read as one for masking: a
/// number read out in groups can still end up on several lines ("727 365" / "2358").
const LINK_S: u64 = 5;

/// A digit word: "oh" and "o" are zeros when read inside a number ("two o three eight").
fn one(w: &str) -> Option<u32> {
    if matches!(w, "oh" | "o") {
        return Some(0);
    }
    ONES.iter().position(|o| *o == w).map(|i| i as u32)
}

/// A word that is part of a number read digit by digit or in pairs. "hundred" and "thousand" are left out on purpose:
/// they make amounts ("one hundred and forty dollars"), not phone or card numbers.
fn number_word(w: &str) -> bool {
    one(w).is_some() || TEENS.contains(&w) || TENS.contains(&w) || matches!(w, "double" | "triple")
}

/// The digits a run of number words stands for ("forty six" -> "46", "double five" -> "55"); copied from
/// `call_form.rs` without the "hundred" handling, which [`number_word`] never lets in.
fn words_to_digits(toks: &[String]) -> String {
    let mut s = String::new();
    let mut i = 0;
    while i < toks.len() {
        let t = toks[i].as_str();
        let next = toks.get(i + 1).map(String::as_str).unwrap_or("");
        if matches!(t, "double" | "triple") {
            if let Some(d) = one(next) {
                s.push_str(&d.to_string().repeat(if t == "double" { 2 } else { 3 }));
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(p) = TENS.iter().position(|x| *x == t) {
            let tens = (p as u32 + 2) * 10;
            match one(next) {
                Some(d) if d > 0 => {
                    s.push_str(&(tens + d).to_string());
                    i += 2;
                }
                _ => {
                    s.push_str(&tens.to_string());
                    i += 1;
                }
            }
            continue;
        }
        if let Some(p) = TEENS.iter().position(|x| *x == t) {
            s.push_str(&(p + 10).to_string());
        } else if let Some(d) = one(t) {
            s.push_str(&d.to_string());
        }
        i += 1;
    }
    s
}

/// What a word of a line is, for masking.
enum Kind {
    /// Digits with separators ("98765-43210", "(212)", "+91"): how many digits.
    Digits(usize),
    /// Spoken number words ("four", "forty-six" is two).
    Words(Vec<String>),
    /// An email: always masked, the word as a whole.
    Email,
    /// Anything else: ends a number.
    Other,
}

struct Tok {
    /// Where in the line the part to mask is (bytes): the word without the punctuation around it.
    span: std::ops::Range<usize>,
    kind: Kind,
}

/// Where in `w` the part from the first char `first` accepts to the last char `last` accepts is (bytes).
fn trim(w: &str, first: impl Fn(char) -> bool, last: impl Fn(char) -> bool) -> (usize, usize) {
    let a = w.char_indices().find(|&(_, c)| first(c)).map_or(w.len(), |(i, _)| i);
    let b = w.char_indices().rev().find(|&(_, c)| last(c)).map_or(a, |(i, c)| i + c.len_utf8()).max(a);
    (a, b)
}

fn tok(text: &str, s: usize, e: usize) -> Tok {
    let w = &text[s..e];
    if is_email(w) {
        return Tok { span: s..e, kind: Kind::Email };
    }
    // Digits: brackets and a leading + belong to the number ("(212)", "+91"); other punctuation around it stays.
    let (a, b) = trim(w, |c| c.is_alphanumeric() || c == '+' || c == '(', |c| c.is_alphanumeric() || c == ')');
    let core = &w[a..b];
    let digits = core.chars().filter(char::is_ascii_digit).count();
    if digits > 0 && core.chars().all(|c| c.is_ascii_digit() || matches!(c, '-' | '.' | '(' | ')' | '+')) {
        return Tok { span: s + a..s + b, kind: Kind::Digits(digits) };
    }
    let (a, b) = trim(w, char::is_alphanumeric, char::is_alphanumeric);
    let parts: Vec<String> = w[a..b].to_lowercase().split('-').map(str::to_string).collect();
    if a < b && parts.iter().all(|p| number_word(p)) {
        return Tok { span: s + a..s + b, kind: Kind::Words(parts) };
    }
    Tok { span: s..e, kind: Kind::Other }
}

/// The words of a line (split at white space), with where they are.
fn tokens(text: &str) -> Vec<Tok> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, c) in text.char_indices().chain(std::iter::once((text.len(), ' '))) {
        if c.is_whitespace() {
            if let Some(s) = start.take() {
                out.push(tok(text, s, i));
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }
    out
}

/// Masks the lines `texts`; `linked[i]` = line `i` goes on from line `i - 1` (a number may run over the join). A run
/// of number words and digit groups with [`MIN_DIGITS`] or more digits in all is masked, as are emails. Pure.
fn mask_lines(texts: &[&str], linked: &[bool]) -> Vec<String> {
    let toks: Vec<Vec<Tok>> = texts.iter().map(|t| tokens(t)).collect();
    let mut hide: Vec<Vec<bool>> = toks.iter().map(|t| vec![false; t.len()]).collect();
    // The words of all lines in a row; `None` = a break (not a number, or lines that are not linked).
    let mut seq: Vec<Option<(usize, usize)>> = Vec::new();
    for (l, line) in toks.iter().enumerate() {
        if !linked.get(l).copied().unwrap_or(false) {
            seq.push(None);
        }
        for (k, t) in line.iter().enumerate() {
            seq.push(matches!(t.kind, Kind::Digits(_) | Kind::Words(_)).then_some((l, k)));
        }
    }
    seq.push(None);
    let mut run: Vec<(usize, usize)> = Vec::new();
    for item in seq {
        match item {
            Some(at) => run.push(at),
            None if run.is_empty() => {}
            None => {
                let (mut digits, mut words) = (0, Vec::new());
                for &(l, k) in &run {
                    match &toks[l][k].kind {
                        Kind::Digits(n) => {
                            digits += words_to_digits(&words).len() + n;
                            words.clear();
                        }
                        Kind::Words(w) => words.extend(w.iter().cloned()),
                        _ => {}
                    }
                }
                digits += words_to_digits(&words).len();
                if digits >= MIN_DIGITS {
                    run.iter().for_each(|&(l, k)| hide[l][k] = true);
                }
                run.clear();
            }
        }
    }
    texts
        .iter()
        .zip(&toks)
        .zip(&hide)
        .map(|((text, toks), hide)| {
            let mut out = String::with_capacity(text.len());
            let mut pos = 0;
            let mut k = 0;
            while k < toks.len() {
                let email = matches!(toks[k].kind, Kind::Email);
                if !hide[k] && !email {
                    k += 1;
                    continue;
                }
                // One "[masked]" for the whole run of hidden words in this line.
                let mut last = k;
                while !email && hide.get(last + 1).copied().unwrap_or(false) {
                    last += 1;
                }
                out.push_str(&text[pos..toks[k].span.start]);
                out.push_str(MASK);
                pos = toks[last].span.end;
                k = last + 1;
            }
            out.push_str(&text[pos..]);
            out
        })
        .collect()
}

/// Masks emails and long numbers in one line: a run of [`MIN_DIGITS`] or more digits, written as digits ("4111 1111
/// ..."), as spoken words ("six one zero six six two ...") or both mixed. Amounts ("one hundred and forty dollars"),
/// times and dates have fewer digits in a row and stay. Pure.
pub fn mask(text: &str) -> String {
    mask_lines(&[text], &[false]).remove(0)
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
    // Masked per side, a side's lines read in a row: a number read out in groups may be on several lines (with the
    // other side's "okay" in between), and each group alone is too short to be masked.
    let mut masked: Vec<String> = lines.iter().map(|l| l.2.clone()).collect();
    for side in ["agent", "caller"] {
        let idx: Vec<usize> = (0..lines.len()).filter(|&i| lines[i].1 == side).collect();
        let texts: Vec<&str> = idx.iter().map(|&i| lines[i].2.as_str()).collect();
        let linked: Vec<bool> =
            idx.iter().enumerate().map(|(n, &i)| n > 0 && lines[i].0.saturating_sub(lines[idx[n - 1]].0) <= LINK_S).collect();
        for (&i, text) in idx.iter().zip(mask_lines(&texts, &linked)) {
            masked[i] = text;
        }
    }
    lines
        .iter()
        .zip(masked)
        .enumerate()
        .map(|(i, ((secs, speaker, _), text))| {
            let start_ms = secs * 1000;
            let end_ms = lines.get(i + 1).map_or(start_ms + 2000, |n| (n.0 * 1000).max(start_ms));
            json!({"speaker": speaker, "start_ms": start_ms, "end_ms": end_ms, "text": text})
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
        assert_eq!(mask("«café» né 1234567"), "«café» né [masked]");
    }

    #[test]
    fn numbers_said_as_words_are_masked() {
        assert_eq!(mask("my number is six one zero six six two zero six one six"), "my number is [masked]");
        assert_eq!(mask("it's four one four seven two o three eight, right?"), "it's [masked], right?");
        assert_eq!(mask("call seven two seven 365 2358 today"), "call [masked] today");
        assert_eq!(mask("double five six seven forty-six twelve"), "[masked]");
    }

    #[test]
    fn amounts_times_and_dates_said_as_words_stay() {
        for t in [
            "your total balance is one hundred and forty dollars and ninety two cents",
            "that comes to two hundred and fourteen dollars and thirty seven cents",
            "I'll call you back at ten thirty",
            "it was due on march twenty second twenty twenty six",
            "the code on the back is four one two",
            "oh, okay, one moment",
        ] {
            assert_eq!(mask(t), t);
        }
    }

    fn line(secs: u64, side: &str, text: &str) -> String {
        json!({"at": "", "secs": secs, "side": side, "text": text}).to_string()
    }

    #[test]
    fn a_card_number_over_four_lines_is_masked() {
        let j = [
            line(10, "Caller", "four one four seven"),
            line(13, "Caller", "two o three eight"),
            line(14, "Agent", "okay"),
            line(16, "Caller", "four two seven two"),
            line(19, "Caller", "eight four eight three."),
        ]
        .join("\n");
        let texts: Vec<_> = segments(&j).iter().map(|s| s["text"].as_str().unwrap().to_string()).collect();
        assert_eq!(texts, ["[masked]", "[masked]", "okay", "[masked]", "[masked]."]);
    }

    #[test]
    fn a_phone_number_split_over_two_lines_is_masked() {
        let j = [line(1, "Caller", "it's 727 365"), line(2, "Caller", "2358.")].join("\n");
        let texts: Vec<_> = segments(&j).iter().map(|s| s["text"].as_str().unwrap().to_string()).collect();
        assert_eq!(texts, ["it's [masked]", "[masked]."]);
        // Far apart, or the other side's: separate numbers.
        let j = [line(1, "Caller", "it's 727 365"), line(20, "Caller", "2358.")].join("\n");
        assert_eq!(segments(&j)[0]["text"], "it's 727 365");
        let j = [line(1, "Caller", "it's 727 365"), line(2, "Agent", "2358.")].join("\n");
        assert_eq!(segments(&j)[0]["text"], "it's 727 365");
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
