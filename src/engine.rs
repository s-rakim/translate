//! Translation session state, with no Windows or UI code so it can be tested.
//!
//! What the user types is split into segments (one sentence or one line each).
//! Each segment keeps the newest translation that has come back for it.
//!
//! The *live region* is the translated text already typed into the target app
//! for segments that may still change. [`Engine::pending_edit`] compares what
//! the target shows with what it should show and returns the backspaces and
//! text needed to fix it. Edits only ever happen at the end of the live
//! region, which is where the target app's caret is.
//!
//! Once a closed segment has its final translation typed, it is *frozen*: it
//! leaves the live region and is never touched again, so a long text never
//! needs long chains of backspaces.
//!
//! Two optional extras work on finished text:
//! - spelling: Google's spell check returns a corrected version of the text.
//!   Small, confident fixes to finished words are applied to the source
//!   (autocorrect; Backspace straight after undoes one), and every suggestion
//!   can be shown as an underline;
//! - polish: with the Claude add-on on, a closed sentence counts as final only
//!   once Claude has polished its translation (or given up), so the better
//!   translation replaces Google's before the sentence is locked in.
//!
//! All lengths count Unicode scalar values (`char`s), which is what one
//! Backspace removes in Windows text boxes.

use std::collections::HashSet;

const SENTENCE_END: &[char] = &['.', '!', '?', '…', '。', '！', '？', '؟', '।'];
const CLOSERS: &[char] = &['"', '\'', '”', '’', '»', ')', ']', '」', '』'];
/// `translated_source` marker after a language change: the old translation
/// stays visible (and typed) until the new one arrives, but never counts as final.
const STALE: &str = "\u{0}stale";
/// Earlier text sent to Claude with each sentence, for context.
const POLISH_CONTEXT_CHARS: usize = 400;

/// A mistake Claude found in a sentence.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Issue {
    /// Exact wrong text, as it appears in the sentence.
    pub original: String,
    pub suggestion: String,
    /// "spelling", "grammar", "punctuation" or "word choice".
    pub kind: String,
    pub note: String,
}

/// Something to underline in the overlay's source text.
#[derive(Debug, Clone, PartialEq)]
pub struct Mark {
    /// Char offsets into the source text shown.
    pub start: usize,
    pub end: usize,
    /// "corrected" for an autocorrect fix, otherwise the kind of mistake.
    pub kind: String,
    /// For "corrected", the text that was replaced.
    pub suggestion: String,
    pub note: String,
}

impl Mark {
    fn shifted(mut self, by: isize) -> Mark {
        self.start = (self.start as isize + by) as usize;
        self.end = (self.end as isize + by) as usize;
        self
    }

    fn overlaps(&self, other: &Mark) -> bool {
        self.start < other.end && other.start < self.end
    }
}

/// An autocorrect fix applied to a segment's source.
#[derive(Debug, Clone, PartialEq)]
struct Fix {
    start: usize,
    end: usize,
    original: String,
    replacement: String,
}

#[derive(Debug, Clone)]
struct Undo {
    seg_id: u64,
    before: String,
    after: String,
    originals: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Segment {
    pub id: u64,
    pub source: String,
    /// Typed literally after the translation, e.g. "\n".
    pub suffix: String,
    pub closed: bool,
    pub translation: String,
    /// The source text `translation` belongs to.
    pub translated_source: Option<String>,
    pub applied_seq: u64,
    pub requested_source: Option<String>,
    /// Google's spell check: (text checked, corrected text).
    spell: Option<(String, String)>,
    spell_seq: u64,
    fixes: Vec<Fix>,
    pub issues: Vec<Issue>,
    /// `applied_seq` of the translation sent to Claude.
    polish_token: Option<u64>,
    /// Claude answered (or polishing was skipped) for the current translation.
    pub polish_done: bool,
    /// The translation came from Claude.
    pub polished: bool,
}

impl Segment {
    fn new(id: u64) -> Self {
        Segment { id, ..Default::default() }
    }

    pub fn output(&self) -> String {
        format!("{}{}", self.translation, self.suffix)
    }

    /// True once there is something worth typing (maybe for older text).
    pub fn ready(&self) -> bool {
        self.translated_source.is_some() || self.source.trim().is_empty()
    }

    /// Closed, with the translation of exactly its text.
    pub fn final_translation(&self) -> bool {
        self.closed && self.translated_source.as_deref() == Some(self.source.as_str())
    }

    fn needs_polish(&self) -> bool {
        !self.source.trim().is_empty()
    }

    /// Final: may be locked in. With `polish`, Claude must have answered too.
    pub fn settled(&self, polish: bool) -> bool {
        self.final_translation() && (!polish || self.polish_done || !self.needs_polish())
    }
}

/// A translation to ask for: segment id, sequence number, source text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub seg_id: u64,
    pub seq: u64,
    pub text: String,
}

/// A finished sentence for Claude to polish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolishJob {
    pub seg_id: u64,
    pub token: u64,
    pub source: String,
    pub draft: String,
    pub context_source: String,
    pub context_target: String,
}

/// What the overlay shows.
#[derive(Debug, Clone, PartialEq)]
pub struct View {
    pub source: String,
    pub target: String,
    pub marks: Vec<Mark>,
}

/// Number of leading `char`s two strings share.
pub fn common_prefix_len(a: &str, b: &str) -> usize {
    a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count()
}

/// The last `n` chars of `s`.
pub fn tail_chars(s: &str, n: usize) -> &str {
    let count = s.chars().count();
    if count <= n {
        return s;
    }
    let (i, _) = s.char_indices().nth(count - n).expect("index exists");
    &s[i..]
}

/// `s` without its first `n` chars.
fn skip_chars(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[i..],
        None => "",
    }
}

fn byte_at(s: &str, char_idx: usize) -> usize {
    s.char_indices().nth(char_idx).map_or(s.len(), |(i, _)| i)
}

/// Chars `start..end` of `s`.
fn char_slice(s: &str, start: usize, end: usize) -> &str {
    &s[byte_at(s, start)..byte_at(s, end)]
}

/// Char index of `needle` in `hay`, searching from char `from`.
fn find_chars(hay: &str, needle: &str, from: usize) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    let start = byte_at(hay, from);
    hay[start..].find(needle).map(|i| hay[..start + i].chars().count())
}

fn ends_sentence(text: &str) -> bool {
    text.trim_end_matches(CLOSERS)
        .chars()
        .next_back()
        .is_some_and(|c| SENTENCE_END.contains(&c))
}

/// Edit distance counting a swap of two neighbouring letters as one edit.
pub fn osa_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (n, m) = (a.len(), b.len());
    let mut d = vec![vec![0usize; m + 1]; n + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for j in 0..=m {
        d[0][j] = j;
    }
    for i in 1..=n {
        for j in 1..=m {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            d[i][j] = (d[i - 1][j] + 1).min(d[i][j - 1] + 1).min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d[i][j] = d[i][j].min(d[i - 2][j - 2] + 1);
            }
        }
    }
    d[n][m]
}

/// Words with their char offsets.
fn words(s: &str) -> Vec<(usize, usize, &str)> {
    let mut out = Vec::new();
    let mut start: Option<(usize, usize)> = None; // (char idx, byte idx)
    let mut ci = 0;
    for (bi, c) in s.char_indices() {
        if c.is_whitespace() {
            if let Some((sc, sb)) = start.take() {
                out.push((sc, ci, &s[sb..bi]));
            }
        } else if start.is_none() {
            start = Some((ci, bi));
        }
        ci += 1;
    }
    if let Some((sc, sb)) = start {
        out.push((sc, ci, &s[sb..]));
    }
    out
}

/// A difference between some text and its spell-checked version.
#[derive(Debug, Clone, PartialEq)]
pub struct Hunk {
    /// Char offsets into the checked text.
    pub start: usize,
    pub end: usize,
    pub original: String,
    pub replacement: String,
    pub words: usize,
    pub replacement_words: usize,
}

impl Hunk {
    fn case_only(&self) -> bool {
        self.original.to_lowercase() == self.replacement.to_lowercase()
    }

    /// Small enough to fix without asking: one word, one or two edits.
    pub fn confident(&self) -> bool {
        if self.words != 1 || self.replacement_words > 2 || self.case_only() {
            return false;
        }
        let o = &self.original;
        if !o.chars().any(char::is_alphabetic)
            || o.chars().any(|c| c.is_ascii_digit() || "@/\\:#_".contains(c))
            || (o.chars().count() > 1 && o.chars().all(|c| !c.is_lowercase()))
        {
            return false; // numbers, links, handles, acronyms
        }
        let dist = osa_distance(&o.to_lowercase(), &self.replacement.to_lowercase());
        dist <= 2 && dist <= (o.chars().count() / 3).max(1)
    }
}

/// Word-level differences between `base` and `corrected` (insertions and
/// deletions are left out; only replaced words count).
pub fn spelling_hunks(base: &str, corrected: &str) -> Vec<Hunk> {
    let a = words(base);
    let b = words(corrected);
    let (n, m) = (a.len(), b.len());
    if n > 300 || m > 300 {
        return Vec::new();
    }
    let mut lcs = vec![vec![0u16; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if a[i].2 == b[j].2 { lcs[i + 1][j + 1] + 1 } else { lcs[i + 1][j].max(lcs[i][j + 1]) };
        }
    }
    let same = |i: usize, j: usize| i < n && j < m && a[i].2 == b[j].2;
    let (mut i, mut j) = (0, 0);
    let mut hunks = Vec::new();
    while i < n || j < m {
        if same(i, j) {
            i += 1;
            j += 1;
            continue;
        }
        let (i0, j0) = (i, j);
        while (i < n || j < m) && !same(i, j) {
            if j < m && (i == n || lcs[i][j + 1] >= lcs[i + 1][j]) {
                j += 1;
            } else {
                i += 1;
            }
        }
        if i > i0 && j > j0 {
            let (start, end) = (a[i0].0, a[i - 1].1);
            hunks.push(Hunk {
                start,
                end,
                original: char_slice(base, start, end).to_string(),
                replacement: char_slice(corrected, b[j0].0, b[j - 1].1).to_string(),
                words: i - i0,
                replacement_words: j - j0,
            });
        }
    }
    hunks
}

#[derive(Debug)]
pub struct Engine {
    pub split_sentences: bool,
    pub history_chars: usize,
    /// Claude add-on on: closed sentences wait for their polish.
    pub polish: bool,
    /// Apply confident spelling fixes to finished words.
    pub autocorrect: bool,
    /// Underline likely mistakes.
    pub flag_mistakes: bool,
    next_id: u64,
    /// Last request sequence number handed out.
    seq: u64,
    pub segments: Vec<Segment>,
    /// What we have typed into the target for the live region.
    pub typed: String,
    pub history_source: String,
    pub history_target: String,
    history_marks: Vec<Mark>,
    last_fix: Option<Undo>,
    /// Words the user un-corrected; never corrected or flagged again.
    ignored: HashSet<String>,
}

impl Engine {
    pub fn new(split_sentences: bool) -> Self {
        let mut engine = Engine {
            split_sentences,
            history_chars: 800,
            polish: false,
            autocorrect: false,
            flag_mistakes: false,
            next_id: 1,
            seq: 0,
            segments: Vec::new(),
            typed: String::new(),
            history_source: String::new(),
            history_target: String::new(),
            history_marks: Vec::new(),
            last_fix: None,
            ignored: HashSet::new(),
        };
        let first = engine.new_segment();
        engine.segments.push(first);
        engine
    }

    fn new_segment(&mut self) -> Segment {
        let seg = Segment::new(self.next_id);
        self.next_id += 1;
        seg
    }

    pub fn current(&self) -> &Segment {
        self.segments.last().expect("there is always a segment")
    }

    fn current_mut(&mut self) -> &mut Segment {
        self.segments.last_mut().expect("there is always a segment")
    }

    fn segment_mut(&mut self, seg_id: u64) -> Option<&mut Segment> {
        self.segments.iter_mut().find(|s| s.id == seg_id)
    }

    /// Anything typed or waiting to be typed that may still change.
    pub fn has_live(&self) -> bool {
        !self.typed.is_empty() || self.segments.len() > 1 || !self.current().source.is_empty()
    }

    // ---- editing the source text ------------------------------------------

    pub fn insert(&mut self, text: &str) {
        self.last_fix = None;
        for ch in text.chars() {
            match ch {
                '\r' => continue,
                '\n' => {
                    self.newline();
                    continue;
                }
                _ => {}
            }
            let split = self.split_sentences;
            let seg = self.current_mut();
            let before_len = seg.source.len();
            seg.source.push(ch);
            if split && ch == ' ' && ends_sentence(&seg.source[..before_len]) {
                self.close("");
            }
        }
    }

    pub fn newline(&mut self) {
        self.last_fix = None;
        self.close("\n");
    }

    /// Close the current segment so it can be frozen (Esc / turning off).
    pub fn finish(&mut self) {
        if !self.current().source.is_empty() {
            self.close("");
        }
    }

    fn close(&mut self, suffix: &str) {
        let seg = self.current_mut();
        seg.closed = true;
        seg.suffix = suffix.to_string();
        let next = self.new_segment();
        self.segments.push(next);
    }

    /// Backspace in the source. `false` means nothing live to delete, so the
    /// key should go to the target app as a normal backspace.
    pub fn delete_back(&mut self, word: bool) -> bool {
        if let Some(undo) = self.last_fix.take() {
            if !word && self.undo_fix(undo) {
                return true;
            }
        }
        if self.current().source.is_empty() {
            if self.segments.len() == 1 {
                return false;
            }
            self.segments.pop(); // step back into the previous, still-live segment
            let seg = self.current_mut();
            seg.closed = false;
            if !seg.suffix.is_empty() {
                seg.suffix.clear();
                return true;
            }
        }
        let seg = self.current_mut();
        if word {
            let trimmed = seg.source.trim_end();
            let keep = trimmed
                .char_indices()
                .rev()
                .take_while(|(_, c)| !c.is_whitespace())
                .last()
                .map_or(trimmed.len(), |(i, _)| i);
            seg.source.truncate(keep);
        } else {
            seg.source.pop();
        }
        true
    }

    fn undo_fix(&mut self, undo: Undo) -> bool {
        let Some(seg) = self.segments.iter_mut().find(|s| s.id == undo.seg_id) else { return false };
        if seg.source != undo.after {
            return false;
        }
        seg.source = undo.before;
        seg.fixes.clear();
        self.ignored.extend(undo.originals.iter().map(|o| o.to_lowercase()));
        true
    }

    // ---- translation requests and results ---------------------------------

    /// A request for every segment whose text changed since it was last
    /// requested. Whitespace-only segments are resolved here without one.
    pub fn take_requests(&mut self) -> Vec<Request> {
        let mut out = Vec::new();
        for i in 0..self.segments.len() {
            let seg = &mut self.segments[i];
            if seg.requested_source.as_deref() == Some(seg.source.as_str()) {
                continue;
            }
            seg.requested_source = Some(seg.source.clone());
            self.seq += 1;
            let seq = self.seq;
            let seg = &mut self.segments[i];
            if seg.source.trim().is_empty() {
                let source = seg.source.clone();
                Self::apply(seg, seq, &source, &source);
            } else {
                out.push(Request { seg_id: seg.id, seq, text: seg.source.clone() });
            }
        }
        out
    }

    /// Use a result if it is newer than the one already applied. A result for
    /// slightly older text is still used: it shows progress while the user
    /// keeps typing, and the newer result replaces it when it lands.
    pub fn apply_translation(&mut self, seg_id: u64, seq: u64, source: &str, translation: &str) -> bool {
        match self.segment_mut(seg_id) {
            Some(seg) => Self::apply(seg, seq, source, translation),
            None => false, // segment already frozen or dropped
        }
    }

    fn apply(seg: &mut Segment, seq: u64, source: &str, translation: &str) -> bool {
        if seq <= seg.applied_seq {
            return false;
        }
        if seg.translated_source.as_deref() != Some(source) {
            seg.issues.clear(); // they were about other text
        }
        seg.applied_seq = seq;
        seg.translation = translation.to_string();
        seg.translated_source = Some(source.to_string());
        seg.polish_token = None;
        seg.polish_done = false;
        seg.polished = false;
        true
    }

    /// A request failed: ask again on the next flush.
    pub fn invalidate(&mut self, seg_id: u64) {
        if let Some(seg) = self.segment_mut(seg_id) {
            seg.requested_source = None;
        }
    }

    /// Languages or service changed: translate every live segment again.
    /// Replies to requests sent before now are ignored, so a late reply in
    /// the old language can never be locked in.
    pub fn retranslate_all(&mut self) {
        let seq = self.seq;
        for seg in &mut self.segments {
            seg.requested_source = None;
            seg.applied_seq = seg.applied_seq.max(seq);
            seg.polish_token = None;
            seg.polish_done = false;
            if seg.translated_source.is_some() {
                seg.translated_source = Some(STALE.to_string());
            }
        }
    }

    // ---- spelling ------------------------------------------------------------

    /// Record Google's spell check for the text of request `seq`, and apply
    /// confident fixes to finished words if autocorrect is on. Returns true if
    /// the source changed (it then needs translating again).
    pub fn apply_spelling(&mut self, seg_id: u64, seq: u64, checked: &str, corrected: Option<&str>) -> bool {
        let (autocorrect, ignored) = (self.autocorrect, &self.ignored);
        let Some(seg) = self.segments.iter_mut().find(|s| s.id == seg_id) else { return false };
        if seq <= seg.spell_seq {
            return false;
        }
        seg.spell_seq = seq;
        seg.spell = corrected.filter(|c| *c != checked).map(|c| (checked.to_string(), c.to_string()));
        if !autocorrect || !seg.source.starts_with(checked) {
            return false;
        }
        let Some((base, fixed)) = seg.spell.clone() else { return false };
        let hunks: Vec<Hunk> = spelling_hunks(&base, &fixed)
            .into_iter()
            .filter(|h| h.confident() && !ignored.contains(&h.original.to_lowercase()) && word_finished(seg, h.end))
            .collect();
        if hunks.is_empty() {
            return false;
        }
        let before = seg.source.clone();
        // Right to left, so earlier offsets stay valid.
        for h in hunks.iter().rev() {
            let (bs, be) = (byte_at(&seg.source, h.start), byte_at(&seg.source, h.end));
            seg.source.replace_range(bs..be, &h.replacement);
            let delta = h.replacement.chars().count() as isize - (h.end - h.start) as isize;
            seg.fixes.retain(|f| f.end <= h.start || f.start >= h.end);
            for f in seg.fixes.iter_mut().filter(|f| f.start >= h.end) {
                f.start = (f.start as isize + delta) as usize;
                f.end = (f.end as isize + delta) as usize;
            }
            seg.fixes.push(Fix {
                start: h.start,
                end: (h.end as isize + delta) as usize,
                original: h.original.clone(),
                replacement: h.replacement.clone(),
            });
        }
        seg.spell = None; // it described the text before the fixes
        self.last_fix = Some(Undo {
            seg_id,
            before,
            after: seg.source.clone(),
            originals: hunks.iter().map(|h| h.original.clone()).collect(),
        });
        true
    }

    // ---- Claude polish -------------------------------------------------------

    /// Closed sentences with their final Google translation that Claude
    /// hasn't been asked about yet.
    pub fn take_polish_jobs(&mut self) -> Vec<PolishJob> {
        if !self.polish {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut context_source = self.history_source.clone();
        let mut context_target = self.history_target.clone();
        for seg in &mut self.segments {
            if seg.final_translation() && seg.needs_polish() && !seg.polish_done && seg.polish_token.is_none() {
                seg.polish_token = Some(seg.applied_seq);
                out.push(PolishJob {
                    seg_id: seg.id,
                    token: seg.applied_seq,
                    source: seg.source.clone(),
                    draft: seg.translation.clone(),
                    context_source: tail_chars(&context_source, POLISH_CONTEXT_CHARS).to_string(),
                    context_target: tail_chars(&context_target, POLISH_CONTEXT_CHARS).to_string(),
                });
            }
            context_source.push_str(&seg.source);
            context_source.push_str(&seg.suffix);
            context_target.push_str(&seg.output());
        }
        out
    }

    /// Claude's answer for job `token`. Ignored if the sentence changed since.
    pub fn apply_polish(&mut self, seg_id: u64, token: u64, translation: &str, issues: Vec<Issue>) -> bool {
        let Some(seg) = self.segment_mut(seg_id) else { return false };
        if seg.polish_token != Some(token) || seg.polish_done || seg.applied_seq != token || !seg.final_translation() {
            return false;
        }
        seg.polish_done = true;
        seg.issues = issues;
        if !translation.trim().is_empty() && translation != seg.translation {
            seg.translation = translation.to_string();
            seg.polished = true;
        }
        true
    }

    /// Keep Google's translation (Claude failed, timed out or is paused).
    pub fn skip_polish(&mut self, seg_id: u64, token: u64) -> bool {
        let Some(seg) = self.segment_mut(seg_id) else { return false };
        if seg.polish_token != Some(token) || seg.polish_done {
            return false;
        }
        seg.polish_done = true;
        true
    }

    /// A sentence is waiting for Claude.
    pub fn polish_pending(&self) -> bool {
        self.polish
            && self.segments.iter().any(|s| s.final_translation() && s.needs_polish() && !s.polish_done)
    }

    // ---- syncing the target app -------------------------------------------

    pub fn desired(&self) -> String {
        let mut out = String::new();
        for seg in &self.segments {
            if !seg.ready() {
                break; // never type a later segment before an earlier one
            }
            out.push_str(&seg.translation);
            if !seg.suffix.is_empty() {
                if !seg.settled(self.polish) {
                    // Type a line break only once the line's final translation
                    // is in: backspacing over it is unsafe (Enter sends the
                    // message in chat apps; in Word a backspace at a bulleted
                    // line removes the bullet, not the break).
                    break;
                }
                out.push_str(&seg.suffix);
            }
        }
        out
    }

    /// (backspaces, text to type, resulting live text).
    pub fn pending_edit(&self) -> (usize, String, String) {
        let desired = self.desired();
        let p = common_prefix_len(&self.typed, &desired);
        let backspaces = self.typed.chars().count() - p;
        (backspaces, skip_chars(&desired, p).to_string(), desired)
    }

    pub fn mark_typed(&mut self, desired: String) {
        self.typed = desired;
        self.freeze_settled();
    }

    /// Work out the edit and record it as done (tests and simple callers).
    pub fn sync(&mut self) -> (usize, String) {
        let (backspaces, text, desired) = self.pending_edit();
        self.mark_typed(desired);
        (backspaces, text)
    }

    fn freeze_settled(&mut self) {
        while self.segments.len() > 1 && self.segments[0].settled(self.polish) {
            let out = self.segments[0].output();
            if !self.typed.starts_with(&out) {
                break;
            }
            let marks = self.segment_marks(&self.segments[0]);
            let seg = self.segments.remove(0);
            self.typed = self.typed[out.len()..].to_string();
            if self.last_fix.as_ref().is_some_and(|u| u.seg_id == seg.id) {
                self.last_fix = None; // locked in: can't be undone any more
            }
            self.remember(&format!("{}{}", seg.source, seg.suffix), &out, marks);
        }
    }

    /// The caret in the target moved (click, arrow key, app switch). Whatever
    /// is typed there stays as it is; start a fresh session.
    pub fn hard_commit(&mut self) {
        let fresh = self.new_segment();
        self.segments = vec![fresh];
        self.typed.clear();
        self.last_fix = None;
        self.clear_history();
    }

    // ---- display ----------------------------------------------------------

    fn remember(&mut self, source: &str, target: &str, marks: Vec<Mark>) {
        let n = self.history_chars;
        let offset = self.history_source.chars().count() as isize;
        let combined = self.history_source.clone() + source;
        let cut = combined.chars().count().saturating_sub(n);
        self.history_marks.extend(marks.into_iter().map(|m| m.shifted(offset)));
        self.history_marks.retain(|m| m.start >= cut);
        for m in &mut self.history_marks {
            *m = m.clone().shifted(-(cut as isize));
        }
        self.history_source = tail_chars(&combined, n).to_string();
        self.history_target = tail_chars(&(self.history_target.clone() + target), n).to_string();
    }

    pub fn clear_history(&mut self) {
        self.history_source.clear();
        self.history_target.clear();
        self.history_marks.clear();
    }

    /// Underlines for one segment, offsets relative to its source. Mistake
    /// flags are always worked out; [`Engine::view`] hides them when off.
    fn segment_marks(&self, seg: &Segment) -> Vec<Mark> {
        let mut marks: Vec<Mark> = seg
            .fixes
            .iter()
            .filter(|f| char_slice(&seg.source, f.start, f.end) == f.replacement)
            .map(|f| Mark {
                start: f.start,
                end: f.end,
                kind: "corrected".into(),
                suggestion: f.original.clone(),
                note: format!("Autocorrected from \u{201c}{}\u{201d}", f.original),
            })
            .collect();
        let mut found = Vec::new();
        let mut from = 0;
        for issue in &seg.issues {
            let pos = find_chars(&seg.source, &issue.original, from).or_else(|| find_chars(&seg.source, &issue.original, 0));
            if let Some(start) = pos {
                let end = start + issue.original.chars().count();
                found.push(Mark {
                    start,
                    end,
                    kind: if issue.kind.is_empty() { "grammar".into() } else { issue.kind.clone() },
                    suggestion: issue.suggestion.clone(),
                    note: issue.note.clone(),
                });
                from = end;
            }
        }
        if let Some((base, fixed)) = &seg.spell {
            if seg.source.starts_with(base.as_str()) {
                for h in spelling_hunks(base, fixed) {
                    if h.words > 3 || h.case_only() || self.ignored.contains(&h.original.to_lowercase()) || !word_finished(seg, h.end) {
                        continue;
                    }
                    let m = Mark { start: h.start, end: h.end, kind: "spelling".into(), suggestion: h.replacement, note: String::new() };
                    if !found.iter().chain(marks.iter()).any(|x| x.overlaps(&m)) {
                        marks.push(m);
                    }
                }
            }
        }
        for m in found {
            if !marks.iter().any(|x| x.overlaps(&m)) {
                marks.push(m);
            }
        }
        marks.sort_by_key(|m| m.start);
        marks
    }

    /// Source, translation and underlines to show, history included.
    pub fn view(&self) -> View {
        let mut source = self.history_source.clone();
        let mut target = self.history_target.clone();
        let mut marks = self.history_marks.clone();
        let mut offset = source.chars().count();
        for seg in &self.segments {
            marks.extend(self.segment_marks(seg).into_iter().map(|m| m.shifted(offset as isize)));
            source.push_str(&seg.source);
            source.push_str(&seg.suffix);
            offset += seg.source.chars().count() + seg.suffix.chars().count();
            target.push_str(&seg.output());
        }
        let n = self.history_chars;
        let cut = offset.saturating_sub(n);
        let marks = marks
            .into_iter()
            .filter(|m| m.start >= cut && (self.flag_mistakes || m.kind == "corrected"))
            .map(|m| m.shifted(-(cut as isize)))
            .collect();
        View { source: tail_chars(&source, n).to_string(), target: tail_chars(&target, n).to_string(), marks }
    }

    /// (source, translation) to show in the overlay, history included.
    pub fn display(&self) -> (String, String) {
        let v = self.view();
        (v.source, v.target)
    }
}

/// The word ending at char `end` is finished: something that isn't part of a
/// word follows it, or the segment is closed.
fn word_finished(seg: &Segment, end: usize) -> bool {
    match seg.source.chars().nth(end) {
        Some(c) => !c.is_alphanumeric() && c != '\'' && c != '’' && c != '-',
        None => seg.closed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(e: &mut Engine, f: impl Fn(&str) -> String) {
        for r in e.take_requests() {
            e.apply_translation(r.seg_id, r.seq, &r.text, &f(&r.text));
        }
    }

    fn up(t: &str) -> String {
        t.to_uppercase()
    }

    fn apply(e: &mut Engine, r: &Request, translation: &str) -> bool {
        e.apply_translation(r.seg_id, r.seq, &r.text, translation)
    }

    fn sync(e: &mut Engine) -> (usize, String) {
        e.sync()
    }

    fn s(b: usize, t: &str) -> (usize, String) {
        (b, t.to_string())
    }

    #[test]
    fn common_prefix_len_counts_chars() {
        assert_eq!(common_prefix_len("hola amigo", "hola amiga"), 9);
        assert_eq!(common_prefix_len("", "abc"), 0);
        assert_eq!(common_prefix_len("abc", "abc"), 3);
        assert_eq!(common_prefix_len("cómo", "cómodo"), 4);
    }

    #[test]
    fn translation_is_typed_and_updated_by_diff() {
        let mut e = Engine::new(true);
        e.insert("hel");
        answer(&mut e, up);
        assert_eq!(sync(&mut e), s(0, "HEL"));
        e.insert("lo");
        answer(&mut e, up);
        assert_eq!(sync(&mut e), s(0, "LO"));
        e.delete_back(false);
        answer(&mut e, up);
        assert_eq!(sync(&mut e), s(1, ""));
    }

    #[test]
    fn changed_word_only_backspaces_the_changed_tail() {
        let mut e = Engine::new(true);
        e.insert("hello friend");
        answer(&mut e, |_| "hola amigo".into());
        assert_eq!(sync(&mut e), s(0, "hola amigo"));
        e.insert("s");
        answer(&mut e, |_| "hola amigos".into());
        assert_eq!(sync(&mut e), s(0, "s"));
        e.delete_back(false);
        e.insert(" (f)");
        answer(&mut e, |_| "hola amiga (f)".into());
        assert_eq!(sync(&mut e), s(2, "a (f)")); // "os" -> "a (f)"
    }

    #[test]
    fn stale_result_never_overwrites_a_newer_one() {
        let mut e = Engine::new(true);
        e.insert("a");
        let old = e.take_requests().remove(0);
        e.insert("b");
        let new = e.take_requests().remove(0);
        assert!(apply(&mut e, &new, "AB"));
        assert!(!apply(&mut e, &old, "A"));
        assert_eq!(sync(&mut e), s(0, "AB"));
    }

    #[test]
    fn result_for_older_text_shows_progress_until_newer_lands() {
        let mut e = Engine::new(true);
        e.insert("hel");
        let first = e.take_requests().remove(0);
        e.insert("lo");
        let second = e.take_requests().remove(0);
        apply(&mut e, &first, "HEL");
        assert_eq!(sync(&mut e), s(0, "HEL"));
        apply(&mut e, &second, "HELLO");
        assert_eq!(sync(&mut e), s(0, "LO"));
    }

    #[test]
    fn sentence_end_closes_segment_and_freezes_when_settled() {
        let mut e = Engine::new(true);
        e.insert("Hi. How");
        let reqs = e.take_requests();
        let texts: Vec<&str> = reqs.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts, ["Hi. ", "How"]);
        for r in &reqs {
            let t = if r.text == "Hi. " { "Hola. " } else { "Cómo" };
            apply(&mut e, r, t);
        }
        assert_eq!(sync(&mut e), s(0, "Hola. Cómo"));
        assert_eq!(e.segments.len(), 1); // the finished sentence was frozen
        assert_eq!(e.typed, "Cómo");
        assert_eq!(e.display(), ("Hi. How".to_string(), "Hola. Cómo".to_string()));
    }

    #[test]
    fn sentence_end_inside_quotes_and_other_scripts() {
        let mut e = Engine::new(true);
        e.insert("He said \"stop.\" Then 你好。 ok");
        let texts: Vec<String> = e.take_requests().into_iter().map(|r| r.text).collect();
        assert_eq!(texts, ["He said \"stop.\" ", "Then 你好。 ", "ok"]);
    }

    #[test]
    fn no_split_when_disabled() {
        let mut e = Engine::new(false);
        e.insert("Hi. How");
        let texts: Vec<String> = e.take_requests().into_iter().map(|r| r.text).collect();
        assert_eq!(texts, ["Hi. How"]);
    }

    #[test]
    fn enter_types_newline_after_translation() {
        let mut e = Engine::new(true);
        e.insert("hi");
        e.newline();
        answer(&mut e, up);
        assert_eq!(sync(&mut e), s(0, "HI\n"));
        assert_eq!(e.typed, ""); // frozen
    }

    #[test]
    fn later_segment_waits_for_earlier_one() {
        let mut e = Engine::new(true);
        e.insert("one");
        e.newline();
        e.insert("two");
        let reqs = e.take_requests();
        apply(&mut e, &reqs[1], "TWO");
        assert_eq!(sync(&mut e), s(0, ""));
        apply(&mut e, &reqs[0], "ONE");
        assert_eq!(sync(&mut e), s(0, "ONE\nTWO"));
    }

    #[test]
    fn backspace_steps_back_into_previous_live_segment() {
        let mut e = Engine::new(true);
        e.insert("hi");
        e.newline();
        assert!(e.delete_back(false)); // removes the newline
        assert_eq!(e.segments.len(), 1);
        assert_eq!(e.current().source, "hi");
        assert!(!e.current().closed);
        assert!(e.delete_back(false));
        assert_eq!(e.current().source, "h");
    }

    #[test]
    fn backspace_with_nothing_live_goes_to_the_app() {
        let mut e = Engine::new(true);
        assert!(!e.delete_back(false));
        e.insert("hi");
        e.newline();
        answer(&mut e, up);
        e.sync(); // frozen now
        assert!(!e.delete_back(false));
    }

    #[test]
    fn ctrl_backspace_deletes_last_word() {
        let mut e = Engine::new(false);
        e.insert("hello world  ");
        e.delete_back(true);
        assert_eq!(e.current().source, "hello ");
        e.delete_back(true);
        assert_eq!(e.current().source, "");
    }

    #[test]
    fn backspace_removes_a_whole_emoji() {
        let mut e = Engine::new(false);
        e.insert("ok 😀");
        e.delete_back(false);
        assert_eq!(e.current().source, "ok ");
    }

    #[test]
    fn hard_commit_drops_live_region_and_late_results() {
        let mut e = Engine::new(true);
        e.insert("hi");
        let req = e.take_requests().remove(0);
        apply(&mut e, &req, "HI");
        e.sync();
        e.hard_commit();
        assert_eq!(e.typed, "");
        assert!(!e.has_live());
        assert!(!apply(&mut e, &req, "HI AGAIN"));
    }

    #[test]
    fn language_change_rewrites_typed_text() {
        let mut e = Engine::new(true);
        e.insert("hi");
        answer(&mut e, up);
        e.sync();
        e.retranslate_all();
        let (b, t, _) = e.pending_edit();
        assert_eq!((b, t.as_str()), (0, "")); // old text stays until the new one lands
        e.finish();
        e.sync();
        assert_eq!(e.segments.len(), 2); // not frozen: its translation is stale
        answer(&mut e, |_| "hola".into());
        assert_eq!(sync(&mut e), s(2, "hola"));
        assert_eq!(e.typed, "");
    }

    #[test]
    fn line_break_waits_for_the_final_translation() {
        let mut e = Engine::new(true);
        e.insert("hel");
        let early = e.take_requests().remove(0);
        e.insert("lo");
        e.newline();
        e.insert("x");
        let reqs = e.take_requests();
        let (fin, empty_line) = (&reqs[0], &reqs[1]);
        assert_eq!(fin.text, "hello");
        apply(&mut e, &early, "HEL");
        apply(&mut e, empty_line, "X");
        assert_eq!(sync(&mut e), s(0, "HEL")); // no Enter yet, and nothing after it
        apply(&mut e, fin, "HELLO");
        assert_eq!(sync(&mut e), s(0, "LO\nX"));
        assert_eq!(e.typed, "X"); // the finished line was locked in
    }

    #[test]
    fn late_reply_in_old_language_is_ignored_after_switch() {
        let mut e = Engine::new(true);
        e.insert("Hi. ");
        let old = e.take_requests().remove(0);
        e.retranslate_all(); // user picked another target language
        let new = e.take_requests().remove(0);
        assert!(!apply(&mut e, &old, "HOLA. ")); // arrived late: ignored
        assert_eq!(sync(&mut e), s(0, ""));
        assert!(apply(&mut e, &new, "BONJOUR. "));
        assert_eq!(sync(&mut e), s(0, "BONJOUR. "));
        assert_eq!(e.typed, ""); // frozen with the new language only
    }

    #[test]
    fn whitespace_only_segment_needs_no_request() {
        let mut e = Engine::new(true);
        e.insert("  ");
        assert!(e.take_requests().is_empty());
        assert_eq!(sync(&mut e), s(0, "  "));
    }

    #[test]
    fn paste_with_newlines_splits_segments() {
        let mut e = Engine::new(false);
        e.insert("one\r\ntwo");
        let sources: Vec<&str> = e.segments.iter().map(|s| s.source.as_str()).collect();
        assert_eq!(sources, ["one", "two"]);
        assert_eq!(e.segments[0].suffix, "\n");
    }

    #[test]
    fn non_ascii_backspace_counts_are_in_chars() {
        let mut e = Engine::new(true);
        e.insert("a");
        answer(&mut e, |_| "año".into());
        e.sync();
        e.insert("b");
        answer(&mut e, |_| "añb".into());
        assert_eq!(sync(&mut e), s(1, "b")); // one backspace for "o", not two bytes
    }

    #[test]
    fn history_keeps_only_the_tail() {
        let mut e = Engine::new(true);
        e.history_chars = 5;
        e.insert("abcdef. ");
        answer(&mut e, up);
        e.sync();
        assert_eq!(e.display(), ("def. ".to_string(), "DEF. ".to_string()));
    }

    // ---- spelling ------------------------------------------------------------

    #[test]
    fn osa_distance_counts_swaps_as_one() {
        assert_eq!(osa_distance("teh", "the"), 1);
        assert_eq!(osa_distance("helo", "hello"), 1);
        assert_eq!(osa_distance("their", "there"), 2);
        assert_eq!(osa_distance("", "abc"), 3);
    }

    #[test]
    fn spelling_hunks_find_replaced_words_only() {
        let h = spelling_hunks("helo wrld how are you", "hello world how are you");
        let pairs: Vec<(&str, &str, usize, usize)> =
            h.iter().map(|h| (h.original.as_str(), h.replacement.as_str(), h.start, h.end)).collect();
        assert_eq!(pairs, [("helo wrld", "hello world", 0, 9)]);
        let h = spelling_hunks("I has a dgo. ok", "I has a dog. ok");
        assert_eq!((h[0].original.as_str(), h[0].replacement.as_str(), h[0].start), ("dgo.", "dog.", 8));
        assert!(spelling_hunks("same text", "same text").is_empty());
    }

    #[test]
    fn only_small_single_word_fixes_are_confident() {
        let hunk = |o: &str, r: &str| spelling_hunks(o, r).remove(0);
        assert!(hunk("teh", "the").confident());
        assert!(hunk("alot", "a lot").confident());
        assert!(hunk("tommorow", "tomorrow").confident());
        assert!(!hunk("their", "there").confident()); // real word: flag, don't fix
        assert!(!hunk("english", "English").confident()); // case only
        assert!(!hunk("NASA", "NAS").confident()); // acronym
        assert!(!hunk("b4", "before").confident());
        assert!(!hunk("helo wrld", "hello world").confident()); // two words at once
    }

    fn spell_engine() -> Engine {
        let mut e = Engine::new(true);
        e.autocorrect = true;
        e.flag_mistakes = true;
        e
    }

    #[test]
    fn autocorrect_fixes_finished_words_and_retranslates() {
        let mut e = spell_engine();
        e.insert("I hav a dgo");
        let r = e.take_requests().remove(0);
        e.apply_translation(r.seg_id, r.seq, &r.text, "Tengo un dgo");
        e.insert(" and");
        // "dgo" is finished now (a space follows), "and" is not.
        assert!(e.apply_spelling(r.seg_id, r.seq, &r.text, Some("I have a dog")));
        assert_eq!(e.current().source, "I have a dog and");
        let marks = e.view().marks;
        let kinds: Vec<(&str, &str)> = marks.iter().map(|m| (m.kind.as_str(), m.suggestion.as_str())).collect();
        assert_eq!(kinds, [("corrected", "hav"), ("corrected", "dgo")]);
        assert_eq!((marks[1].start, marks[1].end), (9, 12));
        // the corrected text is what gets translated next
        assert_eq!(e.take_requests()[0].text, "I have a dog and");
    }

    #[test]
    fn autocorrect_leaves_the_word_being_typed_alone() {
        let mut e = spell_engine();
        e.insert("helo");
        let r = e.take_requests().remove(0);
        assert!(!e.apply_spelling(r.seg_id, r.seq, &r.text, Some("hello")));
        assert_eq!(e.current().source, "helo");
        assert!(e.view().marks.is_empty()); // not flagged mid-word either
        e.insert(" ");
        assert_eq!(e.view().marks[0].suggestion, "hello"); // flagged once finished
    }

    #[test]
    fn backspace_right_after_a_fix_undoes_it_for_good() {
        let mut e = spell_engine();
        e.insert("teh cat");
        let r = e.take_requests().remove(0);
        assert!(e.apply_spelling(r.seg_id, r.seq, &r.text, Some("the cat")));
        assert_eq!(e.current().source, "the cat");
        assert_eq!(e.take_requests()[0].text, "the cat");
        assert!(e.delete_back(false)); // undo, not a deleted letter
        assert_eq!(e.current().source, "teh cat");
        let r = e.take_requests().remove(0);
        assert!(!e.apply_spelling(r.seg_id, r.seq, &r.text, Some("the cat"))); // not again
        assert!(e.view().marks.is_empty()); // and not flagged either
        assert!(e.delete_back(false));
        assert_eq!(e.current().source, "teh ca"); // a normal backspace now
    }

    #[test]
    fn typing_after_a_fix_makes_backspace_normal_again() {
        let mut e = spell_engine();
        e.insert("teh ");
        let r = e.take_requests().remove(0);
        e.apply_spelling(r.seg_id, r.seq, &r.text, Some("the "));
        e.insert("x");
        e.delete_back(false);
        assert_eq!(e.current().source, "the ");
    }

    #[test]
    fn spelling_only_flags_when_autocorrect_is_off_or_unsure() {
        let mut e = Engine::new(true);
        e.flag_mistakes = true;
        e.insert("over their now");
        let r = e.take_requests().remove(0);
        assert!(!e.apply_spelling(r.seg_id, r.seq, &r.text, Some("over there now")));
        let m = &e.view().marks[0];
        assert_eq!((m.kind.as_str(), m.suggestion.as_str(), m.start, m.end), ("spelling", "there", 5, 10));
        e.flag_mistakes = false;
        assert!(e.view().marks.is_empty());
    }

    #[test]
    fn older_spell_results_are_ignored() {
        let mut e = spell_engine();
        e.insert("helo ");
        let old = e.take_requests().remove(0);
        e.insert("x");
        let new = e.take_requests().remove(0);
        e.apply_spelling(new.seg_id, new.seq, &new.text, None);
        assert!(!e.apply_spelling(old.seg_id, old.seq, &old.text, Some("hello ")));
        assert_eq!(e.current().source, "helo x");
    }

    #[test]
    fn closed_sentence_with_a_typo_is_fixed_before_it_is_locked_in() {
        let mut e = spell_engine();
        e.insert("I hav it. ");
        let r = e.take_requests().remove(0);
        e.apply_translation(r.seg_id, r.seq, &r.text, "Lo hav. ");
        assert!(e.apply_spelling(r.seg_id, r.seq, &r.text, Some("I have it. ")));
        assert_eq!(sync(&mut e), s(0, "Lo hav. ")); // shown, but not final
        assert_eq!(e.segments.len(), 2);
        answer(&mut e, |_| "Lo tengo. ".into());
        assert_eq!(sync(&mut e), s(5, "tengo. "));
        assert_eq!(e.segments.len(), 1); // locked in with the fixed text
        let v = e.view();
        assert_eq!(v.source, "I have it. ");
        assert_eq!((v.marks[0].kind.as_str(), v.marks[0].start), ("corrected", 2)); // kept in history
    }

    // ---- Claude polish ---------------------------------------------------------

    fn polish_engine() -> Engine {
        let mut e = Engine::new(true);
        e.polish = true;
        e
    }

    #[test]
    fn closed_sentence_waits_for_polish_then_takes_it() {
        let mut e = polish_engine();
        e.insert("I has a dog. Next");
        answer(&mut e, |t| if t.starts_with('I') { "Tengo un perro. ".into() } else { "Siguiente".into() });
        assert_eq!(sync(&mut e), s(0, "Tengo un perro. Siguiente"));
        assert_eq!(e.segments.len(), 2); // not locked in yet
        let jobs = e.take_polish_jobs();
        assert_eq!(jobs.len(), 1); // only the finished sentence
        assert_eq!((jobs[0].source.as_str(), jobs[0].draft.as_str()), ("I has a dog. ", "Tengo un perro. "));
        assert!(e.take_polish_jobs().is_empty()); // asked once
        assert!(e.polish_pending());
        let issue = Issue { original: "has".into(), suggestion: "have".into(), kind: "grammar".into(), note: "n".into() };
        assert!(e.apply_polish(jobs[0].seg_id, jobs[0].token, "Tengo un perrito. ", vec![issue]));
        assert_eq!(sync(&mut e), s(12, "ito. Siguiente"));
        assert_eq!(e.segments.len(), 1); // locked in
        assert!(!e.polish_pending());
        e.flag_mistakes = true;
        let m = &e.view().marks[0];
        assert_eq!((m.kind.as_str(), m.start, m.end, m.suggestion.as_str()), ("grammar", 2, 5, "have"));
    }

    #[test]
    fn line_break_waits_for_polish() {
        let mut e = polish_engine();
        e.insert("hi");
        e.newline();
        answer(&mut e, up);
        assert_eq!(sync(&mut e), s(0, "HI"));
        let job = e.take_polish_jobs().remove(0);
        assert!(e.skip_polish(job.seg_id, job.token)); // timed out: keep Google's
        assert_eq!(sync(&mut e), s(0, "\n"));
        assert_eq!(e.typed, "");
    }

    #[test]
    fn polish_for_changed_text_is_ignored() {
        let mut e = polish_engine();
        e.insert("Hi. ");
        answer(&mut e, up);
        let job = e.take_polish_jobs().remove(0);
        e.delete_back(false); // back into the sentence: the space
        e.delete_back(false); // and the full stop
        e.insert("! ");
        answer(&mut e, |_| "HELLO! ".into());
        assert!(!e.apply_polish(job.seg_id, job.token, "Hola. ", vec![]));
        let again = e.take_polish_jobs();
        assert_eq!(again.len(), 1);
        assert_ne!(again[0].token, job.token);
        assert!(e.apply_polish(again[0].seg_id, again[0].token, "\u{a1}Hola! ", vec![]));
        assert_eq!(sync(&mut e), s(0, "\u{a1}Hola! "));
    }

    #[test]
    fn polish_off_means_no_waiting_and_no_jobs() {
        let mut e = Engine::new(true);
        e.insert("Hi. ");
        answer(&mut e, up);
        assert!(e.take_polish_jobs().is_empty());
        e.sync();
        assert_eq!(e.segments.len(), 1);
    }

    #[test]
    fn polish_jobs_carry_earlier_text_as_context() {
        let mut e = polish_engine();
        e.insert("One. ");
        answer(&mut e, up);
        let first = e.take_polish_jobs().remove(0);
        e.apply_polish(first.seg_id, first.token, "UNO. ", vec![]);
        e.sync();
        e.insert("Two. ");
        answer(&mut e, up);
        let job = e.take_polish_jobs().remove(0);
        assert_eq!((job.context_source.as_str(), job.context_target.as_str()), ("One. ", "UNO. "));
    }

    #[test]
    fn language_change_asks_for_a_new_polish() {
        let mut e = polish_engine();
        e.insert("Hi. ");
        answer(&mut e, up);
        let job = e.take_polish_jobs().remove(0);
        e.retranslate_all();
        assert!(!e.apply_polish(job.seg_id, job.token, "Salut. ", vec![]));
        answer(&mut e, |_| "BONJOUR. ".into());
        assert_eq!(e.take_polish_jobs().len(), 1);
    }

    #[test]
    fn whitespace_lines_need_no_polish() {
        let mut e = polish_engine();
        e.newline();
        e.take_requests();
        assert!(e.take_polish_jobs().is_empty());
        assert_eq!(sync(&mut e), s(0, "\n"));
    }

    #[test]
    fn marks_move_with_history_and_drop_off_the_start() {
        let mut e = spell_engine();
        e.history_chars = 12;
        e.insert("teh a. ");
        let r = e.take_requests().remove(0);
        e.apply_spelling(r.seg_id, r.seq, &r.text, Some("the a. "));
        answer(&mut e, up);
        e.sync();
        assert_eq!(e.view().marks[0].start, 0);
        e.insert("bb. ");
        answer(&mut e, up);
        e.sync(); // history "the a. bb. " (11 chars)
        assert_eq!(e.view().marks[0].start, 0);
        e.insert("cc");
        let v = e.view(); // 13 chars shown as 12: the mark's start fell off
        assert_eq!(v.source, "he a. bb. cc");
        assert!(v.marks.is_empty());
    }
}
