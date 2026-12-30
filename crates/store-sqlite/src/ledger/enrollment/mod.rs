//! Owner-managed Task Center participation.
//! Retires: W4-09 (enrollment from the older runtime)
use super::*;
use orkestr_v2_contracts::task_center::*;

mod policy;
mod take_in;
#[cfg(test)]
mod tests;

#[cfg(test)]
pub(super) use policy::enrollment_time;
pub(crate) use policy::PARTICIPATING;
pub(super) use policy::{change, footer_enabled};
pub(super) use take_in::outside;
