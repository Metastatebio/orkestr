//! Closed mutually exclusive native tool profiles.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolProfile {
    None,
    DeskLogin,
}
