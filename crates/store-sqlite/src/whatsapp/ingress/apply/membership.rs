//! Member requests to change chat membership or access require owner authority.
use regex::{RegexSet, RegexSetBuilder};
use std::sync::LazyLock;

static ACCESS_CHANGES: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSetBuilder::new(PATTERNS)
        .case_insensitive(true)
        .build()
        .expect("static WhatsApp member access patterns")
});

pub(super) fn requests_access_change(text: &str) -> bool {
    let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    ACCESS_CHANGES.is_match(&words)
}

const PATTERNS: &[&str] = &[
    r"\b(?:add|re-?add|invite|remove|kick|ban|unban)\b[^.?!\n]{0,60}\b(?:to|from|into|in|out of)\s+(?:the\s+|this\s+|our\s+|that\s+|my\s+)?(?:whatsapp\s+)?(?:group|chat|thread|conversation)\b",
    r"\b(?:add|invite|remove|kick|ban)\b[^.?!\n]{0,60}\bas\s+(?:an?\s+)?(?:admin|admins|administrator|owner|moderator|member|participant)\b",
    r"\b(?:make|promote|demote)\b[^.?!\n]{0,60}\b(?:an?\s+)?(?:admin|administrator|owner|moderator)s?\b",
    r"\b(?:change|update|edit|modify|set|reset|disable|enable|turn\s+on|turn\s+off)\b[^.?!\n]{0,60}\b(?:(?:group|thread|chat|binding|orkestr|bot|conversation|whatsapp)\s+(?:acls?|roles?|permissions?|access|members?|participants?)|acls?|bindings?|roles|permissions|allow-?list|whitelist)\b",
    r"\b(?:grant|give|allow|authori[sz]e|permit)\b[^.?!\n]{0,60}\b(?:access|permissions?|admin|rights|role|roles)\b",
    r"\b(?:approve|accept)\b[^.?!\n]{0,60}\b(?:join\s+requests?|invite|invitation|participant|member)s?\b",
    r"\b(?:grup|gruba|gruptan|grubu|sohbet|sohbete|sohbetten)\b[^.?!\n]{0,60}\b(?:ekle|davet|çıkar|cikar|at|yönetici|yonetici|admin)\w*",
    r"\b(?:ekle|davet\s+et|çıkar|cikar)\w*[^.?!\n]{0,60}\b(?:grup|gruba|gruptan|sohbet|sohbete)\b",
    r"\b(?:yönetici|yonetici|admin)\w*\s+(?:yap|et)\w*",
    r"\b(?:yetki|izin|erişim|erisim)\w*\s+(?:ver|tanı|tani|aç|ac)\w*",
    r"\b(?:füge|fuege|hinzufügen|hinzufuegen|lade|einladen|entferne|entfernen|wirf|rauswerfen)\b[^.?!\n]{0,60}\b(?:gruppe|chat|thread)\b",
    r"\b(?:gruppe|chat)\b[^.?!\n]{0,60}\b(?:hinzufügen|hinzufuegen|einladen|entfernen)\b",
    r"\b(?:zum|zur|als)\s+(?:admin|administrator|besitzer|moderator)\b",
    r"\b(?:berechtigung|berechtigungen|zugriff|rechte)\b[^.?!\n]{0,60}\b(?:ändern|aendern|geben|erteilen|gewähren)\b",
];
