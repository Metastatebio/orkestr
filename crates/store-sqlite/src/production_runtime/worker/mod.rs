//! Checks of stored Worker runs. Orkestr starts no Workers; a stored run keeps
//! its exact parent lineage, so nothing can act on it under another parent.
use super::*;
use orkestr_v2_contracts::RunId;
mod lineage;
mod retained_parent;
