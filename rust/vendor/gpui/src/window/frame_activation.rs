//! Exact candidate-to-activated scene custody. This is not a GPU acknowledgment.
use crate::WindowId;

/// Opaque identity of a real candidate draw for one generational WindowId.
/// Only the owning Window can capture it during prepaint and activate it after
/// complete Ready paint, native input handoff and the actual frame swap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameActivationToken {
    pub(super) window: WindowId,
    generation: u64,
}
#[derive(Default)]
pub(super) struct FrameCustody {
    generation: u64,
    candidate: Option<FrameActivationToken>,
    activated: Option<FrameActivationToken>,
    exhausted: bool,
}
impl FrameCustody {
    pub(super) fn begin(&mut self, window: WindowId) -> anyhow::Result<FrameActivationToken> {
        if self.exhausted {
            anyhow::bail!("candidate frame generation is exhausted");
        }
        let Some(generation) = self.generation.checked_add(1) else {
            self.exhausted = true;
            self.candidate = None;
            self.activated = None;
            anyhow::bail!("candidate frame generation is exhausted");
        };
        let token = FrameActivationToken { window, generation };
        self.generation = generation;
        self.candidate = Some(token);
        Ok(token)
    }
    pub(super) fn candidate(&self) -> Option<FrameActivationToken> {
        (!self.exhausted).then_some(self.candidate).flatten()
    }
    pub(super) fn activate(&mut self, token: FrameActivationToken) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.exhausted && self.candidate == Some(token),
            "superseded candidate frame cannot activate"
        );
        self.activated = Some(token);
        Ok(())
    }
    pub(super) fn is_activated(&self, token: FrameActivationToken) -> bool {
        !self.exhausted && self.activated == Some(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn checked_generations_never_relabel_superseded_or_foreign_candidates() {
        let mut custody = FrameCustody::default();
        let first = custody.begin(WindowId::from(1)).unwrap();
        assert!(!custody.is_activated(first));
        let second = custody.begin(WindowId::from(1)).unwrap();
        assert!(custody.activate(first).is_err());
        custody.activate(second).unwrap();
        assert!(!custody.is_activated(first));
        assert!(custody.is_activated(second));
        let mut other = FrameCustody::default();
        let foreign = other.begin(WindowId::from(2)).unwrap();
        assert!(!custody.is_activated(foreign));
        assert!(custody.activate(foreign).is_err());
    }
    #[test]
    fn exhaustion_clears_both_candidate_and_activation_without_wrapping() {
        let mut custody = FrameCustody::default();
        let first = custody.begin(WindowId::from(1)).unwrap();
        custody.activate(first).unwrap();
        custody.generation = u64::MAX;
        assert!(custody.begin(WindowId::from(1)).is_err());
        assert_eq!(custody.candidate(), None);
        assert!(!custody.is_activated(first));
        assert!(custody.activate(first).is_err());
        assert!(custody.begin(WindowId::from(2)).is_err());
    }
}
