//! Closed mutually exclusive native tool profiles.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolProfile {
    None,
    DeskLogin,
    WorkspaceExec,
    /// Operator-configured trusted command profile (background jobs).
    TrustedWorkspaceExec,
}
impl ToolProfile {
    /// `Some(trusted)` for either workspace command profile.
    pub(super) fn workspace(self) -> Option<bool> {
        match self {
            Self::WorkspaceExec => Some(false),
            Self::TrustedWorkspaceExec => Some(true),
            Self::None | Self::DeskLogin => None,
        }
    }
}
