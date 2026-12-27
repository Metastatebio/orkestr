//! The test chats of the release train, which never take part in the list.
use serde::Deserialize;
use std::{collections::BTreeSet, io::Read, sync::OnceLock};
use uuid::Uuid;

const RESERVED_POOL: &str = "ORKESTR_V2_TASK_CENTER_RESERVED_POOL";
const REQUIRED_RESERVED: &str = "ORKESTR_V2_TASK_CENTER_REQUIRED_RESERVED";

#[derive(Deserialize)]
struct ReservedPool {
    conversations: BTreeSet<Uuid>,
}

impl ReservedPool {
    /// The pool counts only when it holds every chat the host requires, a list set apart
    /// from the file, so that a shortened file opens no reserved chat to enrollment.
    fn validated(self, required: &str) -> Option<BTreeSet<Uuid>> {
        let pool = self.conversations;
        let complete = required
            .split(',')
            .all(|id| Uuid::parse_str(id.trim()).is_ok_and(|id| pool.contains(&id)));
        (complete && !pool.contains(&Uuid::nil())).then_some(pool)
    }
}

/// Read once per process. A host without test chats sets neither variable and
/// has an empty pool. `None`: the pool is set up but not usable, so no chat may
/// join.
pub(crate) fn get() -> Option<&'static BTreeSet<Uuid>> {
    static POOL: OnceLock<Option<BTreeSet<Uuid>>> = OnceLock::new();
    POOL.get_or_init(|| {
        let (path, required) = (
            std::env::var_os(RESERVED_POOL),
            std::env::var_os(REQUIRED_RESERVED),
        );
        if path.is_none() && required.is_none() {
            return Some(BTreeSet::new());
        }
        let pool = path.zip(required).and_then(|(path, required)| {
            let mut bytes = Vec::new();
            let file = std::fs::File::open(path).ok()?;
            file.take(1024 * 1024).read_to_end(&mut bytes).ok()?;
            let pool: ReservedPool = serde_json::from_slice(&bytes).ok()?;
            pool.validated(required.to_str()?)
        });
        if pool.is_none() {
            eprintln!("orkestr-v2-server ledger_take_in off: the reserved pool is not usable");
        }
        pool
    })
    .as_ref()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reserved_pool_counts_only_with_every_required_chat() {
        let [nil, a, b, c] = [0, 1, 2, 3].map(Uuid::from_u128);
        let validated = |pool: &[Uuid], required: &str| {
            let conversations = pool.iter().copied().collect();
            ReservedPool { conversations }.validated(required)
        };
        let required = format!("{a}, {b}");
        assert_eq!(
            validated(&[a, b, c], &required),
            Some(BTreeSet::from([a, b, c]))
        );
        for pool in [&[][..], &[a][..], &[a, c][..], &[nil, a, b][..]] {
            assert_eq!(validated(pool, &required), None);
        }
        for required in ["", "not-an-id", &format!("{a},")] {
            assert_eq!(validated(&[a, b], required), None);
        }
    }
}
