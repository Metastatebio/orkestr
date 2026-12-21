//! The relay's working acknowledgement for an owner's WhatsApp input.
//!
//! Twenty seconds after an owner-authored input that nothing has answered yet,
//! and within five minutes of it, the group gets `Received ✓, working on it`
//! while the input's turn runs, or the queued wording while it waits behind
//! another task. The wording follows the input's language (a confident
//! detection), else the group's, else the policy's, else English; a configured
//! text is used only for the policy's own language. The message is plain: no
//! reply prefix and no footer. Any real send, delivered output or `NO_REPLY`
//! for the input covers it, and an input is acknowledged at most once.
//!
//! [`Acknowledgements`] keeps the relay's timers and check times as a cache
//! that a restart rebuilds; whether an input is covered or already
//! acknowledged comes from Core evidence the caller passes in.

use super::kinds;
use super::producer::Output;
use std::collections::{HashMap, HashSet};

/// Delay after the input before the first check.
pub const FALLBACK_MS: i64 = 20_000;
/// Inputs older than this are never acknowledged.
pub const WINDOW_MS: i64 = 300_000;
/// Smallest gap between two checks of the same input.
pub const RECHECK_MS: i64 = 5_000;
/// Longest configured text.
pub const TEXT_MAX: usize = 500;

/// The built-in wordings: (language, active text, queued text).
pub const TEXTS: [(&str, &str, &str); 3] = [
    (
        "en",
        "Received ✓, working on it",
        "Received, queued behind the current task in this chat; I'll answer when it finishes.",
    ),
    (
        "tr",
        "Alındı ✓, üzerinde çalışıyorum",
        "Alındı; mesaj bu sohbetteki mevcut görevin arkasında bekliyor. O bitince yanıtlayacağım.",
    ),
    (
        "de",
        "Empfangen ✓, ich arbeite daran",
        "Empfangen, die Nachricht wartet hinter der aktuellen Aufgabe in diesem Chat. Ich antworte, sobald diese abgeschlossen ist.",
    ),
];

const EN: &str = "the and is are you i we it this that to of for with not please yes no can \
could would should what how why where when do does did have has was were be my your our just now \
thanks thank hello hi ok okay will";
const TR: &str = "bir ve bu da de için ne mi mı mu mü değil lütfen tamam evet hayır yok var ben \
sen biz siz o ile ama çok daha şimdi neden nasıl nerede hangi kadar gibi sonra önce bana sana bunu \
şunu olarak olan oldu olur yap yapar yaptım misin musun mısın merhaba teşekkürler teşekkür sağol \
abi hocam şu iyi güzel bak bence acaba artık hemen hep hiç";
const DE: &str = "und ich nicht ist das die der den dem ein eine einen mit auch bitte ja nein du \
wir ihr sie es zu im in auf für von noch schon aber oder wenn dann was wie wo warum kannst kann bin \
bist sind hast habe hat mal jetzt danke gut mir dir uns mich dich doch nur sehr hier dort gibt \
machen mache gemacht";
const LETTERS: [(&str, &str); 2] = [("tr", "ğşıçİĞŞ"), ("de", "ßä")];

/// JS `\s` / `trim()` whitespace.
fn js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// `\p{L}` (general category Letter).
static LETTER_RUN: std::sync::LazyLock<fancy_regex::Regex> =
    std::sync::LazyLock::new(|| fancy_regex::Regex::new(r"\p{L}+").expect("valid letter pattern"));

/// `detectLanguage`: `en`, `tr` or `de` when the text scores at least two
/// and at least twice the runner-up; known words count once each and so does
/// every word holding one of a language's own letters.
pub fn detect_language(text: &str) -> Option<&'static str> {
    if text.trim_matches(js_space).is_empty() {
        return None;
    }
    let raw: Vec<&str> = LETTER_RUN
        .find_iter(text)
        .filter_map(|found| found.ok().map(|found| found.as_str()))
        .collect();
    let mut scores = [("en", 0usize), ("tr", 0), ("de", 0)];
    for word in &raw {
        let lower = word.to_lowercase();
        for (lang, list) in [("en", EN), ("tr", TR), ("de", DE)] {
            if list.split_whitespace().any(|known| known == lower) {
                scores.iter_mut().find(|(l, _)| *l == lang).unwrap().1 += 1;
            }
        }
    }
    for (lang, letters) in LETTERS {
        let marked = raw
            .iter()
            .filter(|word| letters.chars().any(|c| word.contains(c)))
            .count();
        scores.iter_mut().find(|(l, _)| *l == lang).unwrap().1 += marked;
    }
    // Stable, like `Array.prototype.sort`: ties keep en, tr, de.
    scores.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    let (best, top) = scores[0];
    let second = scores[1].1;
    (top >= 2 && top >= 2 * second && top > second).then_some(best)
}

fn known(value: Option<&str>) -> Option<&'static str> {
    TEXTS
        .iter()
        .map(|(lang, _, _)| *lang)
        .find(|lang| Some(*lang) == value)
}

/// The acknowledgement policy of the relay configuration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Policy {
    /// Inputs created before this are never acknowledged.
    pub since_ms: i64,
    pub text: String,
    pub queued_text: Option<String>,
    pub language: Option<String>,
    /// The relay's `forwardProgressUpdates` default for groups that do not set it.
    pub forward_progress_updates: bool,
}

/// Why a policy is refused (the relay refuses to start with it).
pub fn validate(policy: &Policy) -> Result<(), &'static str> {
    let text = |value: &str| {
        !value.trim_matches(js_space).is_empty() && value.encode_utf16().count() <= TEXT_MAX
    };
    if !text(&policy.text) {
        return Err("group_acknowledgement_configuration_invalid");
    }
    if policy
        .queued_text
        .as_deref()
        .is_some_and(|value| !text(value))
    {
        return Err("group_queued_acknowledgement_configuration_invalid");
    }
    if policy.language.is_some() && known(policy.language.as_deref()).is_none() {
        return Err("group_acknowledgement_language_invalid");
    }
    Ok(())
}

/// The group's acknowledgement settings.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Group {
    /// `deterministicAcknowledgement`: the group consented to acknowledgements.
    pub deterministic: bool,
    pub forward_progress_updates: Option<bool>,
    pub language: Option<String>,
}

/// `acknowledgementLanguage`.
pub fn language(body: &str, group: &Group, policy: &Policy) -> &'static str {
    detect_language(body)
        .or_else(|| known(group.language.as_deref()))
        .or_else(|| known(policy.language.as_deref()))
        .unwrap_or("en")
}

/// What the input's turn is doing at a check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Activity {
    /// An answer is ready, delivered or silent: the input needs no acknowledgement.
    Covered,
    /// The input waits behind another task.
    Queued,
    /// The input's turn runs.
    Active,
    /// Nothing proves either: check again later.
    Idle,
}

/// `acknowledgementText`.
pub fn text(policy: &Policy, lang: &str, activity: Activity) -> String {
    let queued = activity == Activity::Queued;
    if policy.language.as_deref() == Some(lang) {
        let configured = if queued {
            policy.queued_text.as_deref()
        } else {
            Some(policy.text.as_str())
        };
        if let Some(configured) = configured {
            return configured.to_owned();
        }
    }
    let (_, active, waiting) = TEXTS
        .iter()
        .find(|(known, _, _)| *known == lang)
        .unwrap_or(&TEXTS[0]);
    (if queued { waiting } else { active }).to_string()
}

/// The input's own state as Core sees it at a check.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct InputState {
    /// The input waits for its turn.
    pub queued: bool,
    /// The input's Deep turn runs.
    pub running: bool,
    /// A Quick or Deep answer of the input is ready or accepted.
    pub answer_ready: bool,
    /// The input was refused, folded into another turn or settled.
    pub closed: bool,
    /// A `NO_REPLY` answer of the input exists.
    pub no_reply: bool,
    /// A non-blank answer of the input was delivered to the chat.
    pub delivered: bool,
}

/// The relay's activity rule over the input's state.
pub fn activity(state: InputState) -> Activity {
    if state.no_reply || state.delivered || state.answer_ready {
        return Activity::Covered;
    }
    if state.closed {
        return Activity::Idle;
    }
    if state.queued {
        return Activity::Queued;
    }
    if state.running {
        Activity::Active
    } else {
        Activity::Idle
    }
}

/// One input the relay may acknowledge.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Input {
    pub id: String,
    pub created_ms: i64,
    pub body: String,
    /// The owner wrote it (participants never get an acknowledgement).
    pub owner_authored: bool,
}

/// The acknowledgement to queue for one input.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Acknowledgement {
    pub input: String,
    pub activity: Activity,
    pub text: String,
}

impl Acknowledgement {
    /// The plain output, keyed by `<input>:acknowledgement:v1`.
    pub fn output(&self) -> Output {
        Output {
            kind: kind(),
            export_id: identity(&self.input),
            parts: vec![self.text.clone()],
            quote: None,
            document: None,
        }
    }
}

fn kind() -> &'static kinds::Kind {
    kinds::kind("relay_working_ack").expect("registered acknowledgement kind")
}

/// The output identity of the acknowledgement of `input`.
pub fn identity(input: &str) -> uuid::Uuid {
    super::identity::uuid5(kind().namespace, &format!("{input}:acknowledgement:v1"))
}

/// Core evidence about one input at a check.
pub trait Evidence {
    /// A real send for the input was attempted or an answer covers it.
    fn covered(&mut self, input: &Input) -> bool;
    /// The acknowledgement of the input was already queued.
    fn acknowledged(&mut self, input: &Input) -> bool;
    /// The input's current activity.
    fn activity(&mut self, input: &Input) -> Activity;
}

/// The relay's scheduler: one timer per eligible input, rearmed on every
/// pass, never earlier than [`FALLBACK_MS`] after the input nor
/// [`RECHECK_MS`] after its last check.
#[derive(Debug, Default)]
pub struct Acknowledgements {
    timers: HashMap<String, i64>,
    last_checked: HashMap<String, i64>,
    covered: HashSet<String>,
}

impl Acknowledgements {
    fn eligible(
        &self,
        now: i64,
        input: &Input,
        group: &Group,
        policy: &Policy,
        evidence: &mut impl Evidence,
    ) -> bool {
        let updates = group
            .forward_progress_updates
            .unwrap_or(policy.forward_progress_updates);
        updates
            && group.deterministic
            && input.created_ms >= policy.since_ms
            && now - input.created_ms <= WINDOW_MS
            && !self.covered.contains(&input.id)
            && !evidence.covered(input)
            && !evidence.acknowledged(input)
            && input.owner_authored
    }

    /// Arm a timer for every eligible input that has none (the relay's
    /// `schedule`). Returns the earliest timer.
    pub fn schedule(
        &mut self,
        now: i64,
        inputs: &[(Input, Group)],
        policy: &Policy,
        evidence: &mut impl Evidence,
    ) -> Option<i64> {
        for (input, group) in inputs {
            if self.timers.contains_key(&input.id)
                || !self.eligible(now, input, group, policy, evidence)
            {
                continue;
            }
            let checked = self
                .last_checked
                .get(&input.id)
                .copied()
                .unwrap_or(-RECHECK_MS);
            let at = now
                .max(input.created_ms + FALLBACK_MS)
                .max(checked + RECHECK_MS);
            self.timers.insert(input.id.clone(), at);
        }
        self.next_timer()
    }

    /// The earliest armed timer.
    pub fn next_timer(&self) -> Option<i64> {
        self.timers.values().copied().min()
    }

    /// The earliest timer due at `now`: its input and time.
    pub fn next_due(&self, now: i64) -> Option<(String, i64)> {
        self.timers
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(id, at)| (id.clone(), *at))
            .min_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)))
    }

    /// Every armed timer, earliest first.
    pub fn timers(&self) -> Vec<i64> {
        let mut timers: Vec<i64> = self.timers.values().copied().collect();
        timers.sort_unstable();
        timers
    }

    fn inspect(&mut self, now: i64, input: &Input, evidence: &mut impl Evidence) -> Activity {
        self.last_checked.insert(input.id.clone(), now);
        let activity = evidence.activity(input);
        if activity == Activity::Covered {
            self.mark(&input.id);
        }
        activity
    }

    /// Record that a real send for `input` was attempted (or that it is
    /// covered otherwise); it is never acknowledged after that.
    pub fn mark(&mut self, input: &str) {
        self.covered.insert(input.to_owned());
        self.timers.remove(input);
        self.last_checked.remove(input);
    }

    /// Fire the timer of `input` (the relay's `due`): check the input and
    /// return the acknowledgement to queue, if any. The timer is cleared.
    pub fn fire(
        &mut self,
        now: i64,
        input: &Input,
        group: &Group,
        policy: &Policy,
        evidence: &mut impl Evidence,
    ) -> Option<Acknowledgement> {
        let result = self.check(now, input, group, policy, evidence);
        self.timers.remove(&input.id);
        result
    }

    fn check(
        &mut self,
        now: i64,
        input: &Input,
        group: &Group,
        policy: &Policy,
        evidence: &mut impl Evidence,
    ) -> Option<Acknowledgement> {
        if now < input.created_ms + FALLBACK_MS
            || !self.eligible(now, input, group, policy, evidence)
        {
            return None;
        }
        // The relay checks once before and once inside its send queue; the
        // second check decides the wording.
        let mut activity = Activity::Idle;
        for _ in 0..2 {
            activity = self.inspect(now, input, evidence);
            if matches!(activity, Activity::Covered | Activity::Idle)
                || !self.eligible(now, input, group, policy, evidence)
            {
                return None;
            }
        }
        Some(Acknowledgement {
            input: input.id.clone(),
            activity,
            text: text(policy, language(&input.body, group, policy), activity),
        })
    }

    /// Forget every timer and check time (the relay's `close`).
    pub fn close(&mut self) {
        self.timers.clear();
        self.last_checked.clear();
    }
}

#[cfg(test)]
#[path = "extras_tests/acknowledgement.rs"]
mod tests;
