//! Accepted answers: replies to a person's input, timer and ledger
//! continuation finals, owner web messages and their answers, returned
//! thread-ask answers and task updates.

use super::{Action, CoreView, ObserverError, Pass};

/// The answer slice's rebuildable state.
#[derive(Debug, Default)]
pub struct State {}

/// One pass of the answer slice.
pub async fn step<V: CoreView>(
    _pass: &Pass<'_, V>,
    _state: &mut State,
) -> Result<Vec<Action>, ObserverError> {
    Ok(Vec::new())
}
