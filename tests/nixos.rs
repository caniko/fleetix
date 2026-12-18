#![cfg(feature = "nixos")]

use fleetix::deployment::nixos::{
    attempt::LeaseState,
    checkpoint::{self, CheckpointExpectation, CheckpointRead},
    reconcile::{Decision, Outcome, TargetObservation, decide},
    train::activation_waves,
    transfer_candidate_verified,
};

#[test]
fn dispatched_lease_survives_unknown_outcome_and_failed_settlement() {
    let mut lease = LeaseState::acquired(true);
    lease.dispatch();
    assert_eq!(
        lease.release::<()>(|_| panic!("dispatched lease released")),
        Ok(false)
    );
    lease.finish("activated");
    assert_eq!(lease.release(|_| Err("write failed")), Err("write failed"));
    assert_eq!(
        lease.release(|outcome| {
            assert_eq!(outcome, Some("activated"));
            Ok::<_, ()>(())
        }),
        Ok(true)
    );
    assert_eq!(
        lease.release::<()>(|_| panic!("double settlement")),
        Ok(false)
    );
}

#[test]
fn rollback_evidence_is_not_recaptured_over_another_attempt() {
    let expected = CheckpointExpectation {
        target: "server",
        attempt_id: "new",
        candidate: "next",
        action: "switch",
        requires_profile: true,
    };
    let stored =
        "v1\ntarget=server\nattempt=old\ncandidate=next\naction=switch\nsystem=old\nprofile=old\n";
    let result = checkpoint::resolve(
        "v1",
        &expected,
        true,
        Ok(stored.into()),
        || panic!("recaptured"),
        |_| panic!("overwritten"),
    );
    assert!(matches!(result, Err(CheckpointRead::Incompatible(_))));
}

#[test]
fn lost_reply_needs_known_generation_and_quiescent_target() {
    let observe = |current: &str| TargetObservation::Inactive {
        current_system: current.into(),
    };
    assert!(matches!(
        decide("new", Some("old"), &observe("old"), None),
        Decision::Settle(Outcome::Retryable)
    ));
    assert!(matches!(
        decide("new", Some("old"), &observe("other"), None),
        Decision::RetainUnknown
    ));
    assert!(matches!(
        decide(
            "new",
            Some("old"),
            &TargetObservation::Active,
            Some(Outcome::Failed)
        ),
        Decision::Keep
    ));
}

#[test]
fn stale_preparation_must_be_verified_again_after_copy() {
    let mut copied = false;
    let result = transfer_candidate_verified(
        "candidate",
        "server",
        true,
        |_, _| {
            copied = true;
            Ok(())
        },
        |_, _| Ok(false),
        &mut 0,
        &mut 0,
    );
    assert!(copied);
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("incomplete on server")
    );
}

#[test]
fn degraded_settlement_requires_the_observed_candidate() {
    let settle = |system: &str| {
        decide(
            "candidate",
            Some("previous"),
            &TargetObservation::Inactive {
                current_system: system.into(),
            },
            Some(Outcome::ActivatedDegraded),
        )
    };
    assert!(matches!(
        settle("candidate"),
        Decision::Settle(Outcome::ActivatedDegraded)
    ));
    assert!(matches!(settle("previous"), Decision::RetainUnknown));
}

#[test]
fn client_gateways_wait_for_their_dependents_in_either_input_order() {
    for hosts in [["gateway", "client"], ["client", "gateway"]] {
        let (parallel, serial) = activation_waves(
            hosts.to_vec(),
            "driver",
            |name| *name,
            |_| false,
            |provider, dependent| provider == "gateway" && dependent == "client",
        );
        assert_eq!(parallel, ["client"]);
        assert_eq!(serial, ["gateway"]);
    }
}
