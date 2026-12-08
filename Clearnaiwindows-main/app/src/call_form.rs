//! Call form: after each recorded call, the CRM form (name, phone, address, reason for the call, ...) is filled from
//! the call's transcript on this PC, for the agent to check, correct and copy into the CRM.
//!
//! How (chosen on a bench of 11 real support calls, see crm-extract-test\README.md: 83% of fields right):
//! 1. Only the useful part of the transcript is used ([`focused`]): the opening of the call (the reason) and the
//!    lines around names, addresses, numbers and emails. As accurate as the whole call and 5x faster.
//! 2. Patterns find phone, email, ZIP and state ([`rules`]), with spoken numbers turned into digits.
//! 3. A small local language model (Qwen3.5-2B, 4-bit, through llama.cpp's `llama-server`) fills the rest, its output
//!    held to the form's JSON schema.
//! 4. Cleanup ([`finish`]): the patterns' values win where they found one, no account holder that is just the
//!    caller again, no caller name that is the agent's own name.
//!
//! The model runs only between calls, at idle CPU priority on 2 threads, and stops after two idle minutes so its
//! memory (about 2-3 GB) is given back. A call that starts while a form is being filled stops that work; the form is
//! filled again after the call. Nothing leaves the PC. The model and llama-server live in a `form_model` folder
//! next to the app (or `%LOCALAPPDATA%\ClearSpeak\form_model`, or `CALL_FORM_DIR`); without it the feature says so
//! in the form file and does nothing else.
//!
//! Each call gets `<call>.form.json` next to its transcript: `status` (pending / done / failed / unavailable),
//! `fields`, `reviewed` (the agent saved it) and, for checking, what the patterns found.

use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

// ------------------------------------------------------------------------------------------------------------------
// The form
// ------------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Text,
    Phone,
    Email,
    Zip,
    State,
    /// One of `options`.
    Choice,
    /// Any of `options`.
    Multi,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub key: String,
    pub label: String,
    pub kind: Kind,
    pub options: Vec<String>,
    /// What the field means, for the model.
    pub description: String,
}

fn field(key: &str, label: &str, kind: Kind, description: &str, options: &[&str]) -> Field {
    Field { key: key.into(), label: label.into(), kind, options: options.iter().map(|s| s.to_string()).collect(), description: description.into() }
}

/// The form used when the BPO has not put its own `call_form.json` in the app data folder: cable / internet support.
pub fn default_form() -> Vec<Field> {
    vec![
        field("caller_name", "Caller name", Kind::Text, "Full name of the person calling, as they gave it (corrected spelling if they spelled it out)", &[]),
        field("account_holder_name", "Account holder", Kind::Text, "Name the account is under, only if said to be different from the caller; otherwise null", &[]),
        field("phone_number", "Phone", Kind::Phone, "Customer's contact or account phone number, digits only", &[]),
        field("email", "Email", Kind::Email, "Customer's email address", &[]),
        field("street_address", "Street address", Kind::Text, "Service address: house number and street only (no city/state/zip)", &[]),
        field("city", "City", Kind::Text, "City of the service address", &[]),
        field("state", "State", Kind::State, "US state of the service address, 2-letter code", &[]),
        field("zip_code", "ZIP", Kind::Zip, "5-digit ZIP code of the service address", &[]),
        field(
            "call_reason",
            "Reason for the call",
            Kind::Choice,
            "Main reason for the call",
            &["no_service_outage", "tv_problem", "internet_problem", "billing", "new_service_sales", "equipment_replacement", "email_or_login", "other"],
        ),
        field("services", "Services", Kind::Multi, "Which services the call is about", &["internet", "tv", "phone", "email"]),
        field("issue_summary", "Summary", Kind::Text, "One sentence: what the customer wanted and what the agent did", &[]),
    ]
}

/// The form for this PC: the Admin Server's questions (the signed policy's `call_form_fields`), else
/// `call_form.json` in the app data folder, else [`default_form`]. File format:
/// `{"fields": [{"key": "...", "label": "...", "type": "text|phone|email|zip|state|choice|multi", "options": [...],
/// "description": "..."}]}`. A file that does not parse is logged and the default used.
pub fn load_form() -> Vec<Field> {
    if let Some(v) = crate::server_link::policy::settings().call_form_fields {
        match parse_fields(&v) {
            Some(f) if !f.is_empty() => return f,
            Some(_) => {}
            None => crate::log_error!("[form] the Admin Server's call form does not parse: using this PC's form"),
        }
    }
    let path = crate::setup::app_data_dir().join("call_form.json");
    let Ok(s) = std::fs::read_to_string(&path) else { return default_form() };
    match parse_form(&s) {
        Some(f) if !f.is_empty() => f,
        _ => {
            crate::log_error!("[form] {} does not parse: using the built-in form", path.display());
            default_form()
        }
    }
}

pub fn parse_form(s: &str) -> Option<Vec<Field>> {
    let v: Value = serde_json::from_str(s).ok()?;
    parse_fields(v.get("fields")?)
}

/// Whether the form is filled: the admin's lock, else the agent's switch.
pub fn enabled(rule: crate::license_gate::Mode, own: bool) -> bool {
    crate::license_gate::locked_or(rule, own)
}

fn kind_name(k: Kind) -> &'static str {
    match k {
        Kind::Text => "text",
        Kind::Phone => "phone",
        Kind::Email => "email",
        Kind::Zip => "zip",
        Kind::State => "state",
        Kind::Choice => "choice",
        Kind::Multi => "multi",
    }
}

/// The form as JSON (the `fields` list), kept in each call's form file so it is shown with its own questions even
/// after the admin changes them.
pub fn form_value(form: &[Field]) -> Value {
    Value::Array(
        form.iter()
            .map(|f| json!({"key": f.key, "label": f.label, "type": kind_name(f.kind), "options": f.options, "description": f.description}))
            .collect(),
    )
}

/// A `fields` list (see [`load_form`]). None when an entry is not valid.
pub fn parse_fields(list: &Value) -> Option<Vec<Field>> {
    let mut out = Vec::new();
    for f in list.as_array()? {
        let key = f.get("key")?.as_str()?.trim().to_string();
        if key.is_empty() {
            return None;
        }
        let kind = match f.get("type").and_then(Value::as_str).unwrap_or("text") {
            "phone" => Kind::Phone,
            "email" => Kind::Email,
            "zip" => Kind::Zip,
            "state" => Kind::State,
            "choice" => Kind::Choice,
            "multi" => Kind::Multi,
            _ => Kind::Text,
        };
        let options: Vec<String> = f.get("options").and_then(Value::as_array).map(|a| a.iter().filter_map(|o| o.as_str().map(str::to_string)).collect()).unwrap_or_default();
        if matches!(kind, Kind::Choice | Kind::Multi) && options.is_empty() {
            return None;
        }
        out.push(Field {
            label: f.get("label").and_then(Value::as_str).unwrap_or(&key).to_string(),
            description: f.get("description").and_then(Value::as_str).unwrap_or("").to_string(),
            key,
            kind,
            options,
        });
    }
    Some(out)
}

// ------------------------------------------------------------------------------------------------------------------
// The transcript
// ------------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub side: String,
    pub secs: u32,
    pub text: String,
}

/// The lines of a call's `.jsonl` transcript (`{"secs":..,"side":"Agent"|"Caller","text":..}`; the meta line skipped).
pub fn read_jsonl(s: &str) -> Vec<Line> {
    s.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| {
            Some(Line {
                side: v.get("side")?.as_str()?.to_string(),
                secs: v.get("secs").and_then(Value::as_u64).unwrap_or(0) as u32,
                text: v.get("text")?.as_str()?.trim().to_string(),
            })
        })
        .filter(|l| !l.text.is_empty())
        .collect()
}

const FILLERS: &[&str] = &["uh-huh", "uh", "um", "mhmm", "mm-hmm", "hmm", "okay", "alright", "all right", "yeah"];

/// Filler words out, and "b as in boy, r as in Romeo" -> "b, r" (the letters the customer spelled).
pub fn clean(t: &str) -> String {
    let words: Vec<&str> = t.split_whitespace().collect();
    let mut out: Vec<String> = Vec::with_capacity(words.len());
    let mut i = 0;
    while i < words.len() {
        let bare = |w: &str| w.trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '\'').to_ascii_lowercase();
        // "<letter> as in <word>" -> "<letter>"
        if i + 3 < words.len() {
            let a = bare(words[i]);
            if a.len() == 1 && a.chars().all(|c| c.is_ascii_alphabetic()) && bare(words[i + 1]) == "as" && bare(words[i + 2]) == "in" {
                let tail: String = words[i + 3].chars().filter(|c| !c.is_alphanumeric()).collect();
                out.push(format!("{a}{tail}"));
                i += 4;
                continue;
            }
        }
        let b = bare(words[i]);
        if FILLERS.contains(&b.as_str()) || (b == "all" && i + 1 < words.len() && bare(words[i + 1]) == "right") {
            i += if b == "all" { 2 } else { 1 };
            continue;
        }
        out.push(words[i].to_string());
        i += 1;
    }
    out.join(" ").trim().to_string()
}

fn has_keyword(t: &str) -> bool {
    let l = t.to_ascii_lowercase();
    const WORDS: &[&str] = &[
        "name", "address", "street", "road", "drive", "avenue", "lane", "zip", "city", "state", "phone", "number", "email",
        "e-mail", "gmail", "dot com", "account", "spell", "under the", "last name", "calling about", "calling for", "calling because",
    ];
    if WORDS.iter().any(|w| l.contains(w)) {
        return true;
    }
    // three digits in a row, or three single letters in a row (spelling)
    let digits = l.as_bytes().windows(3).any(|w| w.iter().all(u8::is_ascii_digit));
    let toks: Vec<&str> = l.split_whitespace().map(|w| w.trim_matches(|c: char| !c.is_alphanumeric())).collect();
    let spelled = toks.windows(3).any(|w| w.iter().all(|t| t.len() == 1 && t.chars().all(|c| c.is_ascii_alphabetic())));
    digits || spelled
}

fn emailish(t: &str) -> bool {
    let l = t.to_ascii_lowercase();
    ["email", "e-mail", "@", "gmail", "yahoo", "hotmail", "dot com"].iter().any(|w| l.contains(w))
}

/// The part of the call the model reads: the opening (the reason for the call) and the lines around anything that
/// looks like a form answer (emails: a wider window, they are spelled over several turns), in call order, at most
/// `cap` characters. Pure.
pub fn focused(lines: &[Line], cap: usize) -> String {
    const OPENING_S: u32 = 75;
    const WINDOW: usize = 2;
    let mut keep = std::collections::BTreeSet::new();
    for (i, l) in lines.iter().enumerate() {
        if l.secs <= OPENING_S {
            keep.insert(i);
        }
        if has_keyword(&l.text) {
            let w = if emailish(&l.text) { WINDOW + 3 } else { WINDOW };
            keep.extend(i.saturating_sub(1)..(i + w + 1).min(lines.len()));
        }
    }
    let mut out = String::new();
    let mut last: Option<usize> = None;
    for i in keep {
        let t = clean(&lines[i].text);
        if t.is_empty() {
            continue;
        }
        let gap = if last.is_some_and(|l| i > l + 1) { "...\n" } else { "" };
        let line = format!("{gap}{}: {t}\n", lines[i].side);
        if out.len() + line.len() > cap {
            break;
        }
        out.push_str(&line);
        last = Some(i);
    }
    out.trim_end().to_string()
}

// ------------------------------------------------------------------------------------------------------------------
// Patterns
// ------------------------------------------------------------------------------------------------------------------

const ONES: [&str; 10] = ["zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine"];
const TEENS: [&str; 10] = ["ten", "eleven", "twelve", "thirteen", "fourteen", "fifteen", "sixteen", "seventeen", "eighteen", "nineteen"];
const TENS: [&str; 8] = ["twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety"];

fn one(w: &str) -> Option<u32> {
    if w == "oh" {
        return Some(0);
    }
    ONES.iter().position(|o| *o == w).map(|i| i as u32)
}

fn number_word(w: &str) -> bool {
    one(w).is_some() || TEENS.contains(&w) || TENS.contains(&w) || matches!(w, "hundred" | "double" | "triple")
}

/// Runs of 2+ spoken number words become digits: "five zero zero five two" -> "50052", "ninety nine sixty one" ->
/// "9961", "double five" -> "55". Everything else stays as it was. Pure.
pub fn spoken_digits(text: &str) -> String {
    let words: Vec<&str> = text.split(' ').collect();
    let bare = |w: &str| w.trim_matches(|c: char| !c.is_ascii_alphabetic()).to_ascii_lowercase();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let mut j = i;
        while j < words.len() && number_word(&bare(words[j])) && !bare(words[j]).is_empty() {
            j += 1;
        }
        if j - i >= 2 {
            let toks: Vec<String> = words[i..j].iter().map(|w| bare(w)).collect();
            let trail: String = words[j - 1].chars().rev().take_while(|c| !c.is_ascii_alphanumeric()).collect::<Vec<_>>().into_iter().rev().collect();
            out.push(format!("{}{trail}", words_to_digits(&toks)));
            i = j;
        } else {
            out.push(words[i].to_string());
            i += 1;
        }
    }
    out.join(" ")
}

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
                continue;
            }
            i += 1;
            continue;
        }
        if let Some(p) = TENS.iter().position(|x| *x == t) {
            let tens = (p as u32 + 2) * 10;
            match one(next) {
                Some(d) if d > 0 && next != "oh" => {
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
            i += 1;
            continue;
        }
        if let Some(d) = one(t) {
            if next == "hundred" {
                let after = toks.get(i + 2).map(String::as_str).unwrap_or("");
                s.push_str(&d.to_string());
                if !(one(after).is_some() || TENS.contains(&after) || TEENS.contains(&after)) {
                    s.push_str("00");
                }
                i += 2;
                continue;
            }
            s.push_str(&d.to_string());
        }
        i += 1;
    }
    s
}

const STATES: &[(&str, &str)] = &[
    ("alabama", "AL"), ("alaska", "AK"), ("arizona", "AZ"), ("arkansas", "AR"), ("california", "CA"), ("colorado", "CO"),
    ("connecticut", "CT"), ("delaware", "DE"), ("florida", "FL"), ("georgia", "GA"), ("hawaii", "HI"), ("idaho", "ID"),
    ("illinois", "IL"), ("indiana", "IN"), ("iowa", "IA"), ("kansas", "KS"), ("kentucky", "KY"), ("louisiana", "LA"),
    ("maine", "ME"), ("maryland", "MD"), ("massachusetts", "MA"), ("michigan", "MI"), ("minnesota", "MN"),
    ("mississippi", "MS"), ("missouri", "MO"), ("montana", "MT"), ("nebraska", "NE"), ("nevada", "NV"),
    ("new hampshire", "NH"), ("new jersey", "NJ"), ("new mexico", "NM"), ("new york", "NY"), ("north carolina", "NC"),
    ("north dakota", "ND"), ("ohio", "OH"), ("oklahoma", "OK"), ("oregon", "OR"), ("pennsylvania", "PA"),
    ("rhode island", "RI"), ("south carolina", "SC"), ("south dakota", "SD"), ("tennessee", "TN"), ("texas", "TX"),
    ("utah", "UT"), ("vermont", "VT"), ("virginia", "VA"), ("washington", "WA"), ("west virginia", "WV"),
    ("wisconsin", "WI"), ("wyoming", "WY"),
];

/// "New York" / "ny" / "US-NY" -> "NY". Pure.
pub fn state_code(v: &str) -> Option<&'static str> {
    let s = v.trim().to_ascii_lowercase();
    let s = s.strip_prefix("us-").unwrap_or(&s);
    STATES.iter().find(|(name, code)| *name == s || code.eq_ignore_ascii_case(s)).map(|(_, c)| *c)
}

fn contains_word(hay: &str, needle: &str) -> bool {
    let mut from = 0;
    while let Some(p) = hay[from..].find(needle) {
        let a = from + p;
        let b = a + needle.len();
        let ok_a = a == 0 || !hay.as_bytes()[a - 1].is_ascii_alphabetic();
        let ok_b = b == hay.len() || !hay.as_bytes()[b].is_ascii_alphabetic();
        if ok_a && ok_b {
            return true;
        }
        from = a + 1;
    }
    false
}

/// Every run of digits (separators `( ) - . space` allowed inside) with where it starts in `s`.
fn digit_runs(s: &str) -> Vec<(usize, String)> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_digit() || (b[i] == b'(' && b.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            let start = i;
            let mut digits = String::new();
            let mut j = i;
            while j < b.len() {
                let c = b[j];
                if c.is_ascii_digit() {
                    digits.push(c as char);
                } else if matches!(c, b'(' | b')' | b'-' | b'.' | b' ') && b.get(j + 1).is_some_and(|n| n.is_ascii_digit() || *n == b'(' || *n == b' ') {
                    // separator inside a number
                } else {
                    break;
                }
                j += 1;
            }
            out.push((start, digits));
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    out
}

/// Fields patterns find without a model: phone (not the company's toll-free line or the agent's own direct line;
/// numbers said after "callback" / "phone number" preferred), email, ZIP (after "zip"), state. Later mentions win:
/// customers correct themselves. Pure.
pub fn rules(lines: &[Line]) -> Map<String, Value> {
    let mut out = Map::new();
    let norm: String = lines.iter().map(|l| spoken_digits(&clean(&l.text))).collect::<Vec<_>>().join("\n");

    // email: "x at gmail dot com" -> "x@gmail.com"; the last one said
    let em = norm.replace(" dot ", ".").replace(" at ", "@").replace(" At ", "@");
    let mut email = None;
    for w in em.split(|c: char| c.is_whitespace() || c == ',') {
        let w = w.trim_matches(|c: char| !c.is_alphanumeric() && c != '@' && c != '.' && c != '_' && c != '-' && c != '+').trim_end_matches('.');
        if let Some(at) = w.find('@') {
            let (user, dom) = (&w[..at], &w[at + 1..]);
            if !user.is_empty() && dom.contains('.') && !dom.starts_with('.') && !dom.ends_with('.') {
                email = Some(w.to_ascii_lowercase());
            }
        }
    }
    if let Some(e) = email {
        out.insert("email".into(), Value::String(e));
    }

    // phone
    let mut best: Option<(i32, String)> = None;
    for (start, d) in digit_runs(&norm) {
        let num = match d.len() {
            10 => d.clone(),
            11 if d.starts_with('1') => d[1..].to_string(),
            _ => continue,
        };
        let before = norm[..start].chars().rev().take(90).collect::<String>().chars().rev().collect::<String>().to_ascii_lowercase();
        let mut score = 0;
        if ["800", "833", "844", "855", "866", "877", "888"].contains(&&num[..3]) {
            score -= 5;
        }
        if ["my direct", "direct line", "extension", "my number is", "my line"].iter().any(|w| before.contains(w)) {
            score -= 4;
        }
        if ["callback", "call back", "phone number", "reach you", "contact number", "best number", "number on the account", "telephone"].iter().any(|w| before.contains(w)) {
            score += 2;
        }
        if best.as_ref().is_none_or(|(s, _)| score >= *s) {
            best = Some((score, num));
        }
    }
    if let Some((s, n)) = best {
        if s > -3 {
            out.insert("phone_number".into(), Value::String(n));
        }
    }

    // ZIP: five digits within 30 characters after "zip"
    let low = norm.to_ascii_lowercase();
    let mut zip = None;
    let mut from = 0;
    while let Some(p) = low[from..].find("zip") {
        let a = from + p + 3;
        let window: String = low[a..].chars().take(40).collect();
        if let Some((_, d)) = digit_runs(&window).into_iter().find(|(st, d)| *st <= 30 && d.len() == 5) {
            zip = Some(d);
        }
        from = a;
    }
    if zip.is_none() {
        // "<City>, <State> 12345"
        for (name, _) in STATES {
            let mut from = 0;
            while let Some(p) = low[from..].find(name) {
                let a = from + p + name.len();
                let window: String = low[a..].chars().take(8).collect();
                if let Some((_, d)) = digit_runs(&window).into_iter().find(|(st, d)| *st <= 2 && d.len() == 5) {
                    zip = Some(d);
                }
                from = a;
            }
        }
    }
    if let Some(z) = zip {
        out.insert("zip_code".into(), Value::String(z));
    }

    // state: the first state named (longest names first: "west virginia" before "virginia")
    let mut names: Vec<&(&str, &str)> = STATES.iter().collect();
    names.sort_by_key(|(n, _)| std::cmp::Reverse(n.len()));
    if let Some((_, code)) = names.into_iter().find(|(n, _)| contains_word(&low, n)) {
        out.insert("state".into(), Value::String((*code).to_string()));
    }
    out
}

/// What the patterns found, under this form's keys: the phone to the form's first phone question, and so on for
/// email, ZIP and state, whatever the admin named them. Pure.
pub fn found_for(form: &[Field], found: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, kind) in [("phone_number", Kind::Phone), ("email", Kind::Email), ("zip_code", Kind::Zip), ("state", Kind::State)] {
        if let (Some(v), Some(f)) = (found.get(k), form.iter().find(|f| f.kind == kind)) {
            out.insert(f.key.clone(), v.clone());
        }
    }
    out
}

/// During a call: (label, value) of what the patterns have heard so far, in the form's order. Light enough to run
/// every second on an i3 (no model). Pure.
pub fn live(form: &[Field], lines: &[Line]) -> Vec<(String, String)> {
    let found = found_for(form, &rules(lines));
    form.iter().filter_map(|f| found.get(&f.key).and_then(Value::as_str).map(|v| (f.label.clone(), v.to_string()))).collect()
}

fn norm_words(v: &str) -> Vec<String> {
    v.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// Names the agent introduced themselves with in the first half minute ("My name is Sam", "you're speaking with
/// Kate"). Pure.
pub fn agent_names(lines: &[Line]) -> Vec<String> {
    let mut out = Vec::new();
    for l in lines.iter().filter(|l| l.secs <= 30 && l.side != "Caller") {
        let w: Vec<String> = norm_words(&l.text);
        for i in 0..w.len() {
            let after = |n: usize| w.get(i + n).cloned();
            let name = match (w[i].as_str(), after(1).as_deref(), after(2).as_deref()) {
                ("name", Some("is"), Some(_)) => after(2),
                ("this", Some("is"), Some(_)) => after(2),
                ("speaking", Some("with" | "to"), Some(_)) => after(2),
                _ => None,
            };
            if let Some(n) = name {
                if n.len() > 1 {
                    out.push(n);
                }
            }
        }
    }
    out
}

/// The model's answer made final: the patterns' values where they found one (a longer email from the model beats a
/// fragment the pattern caught), no account holder that is the caller again, no caller name that is only the
/// agent's own first name, values outside a choice's options dropped. Pure.
pub fn finish(form: &[Field], model: &Map<String, Value>, found: &Map<String, Value>, lines: &[Line]) -> Map<String, Value> {
    let mut f = Map::new();
    for fl in form {
        let v = model.get(&fl.key).cloned().unwrap_or(Value::Null);
        let v = match (&fl.kind, v) {
            (_, Value::String(s)) if s.trim().is_empty() || s.eq_ignore_ascii_case("null") || s.eq_ignore_ascii_case("none") => Value::Null,
            (Kind::Choice, Value::String(s)) if !fl.options.contains(&s) => Value::Null,
            (Kind::Multi, Value::Array(a)) => Value::Array(a.into_iter().filter(|x| x.as_str().is_some_and(|s| fl.options.iter().any(|o| o == s))).collect()),
            (Kind::Multi, _) => Value::Array(vec![]),
            (Kind::State, Value::String(s)) => state_code(&s).map_or(Value::Null, |c| Value::String(c.into())),
            (_, v) => v,
        };
        f.insert(fl.key.clone(), v);
    }
    for (k, v) in found {
        if !f.contains_key(k) {
            continue;
        }
        if form.iter().any(|fl| &fl.key == k && fl.kind == Kind::Email) {
            if let (Some(m), Some(p)) = (f.get(k).and_then(Value::as_str), v.as_str()) {
                if m.contains('@') && m.len() > p.len() {
                    continue;
                }
            }
        }
        f.insert(k.clone(), v.clone());
    }
    let words = |k: &str| f.get(k).and_then(Value::as_str).map(norm_words).unwrap_or_default();
    let (caller, holder) = (words("caller_name"), words("account_holder_name"));
    if !caller.is_empty() && !holder.is_empty() {
        let (small, big) = if caller.len() <= holder.len() { (&caller, &holder) } else { (&holder, &caller) };
        if small.iter().all(|w| big.contains(w)) {
            f.insert("account_holder_name".into(), Value::Null);
        }
    }
    if caller.len() == 1 && agent_names(lines).contains(&caller[0]) {
        f.insert("caller_name".into(), Value::Null);
    }
    f
}

// ------------------------------------------------------------------------------------------------------------------
// The model
// ------------------------------------------------------------------------------------------------------------------

/// The request body for llama-server's `/v1/chat/completions`: the form as instructions and as the JSON schema the
/// answer is held to, thinking off, no randomness. Pure.
pub fn request_body(form: &[Field], focused_text: &str) -> Value {
    let mut props = Map::new();
    let mut desc = Vec::new();
    for f in form {
        props.insert(
            f.key.clone(),
            match f.kind {
                Kind::Choice => json!({"enum": f.options}),
                Kind::Multi => json!({"type": "array", "items": {"enum": f.options}}),
                _ => json!({"type": ["string", "null"]}),
            },
        );
        let mut d = format!("{}: {}", f.key, f.description);
        if !f.options.is_empty() {
            d.push_str(&format!(" ({}: {})", if f.kind == Kind::Multi { "any of" } else { "one of" }, f.options.join(", ")));
        }
        desc.push(d);
    }
    let keys: Vec<&str> = form.iter().map(|f| f.key.as_str()).collect();
    let system = format!(
        "You fill a CRM form from a phone call transcript between a support agent and a customer. Reply with JSON only.\n\
         Fill it with the CUSTOMER's details, never the agent's name or the company's numbers. If a value is spelled \
         out or corrected later in the call, use the final corrected value. Use null for anything not said.\nFields: {}",
        desc.join("; ")
    );
    json!({
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": format!("Transcript:\n{focused_text}")},
        ],
        "chat_template_kwargs": {"enable_thinking": false},
        "response_format": {"type": "json_schema", "json_schema": {"name": "form", "schema": {
            "type": "object", "properties": props, "required": keys, "additionalProperties": false
        }}},
        "temperature": 0.0,
        "max_tokens": 1024,
    })
}

/// The JSON object in a chat completion's text (a `<think>` block or stray text around it ignored).
pub fn parse_answer(content: &str) -> Option<Map<String, Value>> {
    let c = content.rsplit("</think>").next().unwrap_or(content);
    let (a, b) = (c.find('{')?, c.rfind('}')?);
    serde_json::from_str::<Value>(&c[a..=b]).ok()?.as_object().cloned()
}

/// Where llama-server and the model are: `CALL_FORM_DIR`, else `form_model` next to the app, else
/// `%LOCALAPPDATA%\ClearSpeak\form_model`. Returns (llama-server.exe, the .gguf model).
pub fn find_model() -> Option<(PathBuf, PathBuf)> {
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Some(d) = std::env::var_os("CALL_FORM_DIR") {
        cands.push(PathBuf::from(d));
    }
    if let Some(p) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) {
        cands.push(p.join("form_model"));
    }
    cands.push(crate::setup::app_data_dir().join("form_model"));
    cands.into_iter().find_map(|d| {
        let exe = d.join("llama-server.exe");
        let gguf = std::fs::read_dir(&d).ok()?.flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("gguf")))?;
        exe.is_file().then_some((exe, gguf))
    })
}

/// The form file of a call: `<stem>.form.json`.
pub fn form_path(stem_or_file: &Path) -> PathBuf {
    let s = stem_or_file.to_string_lossy();
    let base = ["wav", "txt", "jsonl"].iter().find_map(|e| s.strip_suffix(&format!(".{e}"))).unwrap_or(&s);
    PathBuf::from(format!("{base}.form.json"))
}

fn write_json(path: &Path, v: &Value) {
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, serde_json::to_vec_pretty(v).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// A tiny HTTP/1.1 client for llama-server on this PC (no proxy, no TLS). Returns (status, body).
fn http(port: u16, method: &str, path: &str, body: Option<&str>, timeout: std::time::Duration) -> std::io::Result<(u16, String)> {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), std::time::Duration::from_secs(2))?;
    s.set_read_timeout(Some(timeout))?;
    let body = body.unwrap_or("");
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw)?;
    let raw = String::from_utf8_lossy(&raw).into_owned();
    let (head, rest) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let status = head.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    let body = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") { dechunk(rest) } else { rest.to_string() };
    Ok((status, body))
}

fn dechunk(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some((size, after)) = rest.split_once("\r\n") {
        let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
        if n == 0 || after.len() < n {
            break;
        }
        out.push_str(&after[..n]);
        rest = after[n..].trim_start_matches("\r\n");
    }
    out
}

// ------------------------------------------------------------------------------------------------------------------
// The worker
// ------------------------------------------------------------------------------------------------------------------

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// Stop the model after this long without work, to give its memory back.
const IDLE_STOP: Duration = Duration::from_secs(120);
/// Characters of transcript the model reads (the bench's focused cut).
const FOCUSED_CHARS: usize = 3600;

struct Server {
    child: std::process::Child,
    port: u16,
}

/// This process's form worker (started on first use): the engine fills forms after calls and on the Admin Server's
/// `fill_form` command with the same one, so the model never runs twice at once.
pub fn worker() -> &'static Worker {
    WORKER.get_or_init(Worker::start)
}

/// The worker if something has used it (so a timer can tell it about calls without starting it).
pub fn worker_if_started() -> Option<&'static Worker> {
    WORKER.get()
}

static WORKER: std::sync::OnceLock<Worker> = std::sync::OnceLock::new();

/// Fills call forms on its own thread, one call at a time, never during a call.
pub struct Worker {
    tx: mpsc::Sender<PathBuf>,
    in_call: Arc<AtomicBool>,
}

impl Worker {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel::<PathBuf>();
        let in_call = Arc::new(AtomicBool::new(false));
        let ic = in_call.clone();
        let server: Arc<Mutex<Option<Server>>> = Arc::new(Mutex::new(None));
        // A call starting stops the model at once (its CPU is the call's); the form is filled again after the call.
        {
            let (ic, server) = (ic.clone(), server.clone());
            let _ = std::thread::Builder::new().name("call-form-guard".into()).spawn(move || loop {
                std::thread::sleep(Duration::from_millis(300));
                if ic.load(Relaxed) {
                    if let Some(mut s) = server.lock().unwrap().take() {
                        let _ = s.child.kill();
                        let _ = s.child.wait();
                        crate::log_info!("[form] a call started: the form model is stopped until it ends");
                    }
                }
            });
        }
        let _ = std::thread::Builder::new().name("call-form".into()).spawn(move || run(rx, ic, server));
        Self { tx, in_call }
    }

    /// Fill the form of the call whose files are `stem` (without extension) once no call is going on.
    pub fn queue(&self, stem: &Path) {
        self.queue_call(stem, "");
    }

    /// The same, for the call `call_id` (the Admin Server's id for it; "" when not known). The form file says
    /// "pending" until it is filled; a call id it already has is kept.
    pub fn queue_call(&self, stem: &Path, call_id: &str) {
        self.queue_with(stem, call_id, None);
    }

    /// The same, with questions asked only about this call (from the Admin Server's call page), filled after the
    /// form's own. Questions asked earlier about this call are kept.
    pub fn queue_with(&self, stem: &Path, call_id: &str, extra: Option<&[Field]>) {
        let path = form_path(stem);
        let old = read_value(&path);
        let id = if call_id.is_empty() { old.get("call_id").and_then(Value::as_str).unwrap_or("").to_string() } else { call_id.to_string() };
        let mut v = json!({"status": "pending", "reviewed": false});
        if !id.is_empty() {
            v["call_id"] = json!(id);
        }
        let mut asked = old.get("extra_form").and_then(parse_fields).unwrap_or_default();
        for f in extra.unwrap_or(&[]) {
            asked.retain(|a| a.key != f.key);
            asked.push(f.clone());
        }
        if !asked.is_empty() {
            v["extra_form"] = form_value(&asked);
        }
        write_json(&path, &v);
        let _ = self.tx.send(stem.to_path_buf());
    }

    /// A call is going on (no form work then).
    pub fn set_in_call(&self, on: bool) {
        self.in_call.store(on, Relaxed);
    }
}

fn run(rx: mpsc::Receiver<PathBuf>, in_call: Arc<AtomicBool>, server: Arc<Mutex<Option<Server>>>) {
    let mut queue: std::collections::VecDeque<PathBuf> = std::collections::VecDeque::new();
    let mut last_work = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(stem) => {
                if !queue.contains(&stem) {
                    queue.push_back(stem);
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        while let Ok(stem) = rx.try_recv() {
            if !queue.contains(&stem) {
                queue.push_back(stem);
            }
        }
        if queue.is_empty() || in_call.load(Relaxed) {
            if last_work.elapsed() > IDLE_STOP {
                if let Some(mut s) = server.lock().unwrap().take() {
                    let _ = s.child.kill();
                    let _ = s.child.wait();
                    crate::log_info!("[form] model stopped (idle)");
                }
            }
            continue;
        }
        let stem = queue.pop_front().unwrap();
        match fill(&stem, &in_call, &server) {
            Ok(()) => {}
            Err(Retry) => queue.push_front(stem),
        }
        last_work = Instant::now();
    }
    if let Some(mut s) = server.lock().unwrap().take() {
        let _ = s.child.kill();
    }
}

/// The work was cut short by a call: try again after it.
struct Retry;

fn read_value(path: &Path) -> Value {
    std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}))
}

/// Sends a filled (or checked) form to the Admin Server, when its policy asks for forms and the call's id is known.
/// Any process (the engine sends it on).
pub fn send(v: &Value) {
    let Some(call_id) = v.get("call_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return };
    if v.get("status").and_then(Value::as_str) == Some("pending") || !crate::server_link::policy::settings().form_upload {
        return;
    }
    let pick = |k: &str| v.get(k).cloned().unwrap_or(Value::Null);
    crate::server_link::outbox::drop_event(
        "call.form",
        json!({"call_id": call_id, "status": pick("status"), "reviewed": pick("reviewed"), "fields": pick("fields"),
               "form": pick("form"), "model": pick("model"), "error": pick("error")}),
    );
}

/// The Admin Server asked for the form of its call `call_id` (that started at `start_ms`, unix ms): the form this PC
/// has is sent again, else the call's transcript is found (by the call id kept with its form, else by when its file
/// was made) and the form filled between calls, then sent. Ok = what to report.
/// The form plus questions asked about one call (an asked question with the form's key replaces it). Pure.
pub fn with_extra(mut form: Vec<Field>, extra: &[Field]) -> Vec<Field> {
    for f in extra {
        form.retain(|x| x.key != f.key);
        form.push(f.clone());
    }
    form
}

pub fn fill_for_server(call_id: &str, start_ms: u64, extra: &[Field]) -> Result<String, String> {
    let rule = crate::server_link::policy::current().map_or(crate::license_gate::Mode::Agent, |p| p.rules().call_form);
    if !enabled(rule, crate::settings::load().call_form_on) {
        return Err("the call form is switched off on this PC".into());
    }
    if call_id.is_empty() {
        return Err("no call id".into());
    }
    let dir = crate::setup::app_data_dir().join("transcripts");
    let stem = find_call(&dir, call_id, start_ms).ok_or("this call's transcript is not on the PC (deleted, or the live transcript was off)")?;
    let path = form_path(&stem);
    let v = read_value(&path);
    let had = v.get("extra_form").and_then(parse_fields).unwrap_or_default();
    let now = with_extra(with_extra(load_form(), &had), extra);
    let same = v.get("form").and_then(parse_fields).is_some_and(|f| f == now);
    let filled = matches!(v.get("status").and_then(Value::as_str), Some("done")) || v.get("reviewed").and_then(Value::as_bool) == Some(true);
    if filled && same {
        let mut v = v;
        v["call_id"] = json!(call_id);
        write_json(&path, &v);
        send(&v);
        return Ok("sent the form this PC has".into());
    }
    worker().queue_with(&stem, call_id, Some(extra));
    Ok(if filled { "the questions changed: filling the form again (between calls)" } else { "filling the form (between calls); it is sent when done" }.into())
}

/// The call's files (stem) in `dir`: the one whose form has this call id, else the transcript made within 2 minutes
/// of `start_ms` (the files are made when the call starts; a little pre-roll and clock drift allowed).
pub fn find_call(dir: &Path, call_id: &str, start_ms: u64) -> Option<PathBuf> {
    let files: Vec<PathBuf> = std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).collect();
    for p in files.iter().filter(|p| p.to_string_lossy().ends_with(".form.json")) {
        if read_value(p).get("call_id").and_then(Value::as_str) == Some(call_id) {
            let s = p.to_string_lossy();
            return Some(PathBuf::from(s.trim_end_matches(".form.json")));
        }
    }
    if start_ms == 0 {
        return None;
    }
    let ms = |t: std::time::SystemTime| t.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_millis() as u64);
    files
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
        .filter_map(|p| {
            let m = std::fs::metadata(p).ok()?;
            let made = ms(m.created().or_else(|_| m.modified()).ok()?)?;
            Some((made.abs_diff(start_ms), p.with_extension("")))
        })
        .filter(|(d, _)| *d <= 120_000)
        .min_by_key(|(d, _)| *d)
        .map(|(_, s)| s)
}

fn fill(stem: &Path, in_call: &AtomicBool, server: &Mutex<Option<Server>>) -> Result<(), Retry> {
    let out = form_path(stem);
    let call_id = read_value(&out).get("call_id").and_then(Value::as_str).unwrap_or("").to_string();
    let asked = read_value(&out).get("extra_form").and_then(parse_fields).unwrap_or_default();
    let write_json = |path: &Path, v: &Value| {
        let mut v = v.clone();
        if !call_id.is_empty() {
            v["call_id"] = json!(call_id);
        }
        if !asked.is_empty() {
            v["extra_form"] = form_value(&asked); // asked about this call: kept for the next fill
        }
        write_json(path, &v);
        send(&v);
    };
    let jsonl = PathBuf::from(format!("{}.jsonl", stem.to_string_lossy()));
    let lines = read_jsonl(&std::fs::read_to_string(&jsonl).unwrap_or_default());
    let form = with_extra(load_form(), &asked);
    let found = found_for(&form, &rules(&lines));
    let base = |status: &str| json!({"status": status, "reviewed": false, "found_by_patterns": found.clone(), "form": form_value(&form)});
    if lines.is_empty() {
        let mut v = base("failed");
        v["error"] = json!("the call has no transcript");
        write_json(&out, &v);
        return Ok(());
    }
    let Some((exe, gguf)) = find_model() else {
        // Patterns only: better than nothing, and says why.
        let mut v = base("unavailable");
        v["fields"] = Value::Object(finish(&form, &Map::new(), &found, &lines));
        v["error"] = json!("the form model is not installed (form_model folder)");
        write_json(&out, &v);
        return Ok(());
    };
    let t0 = Instant::now();
    let port = match ensure_server(server, &exe, &gguf, in_call) {
        Ok(p) => p,
        Err(e) if in_call.load(Relaxed) => {
            crate::log_info!("[form] waiting for the call to end ({e})");
            return Err(Retry);
        }
        Err(e) => {
            crate::log_error!("[form] the form model did not start: {e}");
            let mut v = base("failed");
            v["fields"] = Value::Object(finish(&form, &Map::new(), &found, &lines));
            v["error"] = json!(format!("the form model did not start: {e}"));
            write_json(&out, &v);
            return Ok(());
        }
    };
    let text = focused(&lines, FOCUSED_CHARS);
    let body = request_body(&form, &text).to_string();
    let answer = http(port, "POST", "/v1/chat/completions", Some(&body), Duration::from_secs(600));
    if in_call.load(Relaxed) {
        return Err(Retry);
    }
    let model_fields = match answer {
        Ok((200, b)) => serde_json::from_str::<Value>(&b)
            .ok()
            .and_then(|v| v.pointer("/choices/0/message/content").and_then(Value::as_str).map(str::to_string))
            .and_then(|c| parse_answer(&c)),
        Ok((code, b)) => {
            crate::log_error!("[form] the model answered {code}: {}", b.chars().take(200).collect::<String>());
            None
        }
        Err(e) => {
            crate::log_error!("[form] no answer from the model: {e}");
            if let Some(mut s) = server.lock().unwrap().take() {
                let _ = s.child.kill();
            }
            None
        }
    };
    let mut v = base(if model_fields.is_some() { "done" } else { "failed" });
    v["fields"] = Value::Object(finish(&form, model_fields.as_ref().unwrap_or(&Map::new()), &found, &lines));
    v["secs"] = json!(t0.elapsed().as_secs());
    v["model"] = json!(gguf.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default());
    if model_fields.is_none() {
        v["error"] = json!("the model did not answer; only the patterns' values are filled");
    }
    write_json(&out, &v);
    crate::log_info!("[form] filled in {} s ({} transcript chars): {}", t0.elapsed().as_secs(), text.len(), out.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
    Ok(())
}

/// Starts llama-server if it is not running (idle CPU priority, no window, 2 threads) and waits until it answers.
fn ensure_server(server: &Mutex<Option<Server>>, exe: &Path, gguf: &Path, in_call: &AtomicBool) -> Result<u16, String> {
    let mut g = server.lock().unwrap();
    if let Some(s) = g.as_mut() {
        if s.child.try_wait().ok().flatten().is_none() {
            return Ok(s.port);
        }
        *g = None;
    }
    let port = std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).map(|a| a.port()).map_err(|e| e.to_string())?;
    let threads = std::env::var("CALL_FORM_THREADS").ok().and_then(|t| t.parse::<usize>().ok()).unwrap_or(2).max(1);
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["-m", &gguf.to_string_lossy(), "--host", "127.0.0.1", "--port", &port.to_string()])
        .args(["-t", &threads.to_string(), "-tb", &threads.to_string(), "-c", "4096", "-np", "1"])
        .args(["--jinja", "--no-webui", "--reasoning", "off"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const IDLE_PRIORITY_CLASS: u32 = 0x0000_0040;
        cmd.creation_flags(CREATE_NO_WINDOW | IDLE_PRIORITY_CLASS);
    }
    let child = cmd.spawn().map_err(|e| format!("{}: {e}", exe.display()))?;
    *g = Some(Server { child, port });
    drop(g);
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(180) {
        if in_call.load(Relaxed) {
            return Err("a call started".into());
        }
        if matches!(http(port, "GET", "/health", None, Duration::from_secs(2)), Ok((200, _))) {
            crate::log_info!("[form] model ready in {} ms ({threads} threads)", t0.elapsed().as_millis());
            return Ok(port);
        }
        let exited = server.lock().unwrap().as_mut().map(|s| s.child.try_wait().ok().flatten().is_some()).unwrap_or(true);
        if exited {
            *server.lock().unwrap() = None;
            return Err("llama-server exited".into());
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    if let Some(mut s) = server.lock().unwrap().take() {
        let _ = s.child.kill();
    }
    Err("llama-server did not become ready in 3 minutes".into())
}

// ------------------------------------------------------------------------------------------------------------------
// The window's side: read, edit, save, copy
// ------------------------------------------------------------------------------------------------------------------

/// A call form as the window shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Shown {
    pub path: PathBuf,
    pub status: String,
    pub reviewed: bool,
    pub error: Option<String>,
    /// (key, label, value as text)
    pub rows: Vec<(String, String, String)>,
    /// The choices of each row (empty for free text), for showing what is allowed.
    pub options: Vec<Vec<String>>,
}

fn as_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// The form file at `path` with the form's labels. None when it cannot be read.
pub fn read_shown(path: &Path, form: &[Field]) -> Option<Shown> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let own = v.get("form").and_then(parse_fields).filter(|f| !f.is_empty());
    let form = own.as_deref().unwrap_or(form);
    let fields = v.get("fields").cloned().unwrap_or(json!({}));
    Some(Shown {
        path: path.to_path_buf(),
        status: v.get("status").and_then(Value::as_str).unwrap_or("pending").to_string(),
        reviewed: v.get("reviewed").and_then(Value::as_bool).unwrap_or(false),
        error: v.get("error").and_then(Value::as_str).map(str::to_string),
        rows: form.iter().map(|f| (f.key.clone(), f.label.clone(), as_text(fields.get(&f.key)))).collect(),
        options: form.iter().map(|f| f.options.clone()).collect(),
    })
}

/// Just the status of a form file ("pending", "done", ...; "reviewed" once saved by the agent), for the list.
pub fn status_of(path: &Path) -> Option<String> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    if v.get("reviewed").and_then(Value::as_bool) == Some(true) {
        return Some("reviewed".into());
    }
    v.get("status").and_then(Value::as_str).map(str::to_string)
}

/// Saves the agent's corrected values (marked reviewed; what the model and patterns found is kept beside them).
pub fn save_shown(s: &Shown, form: &[Field]) -> std::io::Result<()> {
    let mut v: Value = std::fs::read_to_string(&s.path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}));
    if let Some(old) = v.get("fields").cloned() {
        if v.get("fields_before_review").is_none() {
            v["fields_before_review"] = old;
        }
    }
    let own = v.get("form").and_then(parse_fields).filter(|f| !f.is_empty());
    let form = own.as_deref().unwrap_or(form);
    let mut fields = Map::new();
    for (key, _, val) in &s.rows {
        let kind = form.iter().find(|f| &f.key == key).map(|f| f.kind).unwrap_or(Kind::Text);
        let val = val.trim();
        fields.insert(
            key.clone(),
            if val.is_empty() {
                if kind == Kind::Multi { json!([]) } else { Value::Null }
            } else if kind == Kind::Multi {
                Value::Array(val.split(',').map(|x| Value::String(x.trim().to_string())).filter(|x| x.as_str() != Some("")).collect())
            } else {
                Value::String(val.to_string())
            },
        );
    }
    v["fields"] = Value::Object(fields);
    v["reviewed"] = json!(true);
    if v.get("status").is_none() {
        v["status"] = json!("done");
    }
    let tmp = s.path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&v).unwrap_or_default())?;
    std::fs::rename(&tmp, &s.path)?;
    send(&v); // the checked answers replace the model's on the Admin Server
    Ok(())
}

/// "Label: value" lines for pasting into a CRM or a note.
pub fn copy_text(s: &Shown) -> String {
    s.rows.iter().map(|(_, label, val)| format!("{label}: {val}")).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn l(side: &str, secs: u32, text: &str) -> Line {
        Line { side: side.into(), secs, text: text.into() }
    }

    #[test]
    fn spoken_numbers_become_digits_and_nothing_else_changes() {
        assert_eq!(spoken_digits("five zero zero five two"), "50052");
        assert_eq!(spoken_digits("it's ninety nine sixty one ginger ridge"), "it's 9961 ginger ridge");
        assert_eq!(spoken_digits("double five one"), "551");
        assert_eq!(spoken_digits("one hundred"), "100");
        assert_eq!(spoken_digits("BeverlyMullings23@Gmail.com and (347) 420-5669"), "BeverlyMullings23@Gmail.com and (347) 420-5669");
        assert_eq!(spoken_digits("I have one question"), "I have one question", "a single number word stays a word");
    }

    #[test]
    fn spelled_letters_and_fillers() {
        assert_eq!(clean("b as in boy, r as in Romeo, e"), "b, r, e");
        assert_eq!(clean("Uh-huh. Okay. My name is Sam"), "My name is Sam");
    }

    #[test]
    fn patterns_find_the_customer_number_not_the_agents_line() {
        let lines = [
            l("Agent", 300, "Your best callback number gonna be (563) 513-4659. That's correct?"),
            l("Caller", 305, "Correct."),
            l("Agent", 320, "You can note down my direct line number. It's gonna be (866) 995-8941."),
        ];
        let r = rules(&lines);
        assert_eq!(r.get("phone_number").and_then(Value::as_str), Some("5635134659"));
    }

    #[test]
    fn patterns_find_email_zip_and_state() {
        let lines = [
            l("Caller", 20, "My address is 5618 Avenue H, Brooklyn, New York 11234."),
            l("Agent", 600, "Sharing it over the email address, which is BeverlyMullings23@Gmail.com. Yes."),
            l("Caller", 700, "and the zip code is five zero zero five two"),
        ];
        let r = rules(&lines);
        assert_eq!(r.get("email").and_then(Value::as_str), Some("beverlymullings23@gmail.com"));
        assert_eq!(r.get("zip_code").and_then(Value::as_str), Some("50052"), "the later, corrected zip wins");
        assert_eq!(r.get("state").and_then(Value::as_str), Some("NY"));
    }

    #[test]
    fn state_names_and_codes() {
        assert_eq!(state_code("New York"), Some("NY"));
        assert_eq!(state_code("US-ar"), Some("AR"));
        assert_eq!(state_code("ia"), Some("IA"));
        assert_eq!(state_code("Narnia"), None);
    }

    #[test]
    fn focused_keeps_the_opening_and_answers_in_call_order() {
        let mut lines = vec![l("Agent", 2, "Thank you for calling. My name is Sam."), l("Caller", 6, "I want internet.")];
        for i in 0..50 {
            lines.push(l("Agent", 100 + i * 10, "Let me check that for you."));
        }
        lines.push(l("Agent", 700, "What's the zip code?"));
        lines.push(l("Caller", 705, "52001"));
        let f = focused(&lines, 3600);
        assert!(f.starts_with("Agent: Thank you for calling."));
        assert!(f.contains("Caller: 52001"));
        assert!(f.contains("..."), "a gap where lines were left out");
        assert!(!f.contains("Let me check that for you.\nAgent: Let me check"), "the filler middle is not sent");
        assert!(focused(&lines, 60).len() <= 60);
    }

    #[test]
    fn finish_drops_the_caller_as_account_holder_and_the_agents_name() {
        let form = default_form();
        let lines = [l("Agent", 1, "Thank you for calling, you're speaking with Kurt. How can I help?")];
        let model = serde_json::from_value::<Map<String, Value>>(json!({
            "caller_name": "Kurt", "account_holder_name": "Brenda Gann", "state": "Arkansas",
            "call_reason": "not_an_option", "services": ["tv", "radio"], "email": "brendagann0917@gmail.com"
        })).unwrap();
        let found = serde_json::from_value::<Map<String, Value>>(json!({"email": "0917@gmail.com", "zip_code": "72936"})).unwrap();
        let f = finish(&form, &model, &found, &lines);
        assert_eq!(f["caller_name"], Value::Null, "the agent's own name");
        assert_eq!(f["account_holder_name"], json!("Brenda Gann"));
        assert_eq!(f["state"], json!("AR"));
        assert_eq!(f["call_reason"], Value::Null, "not one of the choices");
        assert_eq!(f["services"], json!(["tv"]));
        assert_eq!(f["email"], json!("brendagann0917@gmail.com"), "the model's full email beats the pattern's fragment");
        assert_eq!(f["zip_code"], json!("72936"));

        let model = serde_json::from_value::<Map<String, Value>>(json!({"caller_name": "Charles Kane", "account_holder_name": "Charles"})).unwrap();
        assert_eq!(finish(&form, &model, &Map::new(), &[])["account_holder_name"], Value::Null, "just the caller again");
    }

    #[test]
    fn the_request_holds_the_answer_to_the_form() {
        let b = request_body(&default_form(), "Agent: hi");
        let schema = &b["response_format"]["json_schema"]["schema"];
        assert_eq!(schema["properties"]["call_reason"]["enum"][0], json!("no_service_outage"));
        assert_eq!(schema["required"].as_array().unwrap().len(), default_form().len());
        assert_eq!(b["chat_template_kwargs"]["enable_thinking"], json!(false));
    }

    #[test]
    fn answers_parse_with_or_without_thinking() {
        assert_eq!(parse_answer("<think>x</think>\n{\"a\": 1}").unwrap()["a"], json!(1));
        assert_eq!(parse_answer("Here: {\"a\": null} done").unwrap()["a"], Value::Null);
        assert!(parse_answer("no json").is_none());
    }

    #[test]
    fn transcript_lines_and_form_file_names() {
        let j = "{\"meta\":\"Call 2026\"}\n{\"at\":\"00:02\",\"secs\":2,\"side\":\"Agent\",\"text\":\"Hello\"}\n{\"secs\":5,\"side\":\"Caller\",\"text\":\" \"}\n";
        assert_eq!(read_jsonl(j), vec![l("Agent", 2, "Hello")]);
        assert_eq!(form_path(Path::new("C:/t/2026-12-07_call_eyeBeam.wav")), PathBuf::from("C:/t/2026-12-07_call_eyeBeam.form.json"));
        assert_eq!(form_path(Path::new("C:/t/2026-12-07_call")), PathBuf::from("C:/t/2026-12-07_call.form.json"));
    }

    #[test]
    fn a_bpo_form_file_parses_and_a_broken_one_does_not() {
        let f = parse_form(r#"{"fields":[{"key":"plan","label":"Plan","type":"choice","options":["basic","pro"]},{"key":"notes"}]}"#).unwrap();
        assert_eq!(f[0].kind, Kind::Choice);
        assert_eq!(f[1].label, "notes");
        assert!(parse_form(r#"{"fields":[{"key":"plan","type":"choice"}]}"#).is_none(), "a choice without options");
        assert!(parse_form("not json").is_none());
    }

    #[test]
    fn saving_keeps_what_the_model_said_and_marks_it_reviewed() {
        let dir = std::env::temp_dir().join(format!("clearspeak-form-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("x_call.form.json");
        std::fs::write(&p, r#"{"status":"done","reviewed":false,"fields":{"caller_name":"Charls","services":["tv"]}}"#).unwrap();
        let form = default_form();
        let mut s = read_shown(&p, &form).unwrap();
        assert_eq!(status_of(&p).as_deref(), Some("done"));
        s.rows.iter_mut().find(|r| r.0 == "caller_name").unwrap().2 = "Charles".into();
        s.rows.iter_mut().find(|r| r.0 == "services").unwrap().2 = "tv, internet".into();
        save_shown(&s, &form).unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["fields"]["caller_name"], json!("Charles"));
        assert_eq!(v["fields"]["services"], json!(["tv", "internet"]));
        assert_eq!(v["fields_before_review"]["caller_name"], json!("Charls"));
        assert_eq!(status_of(&p).as_deref(), Some("reviewed"));
        assert!(copy_text(&read_shown(&p, &form).unwrap()).contains("Caller name: Charles"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn admin_questions_get_the_pattern_answers_by_type() {
        let form = parse_fields(&json!([
            {"key": "cb", "label": "Callback number", "type": "phone"},
            {"key": "mail", "label": "Email", "type": "email"},
            {"key": "pin", "label": "Postcode", "type": "zip"},
            {"key": "why", "label": "Reason", "type": "choice", "options": ["billing", "other"]}
        ]))
        .unwrap();
        let lines = vec![l("Caller", 5, "my callback number is five six three five one three four six five nine and the zip is 52001")];
        let live = live(&form, &lines);
        assert_eq!(live, vec![("Callback number".to_string(), "5635134659".to_string()), ("Postcode".to_string(), "52001".to_string())]);
        let done = finish(&form, &Map::new(), &found_for(&form, &rules(&lines)), &lines);
        assert_eq!((done["cb"].as_str(), done["pin"].as_str(), &done["why"]), (Some("5635134659"), Some("52001"), &Value::Null));
        assert!(parse_fields(&json!([{"key": "x", "type": "choice"}])).is_none(), "a choice needs options");
    }

    #[test]
    fn a_call_keeps_the_questions_it_was_filled_with() {
        let form = vec![field("cb", "Callback number", Kind::Phone, "", &[]), field("why", "Reason", Kind::Multi, "", &["a", "b"])];
        assert_eq!(parse_fields(&form_value(&form)).unwrap(), form, "the form survives the trip through JSON");
        let dir = std::env::temp_dir().join(format!("cs-form-own-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("x_call.form.json");
        write_json(&p, &json!({"status": "done", "fields": {"cb": "5551234567", "why": ["a"]}, "form": form_value(&form)}));
        // The admin has changed the questions since: the call still shows its own.
        let shown = read_shown(&p, &default_form()).unwrap();
        assert_eq!(shown.rows.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["Callback number", "Reason"]);
        let mut edited = shown.clone();
        edited.rows[1].2 = "a, b".into();
        save_shown(&edited, &default_form()).unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["fields"]["why"], json!(["a", "b"]), "the multi answer is saved as a list by the call's own form");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_server_s_call_is_found_by_its_id_or_by_when_it_started() {
        let dir = std::env::temp_dir().join(format!("cs-form-find-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("2026-12-07_10-00-00_call");
        let b = dir.join("2026-12-07_11-00-00_call");
        std::fs::write(a.with_extension("jsonl"), "{}\n").unwrap();
        std::fs::write(b.with_extension("jsonl"), "{}\n").unwrap();
        write_json(&form_path(&b), &json!({"status": "done", "call_id": "CALL-B"}));
        assert_eq!(find_call(&dir, "CALL-B", 0), Some(b.clone()), "by the id kept with its form");
        let made = std::fs::metadata(a.with_extension("jsonl")).unwrap().created().unwrap();
        let ms = made.duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        // Both files were just made: the nearer start time wins, and nothing is found hours away.
        assert!(find_call(&dir, "CALL-A", ms + 5_000).is_some());
        assert_eq!(find_call(&dir, "CALL-A", ms + 3_600_000), None);
        assert_eq!(find_call(&dir, "CALL-A", 0), None, "no id match and no start time: nothing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn questions_asked_about_one_call_join_the_form() {
        let form = vec![field("cb", "Callback", Kind::Phone, "", &[]), field("why", "Reason", Kind::Text, "", &[])];
        let asked = vec![field("ask_claim", "Claim number given?", Kind::Choice, "", &["yes", "no"]), field("why", "Why exactly", Kind::Text, "", &[])];
        let all = with_extra(form, &asked);
        assert_eq!(all.iter().map(|f| f.key.as_str()).collect::<Vec<_>>(), vec!["cb", "ask_claim", "why"]);
        assert_eq!(all[2].label, "Why exactly", "an asked question with the form's key replaces it");
        let body = request_body(&all, "Agent: hi");
        assert_eq!(body["response_format"]["json_schema"]["schema"]["properties"]["ask_claim"]["enum"], json!(["yes", "no"]));
    }
}
