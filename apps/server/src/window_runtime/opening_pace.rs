//! When the next window may start to open.
//!
//! An opening has a fixed time to get its provider ready. On 2026-12-25 six
//! chats opened within twenty seconds on a loaded host and four of them ran
//! out of that time, because each one slowed the others down. So the next
//! opening waits while a running one is slow. What counts is how fast this
//! host opens windows right now, not a number of chats: while they open
//! quickly, any number may follow each other.
use super::controller::Controller;
use orkestr_v2_contracts::ConversationId;
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

/// An opening that needs longer than this shows a loaded host.
const SLOW: Duration = Duration::from_secs(5);
/// One slow opening must not stop every other chat: after this long beside
/// it, the next one may start.
const PATIENCE: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Progress {
    Opening,
    Ready,
    Failed,
}

#[derive(Default)]
struct Pace {
    started: HashMap<ConversationId, Instant>,
    /// The last finished opening failed: one at a time until one succeeds.
    failed: bool,
}

impl Pace {
    fn finish(&mut self, conversation: &ConversationId, progress: Progress) {
        if progress != Progress::Opening && self.started.remove(conversation).is_some() {
            self.failed = progress == Progress::Failed;
        }
    }

    fn room(&self, now: Instant) -> bool {
        let age = |at: &Instant| now.saturating_duration_since(*at);
        let (Some(oldest), Some(newest)) = (
            self.started.values().map(age).max(),
            self.started.values().map(age).min(),
        ) else {
            return true;
        };
        newest >= PATIENCE || (!self.failed && oldest < SLOW)
    }
}

#[derive(Default)]
pub(super) struct OpeningPace(Mutex<Pace>);

impl Controller {
    /// A fresh window of this chat was admitted; its provider starts now.
    pub(super) fn opening_started(&self, conversation: &ConversationId) {
        if let Ok(mut pace) = self.opening_pace.0.lock() {
            pace.started.insert(conversation.clone(), Instant::now());
        }
    }

    /// Whether one more window may start to open now. Caller holds `opening`.
    pub(super) async fn opening_has_room(&self) -> bool {
        let running: Vec<_> = match self.opening_pace.0.lock() {
            Ok(pace) => pace.started.keys().cloned().collect(),
            Err(_) => return true,
        };
        for conversation in running {
            let progress = if self
                .snapshot(&self.config.owner_id, &conversation)
                .is_some()
            {
                Progress::Ready
            } else if self.live_owner(&conversation).await {
                Progress::Opening
            } else {
                Progress::Failed
            };
            if let Ok(mut pace) = self.opening_pace.0.lock() {
                pace.finish(&conversation, progress);
            }
        }
        self.opening_pace
            .0
            .lock()
            .map_or(true, |pace| pace.room(Instant::now()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn openings_follow_each_other_only_while_they_are_quick() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let chat = |n: u128| ConversationId(Uuid::from_u128(n));
        let mut pace = Pace::default();
        assert!(pace.room(at(0)));
        // A quick host: no fixed number of chats.
        for n in 1..=20 {
            pace.started.insert(chat(n), at(0));
            assert!(pace.room(at(4)));
        }
        // The same openings are slow: the next one waits, though not for ever.
        assert!(!pace.room(at(5)));
        assert!(!pace.room(at(14)));
        assert!(pace.room(at(15)));
        for n in 1..=20 {
            pace.finish(&chat(n), Progress::Ready);
        }
        assert!(pace.room(at(16)));
        // One failed: only one at a time until an opening succeeds again.
        pace.started.insert(chat(1), at(20));
        pace.finish(&chat(1), Progress::Failed);
        assert!(pace.room(at(21)));
        pace.started.insert(chat(2), at(21));
        assert!(!pace.room(at(22)));
        pace.finish(&chat(2), Progress::Ready);
        pace.started.insert(chat(3), at(23));
        assert!(pace.room(at(24)));
    }
}
