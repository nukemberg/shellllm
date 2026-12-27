//! Validation of model answers before they reach the user. Nothing here ever
//! executes the command. See docs/DESIGN.md §6.

pub mod binaries;
pub mod danger;
pub mod flags;
pub mod syntax;

/// Outcome of the objective validators for one answer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Verdict {
    /// Reasons to reject the answer and escalate. Empty = pass.
    pub failures: Vec<String>,
    /// Informational tags (e.g. "destructive"); never cause escalation.
    pub tags: Vec<String>,
}

impl Verdict {
    pub fn ok(&self) -> bool {
        self.failures.is_empty()
    }
}
