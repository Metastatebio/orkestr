//! The small calendar subset Core can evaluate itself. Anything else is refused
//! visibly rather than scheduled approximately.

const DAY_MS: i64 = 86_400_000;
const MINUTE_MS: i64 = 60_000;

pub(super) enum Field {
    Any,
    Every(u32),
    List(Vec<u32>),
}

impl Field {
    fn parse(text: &str, max: u32) -> Option<Self> {
        if text == "*" {
            return Some(Self::Any);
        }
        if let Some((start, step)) = text.split_once('/') {
            let (start, step): (u32, u32) = (start.parse().ok()?, step.parse().ok()?);
            return (start == 0 && step > 0 && step <= max).then_some(Self::Every(step));
        }
        let mut values = Vec::new();
        for part in text.split(',') {
            let value: u32 = part.parse().ok()?;
            if value >= max {
                return None;
            }
            values.push(value);
        }
        Some(Self::List(values))
    }

    fn matches(&self, value: u32) -> bool {
        match self {
            Self::Any => true,
            Self::Every(step) => value.is_multiple_of(*step),
            Self::List(values) => values.contains(&value),
        }
    }
}

/// Accepts `minutely`, `hourly`, `daily` and `HOUR:MINUTE` where each side is
/// `*`, a comma list, or `0/N`. Evaluated in UTC.
pub(super) fn parse(expression: &str) -> Option<(Field, Field)> {
    match expression.trim() {
        "minutely" => return Some((Field::Any, Field::Any)),
        "hourly" => return Some((Field::Any, Field::List(vec![0]))),
        "daily" => return Some((Field::List(vec![0]), Field::List(vec![0]))),
        _ => {}
    }
    let (hour, minute) = expression.trim().split_once(':')?;
    Some((Field::parse(hour, 24)?, Field::parse(minute, 60)?))
}

/// First matching minute strictly after `after_ms`, or None when the
/// expression is unsupported or never fires within eight days.
pub(super) fn next_fire(expression: &str, after_ms: i64) -> Option<i64> {
    let (hours, minutes) = parse(expression)?;
    let mut at = (after_ms.div_euclid(MINUTE_MS) + 1).checked_mul(MINUTE_MS)?;
    for _ in 0..(8 * DAY_MS / MINUTE_MS) {
        let in_day = at.rem_euclid(DAY_MS);
        let (hour, minute) = (
            (in_day / 3_600_000) as u32,
            (in_day / MINUTE_MS % 60) as u32,
        );
        if hours.matches(hour) && minutes.matches(minute) {
            return Some(at);
        }
        at = at.checked_add(MINUTE_MS)?;
    }
    None
}

#[test]
fn evaluates_the_supported_subset() {
    assert_eq!(next_fire("*:0/15", 0), Some(15 * MINUTE_MS));
    assert_eq!(next_fire("*:0/15", 15 * MINUTE_MS), Some(30 * MINUTE_MS));
    assert_eq!(next_fire("hourly", 1), Some(3_600_000));
    assert_eq!(next_fire("daily", 1), Some(DAY_MS));
    assert_eq!(
        next_fire("3:10,40", 0),
        Some(3 * 3_600_000 + 10 * MINUTE_MS)
    );
    for refused in ["Mon *-*-* 03:00", "*:*:30", "*:15/5", "*:60", ""] {
        assert_eq!(next_fire(refused, 0), None, "{refused}");
    }
}
