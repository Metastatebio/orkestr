//! Port of the Python adapter notices (`notices.py`).
//!
//! The adapter's notice texts in the chat's language (English, Turkish,
//! German), its deterministic language detection and chat language memory,
//! and the text composition of `Ledger.refuse` and `Ledger.continue_notice`.
//! Everything here is pure: callers hold the chat language memory and the
//! input facts. The `egress/notices.json` contract fixture pins every text
//! byte for byte.

use fancy_regex::Regex;
use std::sync::LazyLock;

/// A notice language (`notices.LANGUAGES`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lang {
    En,
    Tr,
    De,
}

impl Lang {
    /// `notices.LANGUAGES` order; detection ties keep it.
    pub const ALL: [Lang; 3] = [Lang::En, Lang::Tr, Lang::De];

    pub fn as_str(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::Tr => "tr",
            Lang::De => "de",
        }
    }

    /// A stored language code; anything else is dropped, as `_recent` does.
    pub fn parse(value: &str) -> Option<Lang> {
        Self::ALL.into_iter().find(|lang| lang.as_str() == value)
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// `notices.RECENT`: confident detections kept in the chat language memory.
pub const RECENT: usize = 8;
/// `notices.SILENT_FINAL_ACKNOWLEDGEMENT` (English only).
pub const SILENT_FINAL_ACKNOWLEDGEMENT: &str = "Noted.";
/// `ledger.WITHHELD_REASONS`: refusals never retried because the run may have acted.
pub const WITHHELD_REASONS: [&str; 4] = [
    "execution_requires_review",
    "continuation_admission_requires_review",
    "continuation_lineage_unknown",
    "continuation_provider_changed",
];
/// Timer label when the occurrence names none.
const DEFAULT_TIMER_LABEL: &str = "Scheduled task";

/// The refusal of an input a release cut held and that never runs
/// (`notices.RELEASE_UNANSWERED`): its notice asks the chat to send it again.
pub const RELEASE_UNANSWERED: &str = "release_unanswered";

/// One key of `notices.TEMPLATES`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Template {
    /// Failed input, short audience.
    Failure,
    /// Failed input, technical audience: `cause`.
    FailureOwner,
    /// Every automatic window start failed: `minutes`, `attempts`.
    SetupUnavailable,
    /// A run that may have acted, technical audience: `cause`.
    InterruptedOwner,
    /// A timer run that may have acted: `label`, `cause`.
    TimerInterrupted,
    /// A timer occurrence without a result: `label`, `cause`.
    TimerFailure,
    /// The `cause` clause after a model-capacity failure.
    ReasonModelCapacity,
    /// Suffix for messages steered or carried into the refused turn: `count`.
    Steered,
    /// Deadline continuation.
    Continue,
    /// Group copy header of a reply to V1-local input: `label`.
    LocalReplyHeader,
    /// Group copy header of a reply to a connected assistant: `label`.
    ConnectedAssistantReplyHeader,
    /// Group copy line naming reply files: `files`.
    LocalReplyFiles,
    /// Continuation after a server error.
    ServerContinue,
    /// Continuation after an Orkestr release.
    ReleaseContinue,
    /// A message an Orkestr release left unprocessed.
    ReleaseUnanswered,
    /// A steered message whose delivery is unknown.
    SteerUnknown,
    /// A steered message neither added nor confirmed as its own request.
    SteerQueued,
    /// Provider content-policy refusal: `model`.
    Policy,
    /// Legacy activity notice while Deep runs: `minutes`.
    ActivityRunning,
    /// A Deep run stopped after its progress reached the chat.
    StoppedAfterAnswer,
    /// Deep heartbeat: `minutes`.
    DeepHeartbeat,
    /// The owner's terminal holds the native session: `owner`.
    NativeAttachHeld,
    /// The same hold without an owner label.
    NativeAttachHeldUnnamed,
    /// Deep heartbeat while queued behind an earlier turn: `minutes`.
    DeepHeartbeatWaiting,
    /// The run cannot be confirmed as running: `minutes`.
    ActivityMissing,
}

impl Template {
    /// `notices.TEMPLATES` order, which `localize` walks.
    pub const ALL: [Template; 25] = [
        Self::Failure,
        Self::FailureOwner,
        Self::SetupUnavailable,
        Self::InterruptedOwner,
        Self::TimerInterrupted,
        Self::TimerFailure,
        Self::ReasonModelCapacity,
        Self::Steered,
        Self::Continue,
        Self::LocalReplyHeader,
        Self::ConnectedAssistantReplyHeader,
        Self::LocalReplyFiles,
        Self::ServerContinue,
        Self::ReleaseContinue,
        Self::ReleaseUnanswered,
        Self::SteerUnknown,
        Self::SteerQueued,
        Self::Policy,
        Self::ActivityRunning,
        Self::StoppedAfterAnswer,
        Self::DeepHeartbeat,
        Self::NativeAttachHeld,
        Self::NativeAttachHeldUnnamed,
        Self::DeepHeartbeatWaiting,
        Self::ActivityMissing,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Failure => "failure",
            Self::FailureOwner => "failure_owner",
            Self::SetupUnavailable => "setup_unavailable",
            Self::InterruptedOwner => "interrupted_owner",
            Self::TimerInterrupted => "timer_interrupted",
            Self::TimerFailure => "timer_failure",
            Self::ReasonModelCapacity => "reason_model_capacity",
            Self::Steered => "steered",
            Self::Continue => "continue",
            Self::LocalReplyHeader => "local_reply_header",
            Self::ConnectedAssistantReplyHeader => "connected_assistant_reply_header",
            Self::LocalReplyFiles => "local_reply_files",
            Self::ServerContinue => "server_continue",
            Self::ReleaseContinue => "release_continue",
            Self::ReleaseUnanswered => "release_unanswered",
            Self::SteerUnknown => "steer_unknown",
            Self::SteerQueued => "steer_queued",
            Self::Policy => "policy",
            Self::ActivityRunning => "activity_running",
            Self::StoppedAfterAnswer => "stopped_after_answer",
            Self::DeepHeartbeat => "deep_heartbeat",
            Self::NativeAttachHeld => "native_attach_held",
            Self::NativeAttachHeldUnnamed => "native_attach_held_unnamed",
            Self::DeepHeartbeatWaiting => "deep_heartbeat_waiting",
            Self::ActivityMissing => "activity_missing",
        }
    }

    pub fn from_key(key: &str) -> Option<Template> {
        Self::ALL.into_iter().find(|template| template.key() == key)
    }

    /// The raw template in `lang`, placeholders unformatted.
    pub fn text(self, lang: Lang) -> &'static str {
        self.texts()[lang.index()]
    }

    /// `[en, tr, de]`; adjacent Python literals joined without added spaces.
    fn texts(self) -> [&'static str; 3] {
        match self {
            Self::Failure => [
                "I received your message, but a technical problem kept me from answering it. \
                I have reported it to the operator.",
                "Mesajınızı aldım ama teknik bir sorun nedeniyle yanıt veremedim; konuyu \
                operatöre ilettim.",
                "Deine Nachricht ist angekommen, aber wegen eines technischen Problems \
                konnte ich sie nicht beantworten. Ich habe es an den Betreiber \
                weitergegeben.",
            ],
            Self::FailureOwner => [
                "A technical problem kept this message from being processed%(cause)s. It is \
                not retried automatically. The operator was alerted; resend it if it is \
                urgent.",
                "Teknik bir sorun nedeniyle bu mesaj işlenemedi%(cause)s. Otomatik olarak \
                yeniden denenmeyecek. Operatöre bildirildi; acilse tekrar gönder.",
                "Wegen eines technischen Problems wurde diese Nachricht nicht \
                verarbeitet%(cause)s. Sie wird nicht automatisch wiederholt. Der Betreiber \
                wurde benachrichtigt; sende sie erneut, falls es dringend ist.",
            ],
            Self::SetupUnavailable => [
                "Your message is still unanswered: the assistant could not be started for \
                %(minutes)d minutes (the server is busy or a start-up step kept failing), \
                although I tried %(attempts)d times. Nothing of it has run. I have reported \
                it to the operator.",
                "Mesajınız hâlâ yanıtsız: asistan %(minutes)d dakika boyunca başlatılamadı \
                (sunucu yoğun ya da bir başlatma adımı başarısız olmaya devam etti); \
                %(attempts)d kez denedim. Mesajınızın hiçbir kısmı çalıştırılmadı; konuyu \
                operatöre ilettim.",
                "Deine Nachricht ist noch unbeantwortet: Der Assistent konnte %(minutes)d \
                Minuten lang nicht gestartet werden (der Server ist ausgelastet oder ein \
                Startschritt schlug immer wieder fehl), obwohl ich es %(attempts)d-mal \
                versucht habe. Davon wurde nichts ausgeführt. Ich habe es an den Betreiber \
                weitergegeben.",
            ],
            Self::InterruptedOwner => [
                "The task was interrupted before it finished%(cause)s. It is not restarted \
                automatically, because part of the work may already be done. If a step was \
                still running, an answer about it may still follow here. Write \"try again\" \
                to run the task again.",
                "Görev bitmeden yarıda kesildi%(cause)s. İşin bir kısmı zaten yapılmış \
                olabileceği için otomatik olarak yeniden başlatılmıyor. Hâlâ çalışan bir \
                adım varsa, onunla ilgili yanıt buraya yine de gelebilir. Görevi yeniden \
                çalıştırmak için \"tekrar dene\" yaz.",
                "Die Aufgabe wurde vor dem Abschluss unterbrochen%(cause)s. Sie wird nicht \
                automatisch neu gestartet, weil ein Teil womöglich schon erledigt ist. Falls \
                ein Schritt noch lief, kann hier noch eine Antwort dazu folgen. Schreib \
                \"nochmal versuchen\", um die Aufgabe erneut auszuführen.",
            ],
            Self::TimerInterrupted => [
                "\u{23f0} %(label)s was interrupted before it finished%(cause)s. It may \
                already have done part of its work, so it is not retried automatically. Its \
                later scheduled runs are not affected; the operator was alerted.",
                "\u{23f0} %(label)s bitmeden yarıda kesildi%(cause)s. İşinin bir kısmını \
                zaten yapmış olabilir, bu yüzden otomatik olarak yeniden denenmiyor. Sonraki \
                planlı çalışmalar etkilenmez; operatöre bildirildi.",
                "\u{23f0} %(label)s wurde vor dem Abschluss unterbrochen%(cause)s. Er hat \
                womöglich schon einen Teil erledigt, deshalb wird er nicht automatisch \
                wiederholt. Spätere geplante Läufe sind nicht betroffen; der Betreiber wurde \
                benachrichtigt.",
            ],
            Self::TimerFailure => [
                "\u{23f0} %(label)s failed%(cause)s and produced no result this time. Its \
                later scheduled runs are not affected; the operator was alerted.",
                "\u{23f0} %(label)s başarısız oldu%(cause)s ve bu sefer sonuç üretmedi. \
                Sonraki planlı çalışmalar etkilenmez; operatöre bildirildi.",
                "\u{23f0} %(label)s ist fehlgeschlagen%(cause)s und hat diesmal kein Ergebnis \
                geliefert. Spätere geplante Läufe sind nicht betroffen; der Betreiber wurde \
                benachrichtigt.",
            ],
            Self::ReasonModelCapacity => [
                "stopped by a model-capacity error",
                "model kapasite hatası nedeniyle durdu",
                "durch einen Modell-Kapazitätsfehler gestoppt",
            ],
            Self::Steered => [
                "\n\nThis also covers the %(count)d message(s) you sent while it was running.",
                "\n\nBu, görev çalışırken gönderdiğin %(count)d mesaj için de geçerli.",
                "\n\nDas gilt auch für die %(count)d Nachricht(en), die du währenddessen \
                gesendet hast.",
            ],
            Self::Continue => [
                "Continuing in a new turn: the previous turn reached its time limit before \
                it finished.",
                "Yeni bir turda devam ediliyor: önceki tur bitmeden zaman sınırına ulaştı.",
                "Es geht in einem neuen Durchgang weiter: Der vorherige Durchgang hat sein \
                Zeitlimit erreicht, bevor er fertig war.",
            ],
            Self::LocalReplyHeader => [
                "\u{21a9} Reply to %(label)s (request via Orkestr)",
                "\u{21a9} %(label)s için yanıt (istek Orkestr üzerinden)",
                "\u{21a9} Antwort an %(label)s (Anfrage über Orkestr)",
            ],
            Self::ConnectedAssistantReplyHeader => [
                "\u{21a9} Reply to a connected assistant%(label)s, relayed, not typed by the \
                owner",
                "\u{21a9} Bağlı asistana%(label)s yanıt. İstek aktarıldı, sohbet sahibi \
                yazmadı.",
                "\u{21a9} Antwort an einen verbundenen Assistenten%(label)s, weitergeleitet, \
                nicht vom Inhaber getippt",
            ],
            Self::LocalReplyFiles => [
                "\u{1f4ce} In the Orkestr app: %(files)s",
                "\u{1f4ce} Orkestr uygulamasında: %(files)s",
                "\u{1f4ce} In der Orkestr-App: %(files)s",
            ],
            Self::ServerContinue => [
                "Your message was interrupted by a server error before it finished. It is \
                being retried now in a new turn.",
                "Mesajın bir sunucu hatası nedeniyle bitmeden kesildi. Şimdi yeni bir turda \
                yeniden deneniyor.",
                "Deine Nachricht wurde vor dem Abschluss durch einen Serverfehler \
                unterbrochen. Sie wird jetzt in einem neuen Durchgang erneut versucht.",
            ],
            Self::ReleaseContinue => [
                "Orkestr was updated while this task was running. Continuing it in a new \
                turn.",
                "Bu görev çalışırken Orkestr güncellendi. Yeni bir turda devam ediliyor.",
                "Orkestr wurde aktualisiert, während diese Aufgabe lief. Es geht in einem \
                neuen Durchgang weiter.",
            ],
            Self::ReleaseUnanswered => [
                "Orkestr was updated before I could work on this message. Please send it \
                again.",
                "Bu mesajla ilgilenemeden Orkestr güncellendi. Lütfen mesajı tekrar gönder.",
                "Orkestr wurde aktualisiert, bevor ich diese Nachricht bearbeiten konnte. \
                Bitte sende sie noch einmal.",
            ],
            Self::SteerUnknown => [
                "Your message went to the running task, but I could not confirm that it \
                arrived. The operator was alerted; if the reply does not cover it, resend \
                it.",
                "Mesajın çalışan göreve gönderildi ama ulaştığını doğrulayamadım. Operatöre \
                bildirildi; yanıt bunu kapsamazsa tekrar gönder.",
                "Deine Nachricht ging an die laufende Aufgabe, aber ich konnte nicht \
                bestätigen, dass sie angekommen ist. Der Betreiber wurde benachrichtigt; \
                falls die Antwort sie nicht abdeckt, sende sie erneut.",
            ],
            Self::SteerQueued => [
                "Your message could not be added to the running task, and I could not \
                confirm it as a separate request either. The operator was alerted; if the \
                reply does not cover it, resend it.",
                "Mesajın çalışan göreve eklenemedi ve ayrı bir istek olarak da \
                doğrulanamadı. Operatöre bildirildi; yanıt bunu kapsamazsa tekrar gönder.",
                "Deine Nachricht konnte der laufenden Aufgabe nicht hinzugefügt und auch \
                nicht als eigene Anfrage bestätigt werden. Der Betreiber wurde \
                benachrichtigt; falls die Antwort sie nicht abdeckt, sende sie erneut.",
            ],
            Self::Policy => [
                "The model provider declined this message under its content policy \
                (%(model)s), so there is no answer to it.",
                "Model sağlayıcısı bu mesajı içerik politikası gereği yanıtlamayı reddetti \
                (%(model)s), bu yüzden bir yanıt yok.",
                "Der Modellanbieter hat diese Nachricht wegen seiner Inhaltsrichtlinie \
                abgelehnt (%(model)s), daher gibt es keine Antwort.",
            ],
            Self::ActivityRunning => [
                "Still working on it, %(minutes)d minutes so far. No new progress in the \
                last 10 minutes.",
                "Hâlâ üzerinde çalışılıyor, şu ana kadar %(minutes)d dakika. Son 10 dakikada \
                yeni bir ilerleme yok.",
                "Ich arbeite noch daran, bisher %(minutes)d Minuten. In den letzten 10 \
                Minuten gab es keinen neuen Fortschritt.",
            ],
            Self::StoppedAfterAnswer => [
                "\u{2139}\u{fe0f} This task stopped before completion was confirmed. Earlier \
                progress does not confirm success. Check any saved changes before retrying \
                to avoid duplicates.",
                "\u{2139}\u{fe0f} Bu görevin tamamlandığı doğrulanmadan görev durdu. Önceki \
                ilerleme mesajı başarılı olduğunu doğrulamaz. Tekrar kaydetmemek için \
                yeniden denemeden önce kaydedilen değişiklikleri kontrol et.",
                "\u{2139}\u{fe0f} Diese Aufgabe wurde beendet, bevor ihr Abschluss bestätigt \
                war. Frühere Fortschrittsmeldungen bestätigen keinen Erfolg. Prüfe \
                gespeicherte Änderungen vor einem erneuten Versuch, um Duplikate zu \
                vermeiden.",
            ],
            Self::DeepHeartbeat => [
                "\u{1f9e0} Still working\u{2026} %(minutes)d min so far, the full answer \
                follows.",
                "\u{1f9e0} Hâlâ çalışıyorum\u{2026} şu ana kadar %(minutes)d dk, tam yanıt \
                gelecek.",
                "\u{1f9e0} Ich arbeite noch\u{2026} bisher %(minutes)d Min., die \
                vollständige Antwort folgt.",
            ],
            Self::NativeAttachHeld => [
                "\u{23f8}\u{fe0f} %(owner)s is working in this chat's terminal right now. \
                Your message waits and is answered as soon as they are done.",
                "\u{23f8}\u{fe0f} %(owner)s şu anda bu sohbetin terminalinde çalışıyor. \
                Mesajınız bekliyor; işi biter bitmez yanıtlanacak.",
                "\u{23f8}\u{fe0f} %(owner)s arbeitet gerade im Terminal dieses Chats. Deine \
                Nachricht wartet und wird beantwortet, sobald das erledigt ist.",
            ],
            Self::NativeAttachHeldUnnamed => [
                "\u{23f8}\u{fe0f} The owner is working in this chat's terminal right now. \
                Your message waits and is answered as soon as they are done.",
                "\u{23f8}\u{fe0f} Sohbet sahibi şu anda bu sohbetin terminalinde çalışıyor. \
                Mesajınız bekliyor; işi biter bitmez yanıtlanacak.",
                "\u{23f8}\u{fe0f} Der Inhaber dieses Chats arbeitet gerade im Terminal. \
                Deine Nachricht wartet und wird beantwortet, sobald das erledigt ist.",
            ],
            Self::DeepHeartbeatWaiting => [
                "\u{1f9e0} Still on it\u{2026} %(minutes)d min so far. An earlier task is \
                finishing first, then the full answer follows.",
                "\u{1f9e0} Hâlâ üzerindeyim\u{2026} şu ana kadar %(minutes)d dk. Önce önceki \
                bir görev bitiyor, ardından tam yanıt gelecek.",
                "\u{1f9e0} Ich bin dran\u{2026} bisher %(minutes)d Min. Zuerst wird eine \
                frühere Aufgabe fertig, dann folgt die vollständige Antwort.",
            ],
            Self::ActivityMissing => [
                "I cannot confirm that this task is still running (%(minutes)d minutes so \
                far). The result is still pending, and the operator was alerted.",
                "Bu görevin hâlâ çalıştığını doğrulayamıyorum (şu ana kadar %(minutes)d \
                dakika). Sonuç hâlâ bekleniyor; operatöre bildirildi.",
                "Ich kann nicht bestätigen, dass diese Aufgabe noch läuft (bisher %(minutes)d \
                Minuten). Das Ergebnis steht noch aus; der Betreiber wurde benachrichtigt.",
            ],
        }
    }
}

/// `notices.WORDS`, sorted by code point (UTF-8 byte order) for binary search.
const EN_WORDS: &[&str] = &[
    "and", "are", "be", "can", "could", "did", "do", "does", "for", "has", "have", "hello", "hi",
    "how", "i", "is", "it", "just", "my", "no", "not", "now", "of", "ok", "okay", "our", "please",
    "should", "thank", "thanks", "that", "the", "this", "to", "was", "we", "were", "what", "when",
    "where", "why", "will", "with", "would", "yes", "you", "your",
];
const TR_WORDS: &[&str] = &[
    "abi",
    "acaba",
    "ama",
    "artık",
    "bak",
    "bana",
    "ben",
    "bence",
    "bir",
    "biz",
    "bu",
    "bunu",
    "da",
    "daha",
    "de",
    "değil",
    "evet",
    "gibi",
    "güzel",
    "hangi",
    "hayır",
    "hemen",
    "hep",
    "hiç",
    "hocam",
    "ile",
    "iyi",
    "için",
    "kadar",
    "lütfen",
    "merhaba",
    "mi",
    "misin",
    "mu",
    "musun",
    "mü",
    "mı",
    "mısın",
    "nasıl",
    "ne",
    "neden",
    "nerede",
    "o",
    "olan",
    "olarak",
    "oldu",
    "olur",
    "sana",
    "sağol",
    "sen",
    "siz",
    "sonra",
    "tamam",
    "teşekkür",
    "teşekkürler",
    "var",
    "ve",
    "yap",
    "yapar",
    "yaptım",
    "yok",
    "çok",
    "önce",
    "şimdi",
    "şu",
    "şunu",
];
const DE_WORDS: &[&str] = &[
    "aber", "auch", "auf", "bin", "bist", "bitte", "danke", "dann", "das", "dem", "den", "der",
    "dich", "die", "dir", "doch", "dort", "du", "ein", "eine", "einen", "es", "für", "gemacht",
    "gibt", "gut", "habe", "hast", "hat", "hier", "ich", "ihr", "im", "in", "ist", "ja", "jetzt",
    "kann", "kannst", "mache", "machen", "mal", "mich", "mir", "mit", "nein", "nicht", "noch",
    "nur", "oder", "schon", "sehr", "sie", "sind", "und", "uns", "von", "warum", "was", "wenn",
    "wie", "wir", "wo", "zu",
];
/// `notices.LETTERS`: each occurrence scores 2 (raw text, case-sensitive).
const TR_LETTERS: &str = "ğşıçİĞŞ";
const DE_LETTERS: &str = "ßä";

fn words(lang: Lang) -> &'static [&'static str] {
    match lang {
        Lang::En => EN_WORDS,
        Lang::Tr => TR_WORDS,
        Lang::De => DE_WORDS,
    }
}

/// Python's `[^\W\d_]+` (re.UNICODE): `str.isalnum` minus decimal digits and
/// `_`, which is exactly general categories L*, Nl and No (checked against
/// every code point under Python's Unicode 15.0). Combining marks and So
/// letters such as U+24B6 split words. `char::is_alphabetic` differs (it
/// includes Other_Alphabetic marks and symbols and excludes No), hence the
/// class. regex-syntax carries Unicode 16: only code points assigned after
/// 15.0 classify differently.
static WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{L}\p{Nl}\p{No}]+").expect("valid word pattern"));

/// `notices.detect`: the language of one message, or None when it is too
/// short or ambiguous.
pub fn detect(text: &str) -> Option<Lang> {
    // Python's `str.strip()` also strips U+001C..U+001F, which `trim` keeps;
    // such text has no words or letters, so the result is None either way.
    if text.trim().is_empty() {
        return None;
    }
    let mut scores = [0usize; 3];
    for found in WORD.find_iter(text) {
        let Ok(found) = found else { break };
        // `str.lower()` and `to_lowercase` both use the full mappings (U+0130
        // becomes "i\u{307}", never a list word) and final sigma.
        let word = found.as_str().to_lowercase();
        for lang in Lang::ALL {
            if words(lang).binary_search(&word.as_str()).is_ok() {
                scores[lang.index()] += 1;
            }
        }
    }
    // `text.count(c)`: precomposed letters only, capital Ä not counted.
    for c in text.chars() {
        if TR_LETTERS.contains(c) {
            scores[Lang::Tr.index()] += 2;
        }
        if DE_LETTERS.contains(c) {
            scores[Lang::De.index()] += 2;
        }
    }
    let mut ranked = Lang::ALL;
    // Stable, as `sorted(..., reverse=True)`: ties keep en, tr, de.
    ranked.sort_by(|a, b| scores[b.index()].cmp(&scores[a.index()]));
    let (top, second) = (scores[ranked[0].index()], scores[ranked[1].index()]);
    (top >= 2 && top >= 2 * second && top > second).then_some(ranked[0])
}

/// `notices.CHAT_ROLES`: author roles whose text feeds the chat memory
/// (never timer, post or agent text).
pub fn chat_role(role: Option<&str>) -> bool {
    matches!(
        role,
        None | Some("owner" | "member" | "v1_owner" | "v1_external")
    )
}

/// `notices.remember` for a chat-role message: keep its confident language,
/// the last `RECENT` only.
pub fn remember(recent: &mut Vec<Lang>, text: &str) {
    if let Some(lang) = detect(text) {
        recent.push(lang);
        let excess = recent.len().saturating_sub(RECENT);
        recent.drain(..excess);
    }
}

/// `notices.chat_language`: majority of the recent detections; a tie goes to
/// the newest; none is English.
pub fn chat_language(recent: &[Lang]) -> Lang {
    let mut counts = [0usize; 3];
    for lang in recent {
        counts[lang.index()] += 1;
    }
    let top = counts.iter().copied().max().unwrap_or(0);
    recent
        .iter()
        .rev()
        .copied()
        .find(|lang| counts[lang.index()] == top)
        .unwrap_or(Lang::En)
}

/// `notices.language_for`: a chat input's own clear text decides (only when
/// `origin` is None); otherwise the chat's language.
pub fn language_for(input_text: Option<&str>, input_is_chat: bool, recent: &[Lang]) -> Lang {
    input_text
        .filter(|_| input_is_chat)
        .and_then(detect)
        .unwrap_or_else(|| chat_language(recent))
}

/// A named value for `render`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value<'a> {
    Str(&'a str),
    Int(i64),
}

/// Said once to a person whose message waits because no turn could start yet.
pub fn delayed_text(lang: Lang) -> &'static str {
    [
        "Your message is delayed: the server is busy. It keeps its place and is answered as \
        soon as a turn can start. You do not need to send it again.",
        "Mesajın gecikiyor: sunucu şu anda yoğun. Mesajın sırasını koruyor ve bir tur \
        başlayabildiği anda yanıtlanacak. Yeniden göndermene gerek yok.",
        "Deine Nachricht verzögert sich: Der Server ist ausgelastet. Sie behält ihren Platz \
        und wird beantwortet, sobald ein Durchgang starten kann. Du musst sie nicht noch \
        einmal senden.",
    ][lang.index()]
}

/// Said once to a person whose message waits while the chat works on another
/// task. Core only, so it is no adapter template.
pub fn queued_behind(lang: Lang) -> &'static str {
    match lang {
        Lang::En => "\u{1f9e0} Still working on the previous task. Your message comes right after it.",
        Lang::Tr => "\u{1f9e0} Önceki görev üzerinde hâlâ çalışıyorum. Hemen ardından senin mesajına geçeceğim.",
        Lang::De => "\u{1f9e0} Ich arbeite noch an der vorherigen Aufgabe. Danach kommt gleich deine Nachricht dran.",
    }
}

/// Said for a message of a person whose access was revoked. The chat may be a
/// group: it names nobody and gives no reason. Core only, like the next one.
pub fn no_access(lang: Lang) -> &'static str {
    match lang {
        Lang::En => "I did not read a message here: its sender can't use this assistant in this chat.",
        Lang::Tr => "Buradaki bir mesajı okumadım: gönderen kişi bu sohbette asistanı kullanamıyor.",
        Lang::De => "Eine Nachricht hier habe ich nicht gelesen: Der Absender kann den Assistenten in diesem Chat nicht nutzen.",
    }
}

/// Said for a file in a chat that takes none.
pub fn no_files(lang: Lang) -> &'static str {
    match lang {
        Lang::En => "This chat takes no files, so I did not read the message with the file. Please send it as text.",
        Lang::Tr => "Bu sohbet dosya kabul etmiyor, bu yüzden dosyalı mesajı okumadım. Lütfen metin olarak yaz.",
        Lang::De => "Dieser Chat nimmt keine Dateien an, deshalb habe ich die Nachricht mit der Datei nicht gelesen. Bitte schick sie als Text.",
    }
}

/// A stored chat message without the bracketed context lines in front of it,
/// which are English in every chat.
pub fn own_words(text: &str) -> &str {
    let mut rest = text.trim_start();
    while let Some((_, after)) = rest.strip_prefix('[').and_then(|r| r.split_once(']')) {
        rest = after.trim_start();
    }
    rest
}

/// `notices.render`: the template in `lang`, formatted as Python's
/// `template % values` (mapping form; unused names are ignored).
pub fn render(lang: Lang, template: Template, values: &[(&str, Value<'_>)]) -> String {
    percent_format(template.text(lang), values)
}

/// Python `%` mapping formatting for the specifiers the templates use:
/// `%(name)s`, `%(name)d` and `%%`. `%s` prints an int in decimal. Where
/// Python would raise (a missing name, a string for `%d`, another specifier)
/// the specifier text stays as written.
fn percent_format(template: &str, values: &[(&str, Value<'_>)]) -> String {
    let mut out = String::with_capacity(template.len() + 32);
    let mut rest = template;
    while let Some(at) = rest.find('%') {
        out.push_str(&rest[..at]);
        let spec = &rest[at..];
        if let Some(tail) = spec.strip_prefix("%%") {
            out.push('%');
            rest = tail;
            continue;
        }
        let Some((name, kind, len)) = placeholder(spec) else {
            out.push('%');
            rest = &spec[1..];
            continue;
        };
        let value = values.iter().find(|(key, _)| *key == name).map(|(_, v)| *v);
        match (value, kind) {
            (Some(Value::Str(text)), 's') => out.push_str(text),
            (Some(Value::Int(number)), _) => out.push_str(&number.to_string()),
            _ => out.push_str(&spec[..len]),
        }
        rest = &spec[len..];
    }
    out.push_str(rest);
    out
}

/// `%(name)s` or `%(name)d` at the start of `spec`: name, kind, byte length.
fn placeholder(spec: &str) -> Option<(&str, char, usize)> {
    let inner = spec.strip_prefix("%(")?;
    let close = inner.find(')')?;
    let kind = inner[close + 1..].chars().next()?;
    matches!(kind, 's' | 'd').then_some((&inner[..close], kind, close + 4))
}

/// `notices.localize`: a known placeholder-free English notice in `lang`;
/// any other text unchanged.
pub fn localize(lang: Lang, text: &str) -> String {
    Template::ALL
        .into_iter()
        .find(|template| {
            let english = template.text(Lang::En);
            !english.contains('%') && text == english
        })
        .map_or_else(
            || text.to_owned(),
            |template| template.text(lang).to_owned(),
        )
}

/// `notices.refusal`: the closing notice of a failed input. `cause` is the
/// plain clause of [`refusal_text`], never a reason code.
pub fn refusal(lang: Lang, cause: &str, technical: bool) -> String {
    if technical {
        render(
            lang,
            Template::FailureOwner,
            &[("cause", Value::Str(cause))],
        )
    } else {
        render(lang, Template::Failure, &[])
    }
}

/// The export's `refusal` code: `str(reason)[:200] or "refused"` (200 code points).
pub fn refusal_code(reason: &str) -> String {
    let code: String = reason.chars().take(200).collect();
    if code.is_empty() {
        "refused".to_owned()
    } else {
        code
    }
}

/// `Ledger.technical_audience`: timers and the owner get the technical notice;
/// a role-less row only on an owner-only binding; members the short one.
pub fn technical_audience(timer: bool, role: Option<&str>, owner_only: bool) -> bool {
    timer || matches!(role, Some("owner" | "v1_owner")) || (role.is_none() && owner_only)
}

/// `setup_retries_exhausted` recorded by recovery after the last window start failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetupExhausted {
    pub minutes: i64,
    pub attempts: i64,
}

/// The `notice` argument of `Ledger.refuse`.
#[derive(Clone, Copy, Debug)]
pub enum NoticeOverride<'a> {
    /// A `template` key of `TEMPLATES`, rendered in the chat language.
    Template(Template, &'a [(&'a str, Value<'a>)]),
    /// Plain `text` (a template key outside `TEMPLATES` included): localized
    /// when it is a placeholder-free English template, else kept as is.
    Text(&'a str),
}

/// The input facts `Ledger.refuse` reads to compose its notice.
#[derive(Clone, Copy, Debug, Default)]
pub struct Refusal<'a> {
    /// The raw refusal reason (truncated as `refusal_code`).
    pub reason: &'a str,
    /// `origin == "timer"` (timer and post pseudo inputs).
    pub timer: bool,
    /// `data.post` is set.
    pub post: bool,
    /// `data.timer.label`; empty or None reads "Scheduled task".
    pub timer_label: Option<&'a str>,
    /// `data.retry_withheld` is truthy.
    pub retry_withheld: bool,
    /// `data.continued` is truthy.
    pub continued: bool,
    /// `len(data.steered)`.
    pub steered: usize,
    /// `len(held_carry.inputs(data))`.
    pub carried: usize,
    /// `data.setup_retries_exhausted` when it is a record.
    pub setup_retries_exhausted: Option<SetupExhausted>,
    /// `technical_audience` of the input (always true for a timer).
    pub technical: bool,
    /// `deep_failure_cause.cause == "model_capacity"` for the input's run.
    pub model_capacity: bool,
    pub notice: Option<NoticeOverride<'a>>,
}

/// The exported `text` of `Ledger.refuse` for `input` in `lang`
/// (`language_for` of the input), before the export scrub.
pub fn refusal_text(input: &Refusal<'_>, lang: Lang) -> String {
    let reason = refusal_code(input.reason);
    let withheld =
        input.retry_withheld || input.continued || WITHHELD_REASONS.contains(&reason.as_str());
    // `failure_cause.owner_cause`: a known cause in plain words, never the code.
    let shown = if input.model_capacity && reason.starts_with("deep_run_") {
        format!(" ({})", render(lang, Template::ReasonModelCapacity, &[]))
    } else {
        String::new()
    };
    // `technical_audience` is true for every timer row.
    let technical = input.technical || input.timer;
    let mut text = match input.notice {
        Some(NoticeOverride::Template(template, values)) => render(lang, template, values),
        Some(NoticeOverride::Text(text)) => localize(lang, text),
        None if reason == RELEASE_UNANSWERED && technical => {
            render(lang, Template::ReleaseUnanswered, &[])
        }
        None if input.timer && !input.post => {
            let label = input
                .timer_label
                .filter(|label| !label.is_empty())
                .unwrap_or(DEFAULT_TIMER_LABEL);
            let template = if withheld {
                Template::TimerInterrupted
            } else {
                Template::TimerFailure
            };
            let values = [("label", Value::Str(label)), ("cause", Value::Str(&shown))];
            render(lang, template, &values)
        }
        None => match input.setup_retries_exhausted {
            Some(exhausted) if !withheld => render(
                lang,
                Template::SetupUnavailable,
                &[
                    ("minutes", Value::Int(exhausted.minutes)),
                    ("attempts", Value::Int(exhausted.attempts)),
                ],
            ),
            _ if withheld && technical => render(
                lang,
                Template::InterruptedOwner,
                &[("cause", Value::Str(&shown))],
            ),
            _ => refusal(lang, &shown, technical),
        },
    };
    let riding = input.steered + input.carried;
    if riding > 0 {
        let count = i64::try_from(riding).unwrap_or(i64::MAX);
        text.push_str(&render(
            lang,
            Template::Steered,
            &[("count", Value::Int(count))],
        ));
    }
    text
}

/// A continuation notice exported by `Ledger.continue_notice`.
#[derive(Clone, Copy, Debug)]
pub enum Continuation<'a> {
    /// The previous turn reached its time limit.
    Deadline,
    /// A Root-recorded Orkestr release stopped the run.
    Release,
    /// The server interrupted the run's window.
    ServerError,
    /// `model_recovery.retry` switched the chat's model (English only).
    ModelRecovery { rejected: &'a str, target: &'a str },
}

/// The exported `text` of `Ledger.continue_notice` in `lang` (`language_for`
/// of the input).
pub fn continuation_text(kind: Continuation<'_>, lang: Lang) -> String {
    let english = match kind {
        Continuation::Deadline => Template::Continue.text(Lang::En),
        Continuation::Release => Template::ReleaseContinue.text(Lang::En),
        Continuation::ServerError => Template::ServerContinue.text(Lang::En),
        Continuation::ModelRecovery { rejected, target } => {
            return localize(
                lang,
                &format!(
                    "Model {rejected} is unavailable. I switched this whole chat to {target} \
                     and retried your message. The chat will keep this model setting until \
                     you change it."
                ),
            );
        }
    };
    localize(lang, english)
}

/// The `notice` text of `model_recovery.finish` (English in every language;
/// pass it as `NoticeOverride::Text` with reason `model_unavailable:<model>`).
pub fn model_unavailable_text(model: &str) -> String {
    format!(
        "Model {model} is not available for chats. Choose another model and send the message \
         again."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value as Json;

    fn fixture() -> Json {
        serde_json::from_str(include_str!(
            "../../../../../tests/contracts/whatsapp/v1/egress/notices.json"
        ))
        .expect("notices fixture")
    }

    fn cases<'a>(fixture: &'a Json, key: &str) -> &'a Vec<Json> {
        fixture[key].as_array().expect("fixture case list")
    }

    fn lang(value: &Json) -> Option<Lang> {
        value
            .as_str()
            .map(|code| Lang::parse(code).expect("fixture language"))
    }

    fn langs(value: &Json) -> Vec<Lang> {
        value
            .as_array()
            .expect("language list")
            .iter()
            .map(|code| lang(code).expect("language"))
            .collect()
    }

    fn values(value: &Json) -> Vec<(&str, Value<'_>)> {
        let Some(map) = value.as_object() else {
            return Vec::new();
        };
        map.iter()
            .map(|(name, value)| {
                let value = match value {
                    Json::String(text) => Value::Str(text),
                    Json::Number(number) => Value::Int(number.as_i64().expect("int value")),
                    other => panic!("unsupported value {other}"),
                };
                (name.as_str(), value)
            })
            .collect()
    }

    fn strings(value: &Json) -> Vec<&str> {
        value
            .as_array()
            .expect("string list")
            .iter()
            .map(|item| item.as_str().expect("string"))
            .collect()
    }

    #[test]
    fn template_enum_covers_exactly_the_fixture_keys() {
        let fixture = fixture();
        let tables = &fixture["tables"];
        let keys: Vec<&str> = Template::ALL.iter().map(|t| t.key()).collect();
        assert_eq!(keys, strings(&tables["template_order"]));
        let fixture_keys: Vec<&String> = tables["templates"].as_object().unwrap().keys().collect();
        assert_eq!(fixture_keys.len(), Template::ALL.len());
        for template in Template::ALL {
            assert_eq!(Template::from_key(template.key()), Some(template));
            for lang in Lang::ALL {
                let expected = &tables["templates"][template.key()][lang.as_str()];
                assert_eq!(
                    template.text(lang),
                    expected,
                    "{} {}",
                    template.key(),
                    lang.as_str()
                );
            }
        }
        assert_eq!(Template::from_key("no_such_template"), None);
    }

    #[test]
    fn constants_match_the_pinned_tables() {
        let fixture = fixture();
        let tables = &fixture["tables"];
        let codes: Vec<&str> = Lang::ALL.iter().map(|lang| lang.as_str()).collect();
        assert_eq!(codes, strings(&tables["languages"]));
        assert_eq!(tables["recent"], RECENT);
        assert_eq!(
            tables["silent_final_acknowledgement"],
            SILENT_FINAL_ACKNOWLEDGEMENT
        );
        assert_eq!(strings(&tables["withheld_reasons"]), WITHHELD_REASONS);
        for lang in Lang::ALL {
            let list = words(lang);
            assert!(
                list.windows(2).all(|pair| pair[0] < pair[1]),
                "{lang:?} sorted"
            );
            assert_eq!(list, strings(&tables["words"][lang.as_str()]), "{lang:?}");
        }
        assert_eq!(tables["letters"]["tr"], TR_LETTERS);
        assert_eq!(tables["letters"]["de"], DE_LETTERS);
        assert_eq!(tables["letters"].as_object().unwrap().len(), 2);
        let continued = &tables["continue_notices"];
        assert_eq!(continued["continue"], Template::Continue.text(Lang::En));
        assert_eq!(
            continued["release_continue"],
            Template::ReleaseContinue.text(Lang::En)
        );
        assert_eq!(
            continued["server_continue"],
            Template::ServerContinue.text(Lang::En)
        );
        let roles = tables["chat_roles"].as_array().unwrap();
        assert!(roles.iter().all(|role| chat_role(role.as_str())));
    }

    #[test]
    fn render_matches_python_formatting() {
        let fixture = fixture();
        for case in cases(&fixture, "render") {
            let template = Template::from_key(case["template"].as_str().unwrap()).unwrap();
            let lang = lang(&case["lang"]).unwrap();
            let text = render(lang, template, &values(&case["values"]));
            assert_eq!(text, case["text"], "{case}");
        }
    }

    #[test]
    fn detect_matches_python_scores() {
        let fixture = fixture();
        for case in cases(&fixture, "detect") {
            let text = case["text"].as_str().unwrap();
            assert_eq!(detect(text), lang(&case["lang"]), "{text:?}");
        }
    }

    #[test]
    fn chat_memory_matches_python() {
        let fixture = fixture();
        for case in cases(&fixture, "chat_language") {
            assert_eq!(
                Some(chat_language(&langs(&case["recent"]))),
                lang(&case["lang"]),
                "{case}"
            );
        }
        for case in cases(&fixture, "remember") {
            let mut recent = Vec::new();
            for step in case["steps"].as_array().unwrap() {
                remember(&mut recent, step["text"].as_str().unwrap());
                assert_eq!(recent, langs(&step["recent"]), "{step}");
                assert_eq!(Some(chat_language(&recent)), lang(&step["lang"]), "{step}");
            }
        }
        for case in cases(&fixture, "chat_roles") {
            assert_eq!(
                chat_role(case["role"].as_str()),
                case["remembered"],
                "{case}"
            );
        }
        for case in cases(&fixture, "language_for") {
            let recent = langs(&case["recent"]);
            let found = language_for(case["text"].as_str(), case["origin"].is_null(), &recent);
            assert_eq!(Some(found), lang(&case["lang"]), "{case}");
        }
    }

    #[test]
    fn localize_and_refusal_match_python() {
        let fixture = fixture();
        for case in cases(&fixture, "localize") {
            let lang = lang(&case["lang"]).unwrap();
            assert_eq!(
                localize(lang, case["text"].as_str().unwrap()),
                case["result"],
                "{case}"
            );
        }
        for case in cases(&fixture, "refusal") {
            let lang = lang(&case["lang"]).unwrap();
            let cause = case["cause"].as_str().unwrap();
            let text = refusal(lang, cause, case["technical"].as_bool().unwrap());
            assert_eq!(text, case["text"], "{case}");
        }
    }

    #[test]
    fn refusal_text_matches_ledger_refuse_exports() {
        let fixture = fixture();
        for case in cases(&fixture, "refuse") {
            let input = &case["input"];
            let name = case["name"].as_str().unwrap();
            let timer = input["origin"] == "timer";
            let technical = technical_audience(
                timer,
                input["role"].as_str(),
                input["owner_only"].as_bool().unwrap_or(false),
            );
            assert_eq!(technical, case["technical"], "{name}");
            let recent = input.get("recent").map(langs).unwrap_or_default();
            let lang_found =
                language_for(input["text"].as_str(), input["origin"].is_null(), &recent);
            assert_eq!(Some(lang_found), lang(&case["lang"]), "{name}");
            let notice_values = values(&input["notice"]["values"]);
            let notice = match &input["notice"] {
                Json::Null => None,
                notice => Some(
                    match notice["template"].as_str().and_then(Template::from_key) {
                        Some(template) => NoticeOverride::Template(template, &notice_values),
                        None => NoticeOverride::Text(notice["text"].as_str().unwrap()),
                    },
                ),
            };
            let exhausted = &input["exhausted"];
            let refused = Refusal {
                reason: input["reason"].as_str().unwrap(),
                timer,
                post: input["post"].as_bool().unwrap_or(false),
                timer_label: input["timer_label"].as_str(),
                retry_withheld: input["retry_withheld"]
                    .as_str()
                    .is_some_and(|v| !v.is_empty()),
                continued: input["continued"]
                    .as_object()
                    .is_some_and(|v| !v.is_empty()),
                steered: input["steered"].as_u64().unwrap_or(0) as usize,
                carried: input["carried"].as_u64().unwrap_or(0) as usize,
                setup_retries_exhausted: exhausted.is_object().then(|| SetupExhausted {
                    minutes: exhausted["minutes"].as_i64().unwrap(),
                    attempts: exhausted["attempts"].as_i64().unwrap(),
                }),
                technical,
                model_capacity: input["model_capacity"].as_bool().unwrap_or(false),
                notice,
            };
            assert_eq!(refusal_text(&refused, lang_found), case["text"], "{name}");
            assert_eq!(refusal_code(refused.reason), case["refusal"], "{name}");
        }
    }

    #[test]
    fn continuation_text_matches_continue_notice_exports() {
        let fixture = fixture();
        for case in cases(&fixture, "continuation") {
            let recent = langs(&case["recent"]);
            let lang_found = language_for(case["text"].as_str(), true, &recent);
            assert_eq!(Some(lang_found), lang(&case["lang"]), "{case}");
            let kind = match case["kind"].as_str().unwrap() {
                "continue" => Continuation::Deadline,
                "release_continue" => Continuation::Release,
                "server_continue" => Continuation::ServerError,
                "model_recovery" => Continuation::ModelRecovery {
                    rejected: case["rejected"].as_str().unwrap(),
                    target: case["target"].as_str().unwrap(),
                },
                other => panic!("unknown continuation {other}"),
            };
            assert_eq!(
                continuation_text(kind, lang_found),
                case["result"],
                "{case}"
            );
        }
        for case in cases(&fixture, "model_unavailable") {
            let model = case["model"].as_str().unwrap();
            assert_eq!(model_unavailable_text(model), case["text"], "{case}");
        }
    }
}
