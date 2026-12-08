//! Joins the pieces of one spoken sentence back into one transcript line.
//!
//! The sentence cutter ends a piece at a pause, and people pause in the middle of a sentence when they read out a
//! number, a card or an address. On real calls "7555 132nd Street North, Seminole, Florida 33776" came out as five
//! lines, and each piece, transcribed alone, also got its digits grouped wrong ("75 5532nd"). So a finished piece is
//! not published at once: per side the last one stays *open* for a moment, and when the same side goes on soon enough
//! the two are transcribed again together (with the real pause between them kept as silence), which gets the words
//! and the digit groups right, and become one line.
//!
//! Lines are append-only once published (the window takes new lines by count), so nothing here ever changes a
//! published line: a line is only published once it can no longer grow.
//!
//! Rules (all times are seconds since start, from the audio itself):
//! - a piece joins the open line of the same side when it starts at most [`JOIN_GAP_S`] after it ended AND the open
//!   line's last piece (as read on its own) is not a finished sentence (no `.` `?` `!` at the end), or there is a
//!   number on either side of the join, or that piece has fewer than [`FEW_WORDS`] words; the rest of a piece cut at
//!   10 s always joins. The last piece, not the whole line read again: an address goes on in short pieces
//!   ("Street North." "Seminole," "Florida") after a line that already reads like a finished sentence;
//! - a joined line holds at most [`MAX_JOINED_S`] of audio; beyond that the open line is published and a new one
//!   starts;
//! - the open piece is published when [`JOIN_GAP_S`] pass without a continuation, when the other side starts a real
//!   sentence (more than [`SHORT_REPLY_WORDS`] words), or on [`Joiner::flush_all`] (call end, hold, switched off,
//!   Clear, speech dropped from the backlog);
//! - the other side's short replies ("okay", "yes") do not stop a join; they wait and are published after the line
//!   they were said in the middle of (lines go out in the order they began).
//!
//! The echo and copy checks run on each piece before it gets here: a dropped piece is never joined.

use crate::pipeline::Side;

/// Longest pause inside one line: the next piece must start within this of the open piece's end. Piece times include
/// the cutter's 300 ms look-back and 200 ms tail, so the silence actually heard may be up to 0.5 s longer.
pub const JOIN_GAP_S: f32 = 1.5;
/// Most audio in one joined line (seconds, pauses included): every join transcribes the whole line again, so this
/// also bounds the cost.
pub const MAX_JOINED_S: f32 = 15.0;
/// An open text with fewer words than this joins the next piece even when it ends with a full stop: the speech model
/// puts one after almost every short piece ("Seminole." "Florida.").
pub const FEW_WORDS: usize = 4;
/// A sentence of this many words or fewer is a short reply ("okay", "yes please"): it does not end the other side's
/// open line.
pub const SHORT_REPLY_WORDS: usize = 2;
/// Two pieces of different sides that overlap by less than this are taken as one after the other: piece times are
/// padded by the cutter's look-back and tail.
const PAD_S: f32 = 0.5;
const RATE: f32 = 16_000.0;

/// A transcribed piece that passed the echo and copy checks.
#[derive(Clone, Debug)]
pub struct Piece {
    pub side: Side,
    /// When it began and ended (seconds since start).
    pub start: f32,
    pub end: f32,
    /// Its 16 kHz audio (needed to transcribe it again together with the next piece).
    pub audio: Vec<f32>,
    pub text: String,
    /// The rest of a piece cut at 10 s: always joins the piece before it.
    pub continues: bool,
}

/// A line ready to publish.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    /// Seconds since start when its last piece ended.
    pub at: u32,
    pub side: Side,
    pub text: String,
}

struct Held {
    piece: Piece,
    /// The text of the line's last piece as read on its own (what the next piece's join is judged on).
    last: String,
    /// Still able to take a continuation.
    open: bool,
}

/// Holds pieces until they can no longer grow, see the module doc. Pure (time and the speech model are passed in),
/// so it is tested without audio.
#[derive(Default)]
pub struct Joiner {
    /// Not yet published, in the order they began. At most one open item per side.
    held: Vec<Held>,
    /// A call began or ended, or a hold began or ended, at this time: nothing said before it joins anything after.
    boundary: Option<f32>,
}

impl Joiner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Lines held back (not published yet).
    pub fn len(&self) -> usize {
        self.held.len()
    }

    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }

    /// Takes a transcribed piece. `transcribe` is the speech model (used to read a joined line again as a whole;
    /// `None` = failed, then the texts are simply put together). Returns the lines that are now final.
    pub fn add(&mut self, p: Piece, transcribe: &mut dyn FnMut(&[f32]) -> Option<String>) -> Vec<Line> {
        if p.text.trim().is_empty() {
            return self.ready();
        }
        // The other side starts a real sentence after its open line: that line is over. A short reply is not, and a
        // sentence said over it (both talking) is not either.
        if words(&p.text) > SHORT_REPLY_WORDS {
            for h in self.held.iter_mut().filter(|h| h.open && h.piece.side != p.side && p.start >= h.piece.end - PAD_S) {
                h.open = false;
            }
        }
        let open = self.held.iter().position(|h| h.open && h.piece.side == p.side);
        let p = match open {
            Some(i) if self.joins(&self.held[i], &p) => {
                self.held[i].last = p.text.clone();
                let o = &mut self.held[i].piece;
                let gap = (((p.start - o.end).max(0.0)) * RATE) as usize;
                let mut audio = std::mem::take(&mut o.audio);
                audio.resize(audio.len() + gap, 0.0);
                audio.extend_from_slice(&p.audio);
                o.text = transcribe(&audio).map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).unwrap_or_else(|| format!("{} {}", o.text.trim(), p.text.trim()));
                o.audio = audio;
                o.end = p.end;
                return self.ready();
            }
            Some(i) => {
                self.held[i].open = false;
                p
            }
            None => p,
        };
        let at = self.held.iter().rposition(|h| h.piece.start <= p.start).map_or(0, |i| i + 1);
        self.held.insert(at, Held { last: p.text.clone(), piece: p, open: true });
        self.ready()
    }

    /// Does `p` go on the open line `h` (same side)?
    fn joins(&self, h: &Held, p: &Piece) -> bool {
        let o = &h.piece;
        let gap = p.start - o.end;
        let samples = o.audio.len() + (gap.max(0.0) * RATE) as usize + p.audio.len();
        if samples as f32 > MAX_JOINED_S * RATE || gap > JOIN_GAP_S || self.boundary.is_some_and(|b| o.end <= b && p.end > b) {
            return false;
        }
        p.continues || !finished(&h.last) || number_at_join(&h.last, &p.text) || words(&h.last) < FEW_WORDS
    }

    /// Time passed (`now`, seconds since start). `may_continue(side, open_start, open_end)` tells whether a piece of
    /// that side that could still join is on its way (waiting to be transcribed, or being said right now). An open
    /// line with none, [`JOIN_GAP_S`] after it ended, is final.
    pub fn tick(&mut self, now: f32, may_continue: impl Fn(Side, f32, f32) -> bool) -> Vec<Line> {
        for h in self.held.iter_mut().filter(|h| h.open) {
            if now - h.piece.end > JOIN_GAP_S && !may_continue(h.piece.side, h.piece.start, h.piece.end) {
                h.open = false;
            }
        }
        self.ready()
    }

    /// Everything held is final now (call ended, hold, transcript switched off, Clear, speech dropped).
    pub fn flush_all(&mut self) -> Vec<Line> {
        self.held.iter_mut().for_each(|h| h.open = false);
        self.ready()
    }

    /// A call began or ended or a hold began or ended at `at`: what is open is final, and nothing said before `at`
    /// joins anything said after it (the two belong to different call files, or one was said on hold).
    pub fn boundary(&mut self, at: f32) -> Vec<Line> {
        self.boundary = Some(at);
        self.flush_all()
    }

    /// The held lines as the live preview shows them: `(side, text)` in order.
    pub fn preview(&self) -> impl Iterator<Item = (Side, &str)> {
        self.held.iter().map(|h| (h.piece.side, h.piece.text.as_str()))
    }

    /// Publishes from the front while the front line is final: lines go out in the order they began, so a short reply
    /// said in the middle of the other side's line waits for it.
    fn ready(&mut self) -> Vec<Line> {
        let n = self.held.iter().take_while(|h| !h.open).count();
        self.held.drain(..n).map(|h| Line { at: h.piece.end.max(0.0) as u32, side: h.piece.side, text: h.piece.text.trim().to_string() }).collect()
    }
}

fn words(text: &str) -> usize {
    text.split_whitespace().count()
}

/// Ends like a finished sentence.
fn finished(text: &str) -> bool {
    text.trim_end().ends_with(['.', '?', '!'])
}

/// A number written in digits or as a spoken digit word ("seven", "forty", "double"). "oh" is left out here: it is
/// far more often "oh, okay" than a zero at the edge of a piece.
fn numberish(word: &str) -> bool {
    let w = word.trim_matches(|c: char| !c.is_alphanumeric()).to_ascii_lowercase();
    w.chars().any(|c| c.is_ascii_digit())
        || matches!(
            w.as_str(),
            "zero" | "one" | "two" | "three" | "four" | "five" | "six" | "seven" | "eight" | "nine" | "ten" | "eleven" | "twelve"
                | "thirteen" | "fourteen" | "fifteen" | "sixteen" | "seventeen" | "eighteen" | "nineteen" | "twenty" | "thirty"
                | "forty" | "fifty" | "sixty" | "seventy" | "eighty" | "ninety" | "hundred" | "thousand" | "double" | "triple"
        )
}

/// A number at the end of the open text or at the start of the next one.
fn number_at_join(open: &str, next: &str) -> bool {
    open.split_whitespace().last().is_some_and(numberish) || next.split_whitespace().next().is_some_and(numberish)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake speech model: every piece of test audio is a constant "word id" (1.0, 2.0, ...); silence is 0. It reads
    /// the words in order, like the real model reading the joined audio, and ends with a full stop.
    fn model(vocab: &'static [&'static str]) -> impl FnMut(&[f32]) -> Option<String> {
        move |a: &[f32]| {
            let mut out: Vec<&str> = Vec::new();
            let mut last = 0.0f32;
            for &x in a {
                if x != last && x != 0.0 {
                    out.push(vocab[x as usize - 1]);
                }
                last = x;
            }
            Some(format!("{}.", out.join(" ")))
        }
    }

    /// A piece saying vocab word `id` (one or more words) from `start` to `end`, transcribed alone like the model
    /// would: with a full stop.
    fn piece(side: Side, start: f32, end: f32, id: usize, vocab: &[&str]) -> Piece {
        Piece {
            side,
            start,
            end,
            audio: vec![id as f32; ((end - start) * RATE) as usize],
            text: format!("{}.", vocab[id - 1]),
            continues: false,
        }
    }

    fn nothing_coming(_: Side, _: f32, _: f32) -> bool {
        false
    }

    #[test]
    fn digits_read_with_one_second_pauses_make_one_line() {
        const V: &[&str] = &["my number is seven two seven", "three six five", "two three five eight"];
        let mut m = model(V);
        let mut j = Joiner::new();
        let mut out = Vec::new();
        out.extend(j.add(piece(Side::Caller, 0.0, 2.0, 1, V), &mut m));
        out.extend(j.add(piece(Side::Caller, 3.0, 4.5, 2, V), &mut m));
        out.extend(j.add(piece(Side::Caller, 5.5, 7.0, 3, V), &mut m));
        out.extend(j.tick(8.0, nothing_coming));
        assert!(out.is_empty(), "still within the pause: {out:?}");
        out.extend(j.tick(8.6, nothing_coming));
        assert_eq!(out, [Line { at: 7, side: Side::Caller, text: "my number is seven two seven three six five two three five eight.".into() }]);
        assert!(j.is_empty());
    }

    #[test]
    fn an_address_read_over_three_pauses_is_one_line() {
        const V: &[&str] = &["7555 132nd", "Street North", "Seminole,", "Florida 33776"];
        let mut m = model(V);
        let mut j = Joiner::new();
        let mut out = Vec::new();
        for (i, t) in [(0.0, 1.5), (2.5, 3.5), (4.6, 5.4), (6.4, 7.6)].iter().enumerate() {
            out.extend(j.add(piece(Side::Caller, t.0, t.1, i + 1, V), &mut m));
        }
        out.extend(j.flush_all());
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out[0].text, "7555 132nd Street North Seminole, Florida 33776.");
    }

    #[test]
    fn two_finished_sentences_two_seconds_apart_stay_two_lines() {
        const V: &[&str] = &["I can help you with that", "Let me pull up your account"];
        let mut m = model(V);
        let mut j = Joiner::new();
        let mut out = Vec::new();
        out.extend(j.add(piece(Side::Agent, 0.0, 2.0, 1, V), &mut m));
        out.extend(j.add(piece(Side::Agent, 4.0, 6.0, 2, V), &mut m));
        out.extend(j.flush_all());
        let texts: Vec<_> = out.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["I can help you with that.", "Let me pull up your account."]);
        // Close together but both finished sentences with no number at the join: not joined either.
        let mut j = Joiner::new();
        let mut out = j.add(piece(Side::Agent, 0.0, 2.0, 1, V), &mut m);
        out.extend(j.add(piece(Side::Agent, 2.8, 4.0, 2, V), &mut m));
        out.extend(j.flush_all());
        assert_eq!(out.len(), 2, "{out:?}");
    }

    #[test]
    fn the_other_sides_okay_in_the_middle_comes_after_the_joined_line() {
        const V: &[&str] = &["the card is four one four seven", "two o three eight", "okay"];
        let mut m = model(V);
        let mut j = Joiner::new();
        let mut out = Vec::new();
        out.extend(j.add(piece(Side::Caller, 0.0, 2.0, 1, V), &mut m));
        // The agent's "okay" ended before the caller's second half, so it is transcribed in between.
        out.extend(j.add(piece(Side::Agent, 2.2, 2.6, 3, V), &mut m));
        out.extend(j.add(piece(Side::Caller, 3.0, 4.5, 2, V), &mut m));
        assert!(out.is_empty(), "{out:?}");
        out.extend(j.tick(6.1, nothing_coming));
        let lines: Vec<_> = out.iter().map(|l| (l.side, l.text.as_str())).collect();
        assert_eq!(lines, [(Side::Caller, "the card is four one four seven two o three eight."), (Side::Agent, "okay.")]);
    }

    #[test]
    fn the_other_side_starting_a_real_sentence_ends_the_open_line() {
        const V: &[&str] = &["my number is", "what is your number please"];
        let mut m = model(V);
        let mut j = Joiner::new();
        let mut out = j.add(piece(Side::Caller, 0.0, 1.0, 1, V), &mut m);
        assert!(out.is_empty());
        out.extend(j.add(piece(Side::Agent, 1.4, 3.0, 2, V), &mut m));
        assert_eq!(out.len(), 1, "the caller's line goes out at once: {out:?}");
        assert_eq!(out[0].text, "my number is.");
    }

    #[test]
    fn a_ten_second_cut_through_a_number_is_joined_back() {
        const V: &[&str] = &["the card number is four one four seven two o three eight four two seven", "two eight four eight three"];
        let mut m = model(V);
        let mut j = Joiner::new();
        let mut first = piece(Side::Caller, 0.0, 10.0, 1, V);
        first.text = "The card number is 4147 2038 427.".into(); // the cut piece's own reading, a finished sentence
        let mut rest = piece(Side::Caller, 10.0, 12.0, 2, V);
        rest.continues = true;
        let mut out = j.add(first, &mut m);
        out.extend(j.add(rest, &mut m));
        out.extend(j.flush_all());
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out[0].text, "the card number is four one four seven two o three eight four two seven two eight four eight three.");
        assert_eq!(out[0].at, 12);
    }

    #[test]
    fn a_joined_line_stops_at_fifteen_seconds() {
        const V: &[&str] = &["a long sentence", "and more"];
        let mut m = model(V);
        let mut j = Joiner::new();
        let mut rest = piece(Side::Caller, 10.0, 16.0, 2, V);
        rest.continues = true;
        let mut out = j.add(piece(Side::Caller, 0.0, 10.0, 1, V), &mut m);
        out.extend(j.add(rest, &mut m));
        out.extend(j.flush_all());
        assert_eq!(out.len(), 2, "16 s would be over the cap: {out:?}");
    }

    #[test]
    fn a_line_waits_while_its_continuation_is_on_its_way() {
        const V: &[&str] = &["seven two seven", "three six five"];
        let mut m = model(V);
        let mut j = Joiner::new();
        let mut out = j.add(piece(Side::Agent, 0.0, 2.0, 1, V), &mut m);
        out.extend(j.tick(5.0, |side, _, end| side == Side::Agent && end == 2.0));
        assert!(out.is_empty(), "a piece that may join is still waiting to be transcribed");
        out.extend(j.add(piece(Side::Agent, 3.2, 4.5, 2, V), &mut m));
        out.extend(j.tick(6.1, nothing_coming));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text, "seven two seven three six five.");
    }

    #[test]
    fn held_lines_are_not_lost_when_everything_is_flushed() {
        const V: &[&str] = &["my zip is", "okay"];
        let mut m = model(V);
        let mut j = Joiner::new();
        j.add(piece(Side::Caller, 0.0, 1.0, 1, V), &mut m);
        j.add(piece(Side::Agent, 1.2, 1.5, 2, V), &mut m);
        assert_eq!(j.len(), 2);
        let out = j.flush_all();
        assert_eq!(out.len(), 2, "call end / switched off / Clear: both held lines come out");
        assert!(j.is_empty());
    }

    #[test]
    fn nothing_joins_across_a_call_end_or_a_hold() {
        const V: &[&str] = &["my number is", "seven two seven"];
        let mut m = model(V);
        let mut j = Joiner::new();
        let out = j.add(piece(Side::Caller, 0.0, 1.0, 1, V), &mut m);
        assert!(out.is_empty());
        assert_eq!(j.boundary(1.5).len(), 1, "the line said before the hold goes out");
        // A piece said before the hold but transcribed only now may still open a line; one said after does not join it.
        let mut out = j.add(piece(Side::Caller, 1.1, 1.4, 2, V), &mut m);
        out.extend(j.add(piece(Side::Caller, 2.0, 2.5, 2, V), &mut m));
        assert_eq!(out.len(), 1, "the piece from before the hold went out when the next one could not join it");
        out.extend(j.flush_all());
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn a_failed_reread_puts_the_texts_together() {
        const V: &[&str] = &["seven two seven", "three six five"];
        let mut j = Joiner::new();
        j.add(piece(Side::Agent, 0.0, 2.0, 1, V), &mut |_| None);
        j.add(piece(Side::Agent, 3.0, 4.0, 2, V), &mut |_| None);
        assert_eq!(j.flush_all()[0].text, "seven two seven. three six five.");
    }

    #[test]
    fn the_preview_shows_what_is_held() {
        const V: &[&str] = &["seven two seven"];
        let mut j = Joiner::new();
        j.add(piece(Side::Caller, 0.0, 1.0, 1, V), &mut model(V));
        assert_eq!(j.preview().collect::<Vec<_>>(), [(Side::Caller, "seven two seven.")]);
    }

    #[test]
    fn joining_rules() {
        assert!(finished("Florida.") && finished("really? ") && !finished("my number is"));
        assert!(number_at_join("my number is seven", "Thanks."));
        assert!(number_at_join("Call me on.", "727 365."));
        assert!(!number_at_join("Oh.", "Okay then."));
    }
}
