//! Route a confirmation only while it still refers to one unambiguous live transfer.
//! The existing engine cancellation controls are process-wide; a CPUI dialog must
//! not silently turn an ambiguous click into a different operation.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Direction {
    Receive,
    Send,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub direction: Direction,
    pub session: String,
    pub operation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Choice {
    Continue,
    Keep,
    Discard,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Commit {
    pub target: Target,
    pub discard_partial: bool,
}

#[derive(Default)]
pub(super) struct Confirmation(Option<Target>);

impl Confirmation {
    /// The caller supplies all cancellable operations, not just the selected
    /// window. Do not open the prompt if that snapshot is unknown/incomplete.
    pub(super) fn open(&mut self, selected: Target, active: &[Target]) -> bool {
        if self.0.is_some()
            || selected.session.trim().is_empty()
            || active != std::slice::from_ref(&selected)
        {
            return false;
        }
        self.0 = Some(selected);
        true
    }

    /// Take before doing anything, so duplicated dismissals or clicks cannot
    /// repeat the intent. Require the same identity/direction/generation again.
    pub(super) fn resolve(&mut self, choice: Choice, active: &[Target]) -> Option<Commit> {
        let target = self.0.take()?;
        if choice == Choice::Continue || active != std::slice::from_ref(&target) {
            return None;
        }
        Some(Commit {
            target,
            discard_partial: choice == Choice::Discard,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transfer(direction: Direction, session: &str, operation: u64) -> Target {
        Target {
            direction,
            session: session.to_owned(),
            operation,
        }
    }

    #[test]
    fn confirm_is_one_shot_and_open_cannot_replace_the_existing_target() {
        let target = transfer(Direction::Receive, "exact-key-A", 10);
        let mut guard = Confirmation::default();
        let live = std::slice::from_ref(&target);
        assert!(guard.open(target.clone(), live));
        assert!(!guard.open(target.clone(), live));
        assert_eq!(
            guard.resolve(Choice::Keep, live),
            Some(Commit {
                target: target.clone(),
                discard_partial: false
            })
        );
        assert_eq!(guard.resolve(Choice::Discard, live), None);
        assert!(guard.open(target.clone(), live));
        assert_eq!(
            guard.resolve(Choice::Discard, live),
            Some(Commit {
                target: target.clone(),
                discard_partial: true
            })
        );
    }

    #[test]
    fn dismiss_or_stale_receipt_never_commits() {
        let target = transfer(Direction::Receive, "exact-key-A", 10);
        let live = std::slice::from_ref(&target);
        for later in [
            Vec::new(),
            vec![transfer(Direction::Send, "exact-key-A", 10)],
            vec![transfer(Direction::Receive, "exact-key-B", 10)],
            vec![transfer(Direction::Receive, "exact-key-A", 11)],
            vec![target.clone(), transfer(Direction::Send, "exact-key-B", 12)],
        ] {
            let mut guard = Confirmation::default();
            assert!(guard.open(target.clone(), live));
            assert_eq!(guard.resolve(Choice::Discard, &later), None);
            assert_eq!(guard.resolve(Choice::Keep, live), None);
        }
        let mut guard = Confirmation::default();
        assert!(guard.open(target.clone(), live));
        assert_eq!(guard.resolve(Choice::Continue, live), None);
        assert_eq!(guard.resolve(Choice::Discard, live), None);
    }

    #[test]
    fn ambiguous_or_empty_selection_cannot_open_a_confirmation() {
        let a = transfer(Direction::Receive, "exact-key-A", 10);
        let b = transfer(Direction::Receive, "exact-key-B", 10);
        let blank = transfer(Direction::Receive, "", 10);
        let mut guard = Confirmation::default();
        assert!(!guard.open(a.clone(), &[]));
        assert!(!guard.open(a.clone(), &[a, b]));
        assert!(!guard.open(blank.clone(), std::slice::from_ref(&blank)));
    }
}
