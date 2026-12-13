pub(crate) type ContentHash = [u8; 32];

/// A validated update plan, supplied by the caller rather than reconstructed from journal phases.
#[derive(Clone, Copy, Debug)]
pub(crate) struct UpdatePlan {
    pub(crate) original: ContentHash,
    pub(crate) replacement: ContentHash,
    pub(crate) old_receipt: ContentHash,
    pub(crate) new_receipt: ContentHash,
    pub(crate) recovery: ContentHash,
}

/// Missing means absence was established; a read error or untrusted path is Unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Evidence<T> {
    Missing,
    Present(T),
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PreviousHashes {
    pub(crate) payload: ContentHash,
    pub(crate) recovery: ContentHash,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Observation {
    pub(crate) current: Evidence<ContentHash>,
    pub(crate) stage: Evidence<ContentHash>,
    pub(crate) previous: Evidence<PreviousHashes>,
    pub(crate) receipt: Evidence<ContentHash>,
    /// True only after the external health check for the currently observed replacement.
    pub(crate) replacement_healthy: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopReason {
    AmbiguousPlan,
    UnverifiedCurrent,
    UnverifiedReceipt,
    UnverifiedStage,
    MissingStage,
    UnverifiedPrevious,
    PreviousAlreadyPresent,
    MissingPrevious,
    UnverifiedReplacementHealth,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecoveryDecision {
    /// No I/O is permitted by this decision; a caller must obtain explicit execution approval.
    AwaitSwitchApproval,
    /// Replacement was already installed. Only recording the new receipt is eligible.
    RecordReceipt,
    /// Only the named, fully matched artifacts are eligible for removal after rechecking them.
    Cleanup {
        stage: bool,
        previous: bool,
    },
    Complete,
    Stop(StopReason),
}

/// Decide from observed hashes only; names or phase strings are not evidence.
///
/// | Current | Receipt | Other evidence | Eligible action |
/// |---|---|---|---|
/// | A | Old | Verified B in stage, previous absent | Wait for approval |
/// | B | Old | Previous contains A and the verified recovery record | Record receipt only |
/// | B | New | B externally healthy, residual objects individually verified | Clean those objects only |
/// | B | New | B externally healthy, no residual objects | Complete |
///
/// An unknown or contradictory observation always stops without modifying anything.
pub(crate) fn decide_recovery(plan: &UpdatePlan, observed: &Observation) -> RecoveryDecision {
    use Evidence::{Missing, Present, Unknown};
    use RecoveryDecision::{AwaitSwitchApproval, Cleanup, Complete, RecordReceipt, Stop};
    use StopReason::*;

    if plan.original == plan.replacement || plan.old_receipt == plan.new_receipt {
        return Stop(AmbiguousPlan);
    }
    let replacement = match observed.current {
        Present(hash) if hash == plan.original => false,
        Present(hash) if hash == plan.replacement => true,
        _ => return Stop(UnverifiedCurrent),
    };
    let new_receipt = match observed.receipt {
        Present(hash) if hash == plan.old_receipt => false,
        Present(hash) if hash == plan.new_receipt && replacement => true,
        _ => return Stop(UnverifiedReceipt),
    };
    let stage = match observed.stage {
        Missing => false,
        Present(hash) if hash == plan.replacement => true,
        Present(_) | Unknown => return Stop(UnverifiedStage),
    };
    let previous = match observed.previous {
        Missing => false,
        Present(hashes) if hashes.payload == plan.original && hashes.recovery == plan.recovery => {
            true
        }
        Present(_) | Unknown => return Stop(UnverifiedPrevious),
    };

    match (replacement, new_receipt) {
        (false, _) if previous => Stop(PreviousAlreadyPresent),
        (false, _) if !stage => Stop(MissingStage),
        (false, _) => AwaitSwitchApproval,
        (true, false) if previous => RecordReceipt,
        (true, false) => Stop(MissingPrevious),
        (true, true) if !observed.replacement_healthy => Stop(UnverifiedReplacementHealth),
        (true, true) if stage || previous => Cleanup { stage, previous },
        (true, true) => Complete,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Evidence::{Missing, Present, Unknown};
    use RecoveryDecision::{AwaitSwitchApproval, Cleanup, Complete, RecordReceipt, Stop};
    use StopReason::*;

    const PLAN: UpdatePlan = UpdatePlan {
        original: [1; 32],
        replacement: [2; 32],
        old_receipt: [3; 32],
        new_receipt: [4; 32],
        recovery: [5; 32],
    };
    const PREVIOUS: Evidence<PreviousHashes> = Present(PreviousHashes {
        payload: PLAN.original,
        recovery: PLAN.recovery,
    });
    const READY: Observation = Observation {
        current: Present(PLAN.original),
        stage: Present(PLAN.replacement),
        previous: Missing,
        receipt: Present(PLAN.old_receipt),
        replacement_healthy: false,
    };
    const SWITCHED: Observation = Observation {
        current: Present(PLAN.replacement),
        stage: Missing,
        previous: PREVIOUS,
        ..READY
    };
    const RECORDED: Observation = Observation {
        receipt: Present(PLAN.new_receipt),
        ..SWITCHED
    };

    #[test]
    fn before_switch_requires_a_verified_stage_and_no_previous_slot() {
        assert_eq!(decide_recovery(&PLAN, &READY), AwaitSwitchApproval);
        for (observed, reason) in [
            (
                Observation {
                    stage: Missing,
                    ..READY
                },
                MissingStage,
            ),
            (
                Observation {
                    stage: Unknown,
                    ..READY
                },
                UnverifiedStage,
            ),
            (
                Observation {
                    stage: Present(PLAN.original),
                    ..READY
                },
                UnverifiedStage,
            ),
            (
                Observation {
                    previous: PREVIOUS,
                    ..READY
                },
                PreviousAlreadyPresent,
            ),
            (
                Observation {
                    previous: Unknown,
                    ..READY
                },
                UnverifiedPrevious,
            ),
            (
                Observation {
                    receipt: Present(PLAN.new_receipt),
                    ..READY
                },
                UnverifiedReceipt,
            ),
        ] {
            assert_eq!(decide_recovery(&PLAN, &observed), Stop(reason));
        }
    }

    #[test]
    fn interrupted_switch_eligible_to_record_only_when_recovery_is_verified() {
        assert_eq!(decide_recovery(&PLAN, &SWITCHED), RecordReceipt);
        assert_eq!(
            decide_recovery(
                &PLAN,
                &Observation {
                    stage: READY.stage,
                    ..SWITCHED
                }
            ),
            RecordReceipt
        );
        for (previous, reason) in [
            (Missing, MissingPrevious),
            (Unknown, UnverifiedPrevious),
            (
                Present(PreviousHashes {
                    payload: PLAN.replacement,
                    recovery: PLAN.recovery,
                }),
                UnverifiedPrevious,
            ),
            (
                Present(PreviousHashes {
                    payload: PLAN.original,
                    recovery: [0; 32],
                }),
                UnverifiedPrevious,
            ),
        ] {
            assert_eq!(
                decide_recovery(
                    &PLAN,
                    &Observation {
                        previous,
                        ..SWITCHED
                    }
                ),
                Stop(reason)
            );
        }
    }

    #[test]
    fn successful_receipt_only_releases_known_artifacts_after_health_check() {
        assert_eq!(
            decide_recovery(&PLAN, &RECORDED),
            Stop(UnverifiedReplacementHealth)
        );
        for (stage, previous, expected) in [
            (
                Missing,
                PREVIOUS,
                Cleanup {
                    stage: false,
                    previous: true,
                },
            ),
            (
                READY.stage,
                Missing,
                Cleanup {
                    stage: true,
                    previous: false,
                },
            ),
            (
                READY.stage,
                PREVIOUS,
                Cleanup {
                    stage: true,
                    previous: true,
                },
            ),
            (Missing, Missing, Complete),
            (Unknown, PREVIOUS, Stop(UnverifiedStage)),
            (READY.stage, Unknown, Stop(UnverifiedPrevious)),
        ] {
            assert_eq!(
                decide_recovery(
                    &PLAN,
                    &Observation {
                        stage,
                        previous,
                        replacement_healthy: true,
                        ..RECORDED
                    }
                ),
                expected
            );
        }
    }

    #[test]
    fn invalid_identity_or_receipt_never_recovers_even_when_marked_healthy() {
        assert_eq!(
            decide_recovery(
                &UpdatePlan {
                    replacement: PLAN.original,
                    ..PLAN
                },
                &READY
            ),
            Stop(AmbiguousPlan)
        );
        assert_eq!(
            decide_recovery(
                &UpdatePlan {
                    new_receipt: PLAN.old_receipt,
                    ..PLAN
                },
                &READY
            ),
            Stop(AmbiguousPlan)
        );
        for current in [Missing, Unknown, Present([0; 32])] {
            assert_eq!(
                decide_recovery(
                    &PLAN,
                    &Observation {
                        current,
                        replacement_healthy: true,
                        ..RECORDED
                    }
                ),
                Stop(UnverifiedCurrent)
            );
        }
        for receipt in [Missing, Unknown, Present([0; 32])] {
            assert_eq!(
                decide_recovery(
                    &PLAN,
                    &Observation {
                        receipt,
                        replacement_healthy: true,
                        ..RECORDED
                    }
                ),
                Stop(UnverifiedReceipt)
            );
        }
    }
}
