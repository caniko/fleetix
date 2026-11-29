use fleetix::build_train::*;
use std::collections::{BTreeMap, BTreeSet};

fn goal(name: &str) -> Goal {
    Goal {
        derivation: name.into(),
        output: "out".into(),
    }
}

fn graph(entries: &[(&str, &[&str])]) -> Graph {
    entries
        .iter()
        .map(|(name, deps)| {
            (
                goal(name),
                Definition {
                    output_path: format!("/store/{name}"),
                    dependencies: deps.iter().map(|dep| goal(dep)).collect(),
                    operation: Operation::Build,
                },
            )
        })
        .collect()
}

fn request(id: &str, host: &str, root: &str) -> Request {
    Request {
        attempt: id.into(),
        target: host.into(),
        source: format!("source-{id}"),
        roots: BTreeSet::from([goal(root)]),
        activates: true,
    }
}

#[test]
fn filtered_dispatch_leaves_excluded_work_pending_and_preserves_dependencies() {
    let mut train = Train::new("overflow".into(), 10);
    let graph = graph(&[("heavy", &[]), ("light", &[]), ("dependent", &["heavy"])]);
    for root in ["heavy", "light", "dependent"] {
        let mut request = request(root, "checks", root);
        request.activates = false;
        train.submit(request, graph.clone(), 0).unwrap();
    }
    let eligible = |goal: &Goal, _: &Definition| goal.derivation != "heavy";
    let local = train
        .dispatch_where(0, |goal, definition| !eligible(goal, definition))
        .unwrap()
        .unwrap();
    assert_eq!(local.goal, goal("heavy"));
    let remote = train.dispatch_where(0, eligible).unwrap().unwrap();
    assert_eq!(remote.goal, goal("light"));
    assert!(train.dispatch_where(0, eligible).unwrap().is_none());
    train.finish(&remote, Err("independent failure".into()));
    train.finish(&local, Ok(()));
    let dependent = train.dispatch_where(1, eligible).unwrap().unwrap();
    assert_eq!(dependent.goal, goal("dependent"));
    train.finish(&dependent, Ok(()));
    assert_eq!(train.outcome("dependent").unwrap(), Outcome::Ready);
    assert!(matches!(
        train.outcome("light").unwrap(),
        Outcome::Failed(_)
    ));
}

#[test]
fn filtered_dispatch_does_not_consume_rejected_goals_or_duplicate_named_builds() {
    let mut train = Train::new("overflow".into(), 10);
    let mut definitions = graph(&[("multi", &[])]);
    let mut dev = goal("multi");
    dev.output = "dev".into();
    definitions.insert(
        dev.clone(),
        Definition {
            output_path: "/store/multi-dev".into(),
            ..definitions[&goal("multi")].clone()
        },
    );
    let mut request = request("a", "checks", "multi");
    request.roots.insert(dev);
    train.submit(request, definitions, 0).unwrap();
    let before = serde_json::to_value(&train).unwrap();
    assert!(train.dispatch_where(0, |_, _| false).unwrap().is_none());
    assert_eq!(serde_json::to_value(&train).unwrap(), before);
    let running = train.dispatch_where(0, |_, _| true).unwrap().unwrap();
    assert!(train.dispatch(0).unwrap().is_none());
    train.finish(&running, Ok(()));
    let valid = train.nodes.keys().cloned().collect();
    train.reconcile(&valid);
    assert_eq!(train.outcome("a").unwrap(), Outcome::Ready);
}

#[test]
fn late_join_reorders_only_pending_ready_work_and_completes_independently() {
    let mut train = Train::new("builder-policy".into(), 10);
    train
        .submit(
            request("a", "atlas", "atlas"),
            graph(&[
                ("atlas", &["busy", "exclusive", "shared"]),
                ("busy", &[]),
                ("exclusive", &[]),
                ("shared", &[]),
            ]),
            0,
        )
        .unwrap();
    let busy = train.dispatch(0).unwrap().unwrap();
    assert_eq!(busy.goal, goal("busy"));
    train
        .submit(
            request("m", "murph", "murph"),
            graph(&[("murph", &["shared"]), ("shared", &[])]),
            1,
        )
        .unwrap();
    assert!(matches!(
        train.nodes[&goal("busy")].state,
        NodeState::Running { .. }
    ));
    let shared = train.dispatch(1).unwrap().unwrap();
    assert_eq!(shared.goal, goal("shared"));
    train.finish(&shared, Ok(()));
    let murph = train.dispatch(2).unwrap().unwrap();
    assert_eq!(murph.goal, goal("murph"));
    train.finish(&murph, Ok(()));
    assert_eq!(train.outcome("m").unwrap(), Outcome::Ready);
    assert_eq!(train.outcome("a").unwrap(), Outcome::Pending);
    train.finish(&busy, Ok(()));
    assert_eq!(train.dispatch(3).unwrap().unwrap().goal, goal("exclusive"));
}

#[test]
fn cancellation_and_failure_do_not_poison_other_branches() {
    let mut train = Train::new("p".into(), 10);
    train
        .submit(
            request("a", "atlas", "atlas"),
            graph(&[("atlas", &["shared"]), ("shared", &[])]),
            0,
        )
        .unwrap();
    train
        .submit(
            request("m", "murph", "murph"),
            graph(&[("murph", &["shared"]), ("shared", &[])]),
            1,
        )
        .unwrap();
    train.cancel("m").unwrap();
    let shared = train.dispatch(1).unwrap().unwrap();
    train.finish(&shared, Err("compiler failure".into()));
    assert!(matches!(train.outcome("a").unwrap(), Outcome::Failed(_)));
    assert_eq!(train.outcome("m").unwrap(), Outcome::Cancelled);
    train
        .submit(
            request("s", "starlord", "independent"),
            graph(&[("independent", &[])]),
            2,
        )
        .unwrap();
    assert_eq!(
        train.dispatch(2).unwrap().unwrap().goal,
        goal("independent")
    );
}

#[test]
fn retry_of_a_shared_failure_keeps_other_failed_requests_terminal() {
    let mut train = Train::new("p".into(), 10);
    for (attempt, target) in [("a", "atlas"), ("m", "murph")] {
        train
            .submit(
                request(attempt, target, target),
                graph(&[(target, &["shared"]), ("shared", &[])]),
                0,
            )
            .unwrap();
    }
    let shared = train.dispatch(0).unwrap().unwrap();
    train.finish(&shared, Err("shared compiler failure".into()));
    let atlas_failure = train.outcome("a").unwrap();
    assert!(matches!(atlas_failure, Outcome::Failed(_)));

    train.retry("m").unwrap();
    assert_eq!(train.outcome("a").unwrap(), atlas_failure);
    assert_eq!(train.outcome("m").unwrap(), Outcome::Pending);
    assert!(train.dispatch(1).unwrap().is_none());

    train.admit("m").unwrap();
    let shared = train.dispatch(1).unwrap().unwrap();
    train.finish(&shared, Ok(()));
    let murph = train.dispatch(2).unwrap().unwrap();
    assert_eq!(murph.goal, goal("murph"));
    train.finish(&murph, Ok(()));
    assert_eq!(train.outcome("m").unwrap(), Outcome::Ready);
    assert_eq!(train.outcome("a").unwrap(), atlas_failure);
    assert!(train.dispatch(3).unwrap().is_none());

    train.retry("a").unwrap();
    assert!(train.dispatch(3).unwrap().is_none());
    train.admit("a").unwrap();
    assert_eq!(train.dispatch(3).unwrap().unwrap().goal, goal("atlas"));
}

#[test]
fn incompatible_graphs_and_cycles_are_transactionally_rejected() {
    let mut train = Train::new("p".into(), 10);
    train
        .submit(request("a", "atlas", "one"), graph(&[("one", &[])]), 0)
        .unwrap();
    let before = serde_json::to_value(&train).unwrap();
    let mut conflicting = graph(&[("one", &[])]);
    conflicting.get_mut(&goal("one")).unwrap().output_path = "/different".into();
    assert!(
        train
            .submit(request("m", "murph", "one"), conflicting, 1)
            .is_err()
    );
    assert_eq!(before, serde_json::to_value(&train).unwrap());
    assert!(
        train
            .submit(
                request("m", "murph", "x"),
                graph(&[("x", &["y"]), ("y", &["x"])]),
                1
            )
            .is_err()
    );
    assert_eq!(before, serde_json::to_value(&train).unwrap());
}

#[test]
fn recovered_store_outputs_do_not_retry_legacy_failed_requests() {
    let mut train = Train::new("p".into(), 10);
    for (attempt, target) in [("a", "atlas"), ("m", "murph")] {
        train
            .submit(
                request(attempt, target, target),
                graph(&[(target, &["shared"]), ("shared", &[])]),
                0,
            )
            .unwrap();
    }
    // Version-2 journals written before request-local failure capture contained
    // the terminal error only in the shared node, with no request error.
    train.nodes.get_mut(&goal("shared")).unwrap().state =
        NodeState::Failed("original cache failure".into());
    let failure = train.outcome("a").unwrap();
    let mut recovered: Train =
        serde_json::from_slice(&serde_json::to_vec(&train).unwrap()).unwrap();
    let valid = BTreeSet::from([goal("shared"), goal("atlas"), goal("murph")]);
    recovered.reconcile(&valid);
    assert_eq!(recovered.outcome("a").unwrap(), failure);
    assert_eq!(recovered.outcome("m").unwrap(), failure);
    assert_eq!(recovered.nodes[&goal("shared")].state, NodeState::Complete);
    assert!(recovered.dispatch(1).unwrap().is_none());

    recovered.retry("m").unwrap();
    assert_eq!(recovered.outcome("m").unwrap(), Outcome::Ready);
    assert!(recovered.authorize_activation("m").is_err());
    recovered.admit("m").unwrap();
    recovered.authorize_activation("m").unwrap();
    let mut restarted: Train =
        serde_json::from_slice(&serde_json::to_vec(&recovered).unwrap()).unwrap();
    restarted.reconcile(&valid);
    assert_eq!(restarted.outcome("a").unwrap(), failure);
    assert_eq!(restarted.outcome("m").unwrap(), Outcome::Ready);
}

#[test]
fn recovery_rechecks_store_evidence_and_ignores_stale_worker_receipts() {
    let mut train = Train::new("p".into(), 10);
    train
        .submit(request("a", "atlas", "one"), graph(&[("one", &[])]), 0)
        .unwrap();
    let old = train.dispatch(0).unwrap().unwrap();
    let encoded = serde_json::to_vec(&train).unwrap();
    let mut restored: Train = serde_json::from_slice(&encoded).unwrap();
    restored.reconcile(&BTreeSet::new());
    let new = restored.dispatch(1).unwrap().unwrap();
    assert_ne!(old.serial, new.serial);
    restored.finish(&old, Ok(()));
    assert_eq!(restored.outcome("a").unwrap(), Outcome::Pending);
    restored.finish(&new, Ok(()));
    assert_eq!(restored.outcome("a").unwrap(), Outcome::Ready);
    restored.reconcile(&BTreeSet::new());
    assert_eq!(restored.outcome("a").unwrap(), Outcome::Pending);
}

#[test]
fn fence_blocks_dispatch_survives_restart_and_waits_for_drain() {
    let mut train = Train::new("p".into(), 10);
    train
        .submit(request("a", "atlas", "one"), graph(&[("one", &[])]), 0)
        .unwrap();
    let work = train.dispatch(0).unwrap().unwrap();
    let fence = train.fence("a", 1, 60).unwrap();
    assert!(!train.drained());
    assert!(train.dispatch(1).unwrap().is_none());
    assert!(train.release_fence(&fence).is_err());
    train.finish(&work, Ok(()));
    let mut restored: Train =
        serde_json::from_value(serde_json::to_value(&train).unwrap()).unwrap();
    assert!(restored.drained());
    assert!(restored.dispatch(1).unwrap().is_none());
    // A token which no longer holds the fence is already released.
    restored.release_fence("wrong-token").unwrap();
    restored.release_fence(&fence).unwrap();
    assert!(restored.fence.is_none());
}

#[test]
fn expired_fence_reopens_dispatch_and_same_attempt_refreshes_its_deadline() {
    let mut train = Train::new("p".into(), 10);
    train
        .submit(request("a", "atlas", "one"), graph(&[("one", &[])]), 0)
        .unwrap();
    train
        .submit(request("b", "atlas", "two"), graph(&[("two", &[])]), 0)
        .unwrap();
    let fence = train.fence("a", 100, 30).unwrap();
    assert!(train.dispatch(110).unwrap().is_none());
    // The owner may refresh while dispatch stays closed.
    assert_eq!(train.fence("a", 120, 30).unwrap(), fence);
    assert_eq!(
        train.fence("b", 120, 30).unwrap_err(),
        "builder fenced by a"
    );
    assert!(!train.expire_fence(149));
    assert!(train.dispatch(149).unwrap().is_none());
    assert!(train.expire_fence(150));
    assert!(train.fence.is_none());
    assert!(train.dispatch(150).unwrap().is_some());
}

#[test]
fn aging_eventually_beats_shared_first_and_newer_activation_supersedes_old() {
    let mut train = Train::new("p".into(), 10);
    train
        .submit(request("old", "atlas", "old"), graph(&[("old", &[])]), 0)
        .unwrap();
    train
        .submit(request("new", "atlas", "new"), graph(&[("new", &[])]), 1)
        .unwrap();
    train
        .submit(request("m", "murph", "new"), graph(&[("new", &[])]), 1)
        .unwrap();
    assert_eq!(train.dispatch(11).unwrap().unwrap().goal, goal("old"));
    assert!(train.authorize_activation("old").is_err());
    let work = train.dispatch(11).unwrap().unwrap();
    train.finish(&work, Ok(()));
    train.authorize_activation("new").unwrap();
}

#[test]
fn exact_outputs_and_distinct_revisions_share_without_merging_attempts() {
    let mut train = Train::new("p".into(), 10);
    let mut outputs = graph(&[("same-drv", &[])]);
    let dev = Goal {
        derivation: "same-drv".into(),
        output: "dev".into(),
    };
    outputs.insert(
        dev.clone(),
        Definition {
            output_path: "/store/dev".into(),
            dependencies: BTreeSet::new(),
            operation: Operation::Restore,
        },
    );
    train
        .submit(request("a", "atlas", "same-drv"), outputs.clone(), 0)
        .unwrap();
    let mut m = request("m", "murph", "same-drv");
    m.roots = BTreeSet::from([dev]);
    train.submit(m, outputs, 0).unwrap();
    assert_eq!(train.requests.len(), 2);
    assert_eq!(train.nodes.len(), 2);
    assert_eq!(train.requests["a"].request.source, "source-a");
    assert_eq!(train.requests["m"].request.source, "source-m");
    assert_eq!(train.dispatch(0).unwrap().unwrap().goal.output, "dev");
}

#[test]
fn duplicate_submission_reattaches_but_cannot_change_frozen_identity() {
    let mut train = Train::new("p".into(), 10);
    let a = request("a", "atlas", "one");
    let g = graph(&[("one", &[])]);
    train.submit(a.clone(), g.clone(), 0).unwrap();
    train.submit(a, g.clone(), 10).unwrap();
    let mut changed = request("a", "atlas", "one");
    changed.source = "different".into();
    assert!(train.submit(changed, g, 11).is_err());
    assert_eq!(train.requests["a"].sequence, 1);
    assert_eq!(train.requests.len(), 1);
    let _: BTreeMap<String, RequestRecord> = train.requests;
}

#[test]
fn cached_parent_prunes_source_builds_and_their_failures() {
    let mut train = Train::new("p".into(), 10);
    let mut definitions = graph(&[("parent", &["compiler"]), ("compiler", &[])]);
    definitions.get_mut(&goal("parent")).unwrap().operation = Operation::Restore;
    train
        .submit(request("a", "atlas", "parent"), definitions, 0)
        .unwrap();
    train.nodes.get_mut(&goal("compiler")).unwrap().state =
        NodeState::Failed("unused compiler".into());
    let restore = train.dispatch(0).unwrap().unwrap();
    assert_eq!(restore.goal, goal("parent"));
    assert_eq!(restore.definition.operation, Operation::Restore);
    train.finish(&restore, Ok(()));
    assert_eq!(train.outcome("a").unwrap(), Outcome::Ready);
    assert!(train.dispatch(1).unwrap().is_none());
}

#[test]
fn pruned_restore_joins_build_only_when_backend_evidence_agrees() {
    let mut train = Train::new("policy".into(), 60);
    let restore = request("restore", "atlas", "output");
    let mut pruned = graph(&[("output", &[])]);
    pruned.get_mut(&goal("output")).unwrap().operation = Operation::Restore;
    train.submit(restore, pruned.clone(), 0).unwrap();

    let mut build = graph(&[("output", &["input"]), ("input", &[])]);
    let sibling = Goal {
        output: "dev".into(),
        ..goal("output")
    };
    let mut sibling_definition = build[&goal("output")].clone();
    sibling_definition.output_path.push_str("-dev");
    build.insert(sibling.clone(), sibling_definition);
    train
        .submit(request("build", "murph", "output"), build.clone(), 0)
        .unwrap();
    assert_eq!(
        train.nodes[&goal("output")].definition.operation,
        Operation::Restore
    );
    train.cancel("restore").unwrap();
    train.cancel("build").unwrap();
    train
        .submit(request("replan", "atlas", "output"), build.clone(), 0)
        .unwrap();
    assert_eq!(
        train.nodes[&goal("output")].definition,
        build[&goal("output")]
    );
    train.retire("restore").unwrap();
    assert!(train.nodes.contains_key(&sibling));
    assert!(
        !train
            .retained_graph("replan")
            .unwrap()
            .contains_key(&sibling)
    );
    assert_eq!(train.dispatch(0).unwrap().unwrap().goal, goal("input"));

    let conflicting = graph(&[("output", &["other"]), ("other", &[])]);
    assert!(
        train
            .submit(request("conflict", "atlas", "output"), conflicting, 0)
            .is_err()
    );
    pruned.get_mut(&goal("output")).unwrap().output_path = "/store/conflict".into();
    assert!(
        train
            .submit(request("path-conflict", "atlas", "output"), pruned, 0)
            .is_err()
    );
}

#[test]
fn cached_outputs_do_not_bypass_live_activation_admission() {
    let mut train = Train::new("p".into(), 10);
    train
        .submit(request("a", "atlas", "atlas"), graph(&[("atlas", &[])]), 0)
        .unwrap();
    train.reconcile(&BTreeSet::from([goal("atlas")]));
    train.hold("a").unwrap();
    assert_eq!(train.outcome("a").unwrap(), Outcome::Ready);
    assert!(
        train
            .authorize_activation("a")
            .unwrap_err()
            .contains("admission")
    );
    train.admit("a").unwrap();
    train.authorize_activation("a").unwrap();
}

#[test]
fn named_outputs_of_one_derivation_never_compile_concurrently() {
    let mut train = Train::new("p".into(), 10);
    let out = goal("multi-output");
    let dev = Goal {
        derivation: out.derivation.clone(),
        output: "dev".into(),
    };
    let definitions = BTreeMap::from([
        (
            out,
            Definition {
                output_path: "/store/out".into(),
                dependencies: BTreeSet::new(),
                operation: Operation::Build,
            },
        ),
        (
            dev.clone(),
            Definition {
                output_path: "/store/dev".into(),
                dependencies: BTreeSet::new(),
                operation: Operation::Build,
            },
        ),
    ]);
    let mut req = request("a", "atlas", "multi-output");
    req.roots.insert(dev);
    train.submit(req, definitions, 0).unwrap();
    let first = train.dispatch(0).unwrap().unwrap();
    assert!(
        train.dispatch(0).unwrap().is_none(),
        "one derivation occupied two workers"
    );
    train.finish(&first, Ok(()));
    assert!(train.dispatch(0).unwrap().is_some());
}

#[test]
fn late_join_on_a_sibling_output_prioritizes_the_shared_builder() {
    for joined_interest in ["admitted", "held", "cancelled"] {
        let mut train = Train::new("p".into(), 10);
        let dev = Goal {
            derivation: "shared".into(),
            output: "dev".into(),
        };
        let mut definitions = graph(&[
            ("atlas", &["busy", "exclusive", "shared"]),
            ("busy", &[]),
            ("exclusive", &[]),
            ("shared", &[]),
        ]);
        definitions.insert(
            dev.clone(),
            Definition {
                output_path: "/store/shared-dev".into(),
                dependencies: BTreeSet::new(),
                operation: Operation::Build,
            },
        );
        train
            .submit(request("a", "atlas", "atlas"), definitions.clone(), 0)
            .unwrap();
        let busy = train.dispatch(0).unwrap().unwrap();
        assert_eq!(busy.goal, goal("busy"));
        definitions.insert(
            goal("murph"),
            Definition {
                output_path: "/store/murph".into(),
                dependencies: BTreeSet::from([dev]),
                operation: Operation::Build,
            },
        );
        train
            .submit(request("m", "murph", "murph"), definitions, 1)
            .unwrap();
        match joined_interest {
            "held" => train.hold("m").unwrap(),
            "cancelled" => train.cancel("m").unwrap(),
            _ => {}
        }
        let chosen = train.dispatch(1).unwrap().unwrap();
        assert_eq!(
            chosen.goal.derivation,
            if joined_interest == "admitted" {
                "shared"
            } else {
                "exclusive"
            }
        );
        assert!(matches!(
            train.nodes[&busy.goal].state,
            NodeState::Running { .. }
        ));
    }
}

#[test]
fn one_request_selecting_two_outputs_has_one_builder_interest() {
    let mut train = Train::new("p".into(), 10);
    let mut definitions = graph(&[("shared", &[]), ("exclusive", &[])]);
    let dev = Goal {
        derivation: "shared".into(),
        output: "dev".into(),
    };
    definitions.insert(
        dev.clone(),
        Definition {
            output_path: "/store/shared-dev".into(),
            dependencies: BTreeSet::new(),
            operation: Operation::Build,
        },
    );
    let mut atlas = request("a", "atlas", "shared");
    atlas.roots.insert(dev);
    train.submit(atlas, definitions.clone(), 0).unwrap();
    train
        .submit(request("m", "murph", "exclusive"), definitions, 0)
        .unwrap();
    assert_eq!(train.dispatch(0).unwrap().unwrap().goal, goal("exclusive"));
}

#[test]
fn unneeded_restore_plan_cannot_replace_another_requests_source_work() {
    let mut train = Train::new("p".into(), 10);
    train
        .submit(
            request("a", "atlas", "atlas"),
            graph(&[("atlas", &["shared"]), ("shared", &[])]),
            0,
        )
        .unwrap();
    // A restored parent still carries canonical derivation dependencies, but
    // its dry-run does not request any work on those dependency outputs.
    let mut cached = graph(&[("murph", &["shared"]), ("shared", &[])]);
    for definition in cached.values_mut() {
        definition.operation = Operation::Restore;
    }
    train
        .submit(request("m", "murph", "murph"), cached, 1)
        .unwrap();
    let restore = train.dispatch(1).unwrap().unwrap();
    assert_eq!(restore.goal, goal("murph"));
    assert_eq!(restore.definition.operation, Operation::Restore);
    train.finish(&restore, Ok(()));
    let build = train.dispatch(1).unwrap().unwrap();
    assert_eq!(build.goal, goal("shared"));
    assert_eq!(build.definition.operation, Operation::Build);
    train.finish(&build, Ok(()));
    let atlas = train.dispatch(1).unwrap().unwrap();
    train.finish(&atlas, Ok(()));
    assert_eq!(train.outcome("a").unwrap(), Outcome::Ready);
    assert_eq!(train.outcome("m").unwrap(), Outcome::Ready);
}

#[test]
fn unselected_sibling_output_can_later_enter_the_source_frontier() {
    let mut train = Train::new("p".into(), 10);
    let dev = Goal {
        derivation: "shared".into(),
        output: "dev".into(),
    };
    let mut cached = graph(&[("shared", &[])]);
    cached.get_mut(&goal("shared")).unwrap().operation = Operation::Restore;
    cached.insert(
        dev.clone(),
        Definition {
            output_path: "/store/shared-dev".into(),
            dependencies: BTreeSet::new(),
            operation: Operation::Restore,
        },
    );
    train
        .submit(request("a", "atlas", "shared"), cached.clone(), 0)
        .unwrap();
    let out = train.dispatch(0).unwrap().unwrap();
    train.finish(&out, Ok(()));
    cached.get_mut(&dev).unwrap().operation = Operation::Build;
    let mut murph = request("m", "murph", "shared");
    murph.roots = BTreeSet::from([dev.clone()]);
    train.submit(murph, cached, 1).unwrap();
    let build = train.dispatch(1).unwrap().unwrap();
    assert_eq!(build.goal, dev);
    assert_eq!(build.definition.operation, Operation::Build);
    train.finish(&build, Ok(()));
    assert_eq!(train.outcome("a").unwrap(), Outcome::Ready);
    assert_eq!(train.outcome("m").unwrap(), Outcome::Ready);
}

#[test]
fn required_restore_goal_never_falls_through_to_source_compilation() {
    for held in [false, true] {
        let mut train = Train::new("p".into(), 10);
        let mut cached = graph(&[("shared", &[])]);
        cached.get_mut(&goal("shared")).unwrap().operation = Operation::Restore;
        train
            .submit(request("a", "atlas", "shared"), cached, 0)
            .unwrap();
        if held {
            train.hold("a").unwrap();
        }
        train
            .submit(
                request("m", "murph", "shared"),
                graph(&[("shared", &[])]),
                1,
            )
            .unwrap();
        let restore = train.dispatch(1).unwrap().unwrap();
        assert_eq!(restore.definition.operation, Operation::Restore);
        train.finish(&restore, Err("substitute disappeared".into()));
        assert!(matches!(train.outcome("a").unwrap(), Outcome::Failed(_)));
        assert!(matches!(train.outcome("m").unwrap(), Outcome::Failed(_)));
    }
}

#[test]
fn auto_healing_cancels_superseded_expires_held_retires_terminal_and_requeues_cancelled() {
    let mut train = Train::new("p".into(), 10);
    train
        .submit(
            request("old", "atlas", "old"),
            graph(&[("old", &["shared"]), ("shared", &[])]),
            100,
        )
        .unwrap();
    train
        .submit(
            request("new", "atlas", "new"),
            graph(&[("new", &["shared"]), ("shared", &[])]),
            105,
        )
        .unwrap();
    assert!(train.is_superseded("old"));
    assert!(!train.is_superseded("new"));

    // Only pending superseded activations are auto-cancelled; newer stays pending.
    let superseded = train.cancel_superseded(105);
    assert_eq!(superseded, vec!["old"]);
    assert_eq!(train.outcome("old").unwrap(), Outcome::Cancelled);
    assert_eq!(train.outcome("new").unwrap(), Outcome::Pending);
    assert!(!train.has_live_interest(&goal("old")));
    assert!(train.has_live_interest(&goal("shared")));

    // Held (unadmitted) request expires cleanly after held_ttl_seconds.
    train
        .register(request("held", "murph", "m"), false)
        .unwrap();
    train.touch_request("held", 100);
    assert_eq!(train.expire_held(199, 100), [] as [String; 0]);
    assert_eq!(train.expire_held(200, 100), vec!["held"]);
    assert_eq!(train.outcome("held").unwrap(), Outcome::Cancelled);

    // Terminal requests past terminal_ttl_seconds become eligible for auto-retirement.
    assert!(train.expired_terminal(250, 100).contains(&"old".to_owned()));
    assert!(
        !train
            .expired_terminal(250, 100)
            .contains(&"held".to_owned())
    );
    assert!(
        train
            .expired_terminal(300, 100)
            .contains(&"held".to_owned())
    );

    // Coordinator cancellation returns a running node to Pending without poisoning.
    let shared = train.dispatch(106).unwrap().unwrap();
    assert_eq!(shared.goal, goal("shared"));
    assert!(train.requeue_cancelled(&shared));
    assert_eq!(train.nodes[&goal("shared")].state, NodeState::Pending);
    assert_eq!(train.outcome("new").unwrap(), Outcome::Pending);

    // Cancelling a drained fence owner releases its fence immediately.
    train.fence("new", 400, 3600).unwrap();
    assert!(train.fence.is_some());
    train.cancel("new").unwrap();
    assert!(train.fence.is_none());
}

#[test]
fn unprepared_request_can_replan_its_own_restore_after_retry_or_restart() {
    let mut train = Train::new("policy".into(), 60);
    let req = request("a", "atlas", "app");
    let restore_plan = Graph::from([(
        goal("app"),
        Definition {
            output_path: "/store/app".into(),
            dependencies: BTreeSet::new(),
            operation: Operation::Restore,
        },
    )]);
    let build_plan = Graph::from([
        (
            goal("app"),
            Definition {
                output_path: "/store/app".into(),
                dependencies: BTreeSet::from([goal("dep")]),
                operation: Operation::Build,
            },
        ),
        (
            goal("dep"),
            Definition {
                output_path: "/store/dep".into(),
                dependencies: BTreeSet::new(),
                operation: Operation::Build,
            },
        ),
    ]);

    // 1. Simulate restart during retention: `a` submitted a Restore plan and is `!prepared`.
    train.submit(req.clone(), restore_plan.clone(), 1).unwrap();
    train.requests.get_mut("a").unwrap().prepared = false;
    // Re-planning `a` itself can upgrade its own pruned Restore to Build.
    train.submit(req.clone(), build_plan.clone(), 2).unwrap();
    assert_eq!(
        train.nodes[&goal("app")].definition.operation,
        Operation::Build
    );
    assert_eq!(
        train.nodes[&goal("app")].definition.dependencies,
        BTreeSet::from([goal("dep")])
    );

    // 2. Simulate failed retention + Retry: stale pre-retry plan clears so both concurrent
    //    requests and `a`'s own re-plan can upgrade Restore -> Build.
    let mut retry_train = Train::new("policy".into(), 60);
    retry_train.submit(req.clone(), restore_plan, 1).unwrap();
    retry_train.requests.get_mut("a").unwrap().prepared = false;
    retry_train
        .preparation_failed("a", "retention failed".into())
        .unwrap();
    retry_train.retry("a").unwrap();
    retry_train.submit(req, build_plan, 2).unwrap();
    assert_eq!(
        retry_train.nodes[&goal("app")].definition.operation,
        Operation::Build
    );
    assert_eq!(
        retry_train.nodes[&goal("app")].definition.dependencies,
        BTreeSet::from([goal("dep")])
    );
}

#[test]
fn prepared_request_keeps_restore_guarantee_on_duplicate_submit_and_captured_failure() {
    // 1. Duplicate submit of an already-prepared request must not downgrade its own Restore to Build.
    let mut train = Train::new("policy".into(), 60);
    let req_a = request("a", "atlas", "app");
    let restore_plan = Graph::from([(
        goal("app"),
        Definition {
            output_path: "/store/app".into(),
            dependencies: BTreeSet::new(),
            operation: Operation::Restore,
        },
    )]);
    let build_plan = Graph::from([
        (
            goal("app"),
            Definition {
                output_path: "/store/app".into(),
                dependencies: BTreeSet::from([goal("dep")]),
                operation: Operation::Build,
            },
        ),
        (
            goal("dep"),
            Definition {
                output_path: "/store/dep".into(),
                dependencies: BTreeSet::new(),
                operation: Operation::Build,
            },
        ),
    ]);
    train.submit(req_a.clone(), restore_plan, 1).unwrap();
    train.submit(req_a, build_plan, 2).unwrap();
    assert_eq!(
        train.nodes[&goal("app")].definition.operation,
        Operation::Restore
    );
    assert!(train.nodes[&goal("app")].definition.dependencies.is_empty());

    // 2. A prepared request with a captured failure (from another request retrying a failed
    //    shared dependency) keeps its pending Restore protected from other submissions so its
    //    own subsequent retry still dispatches Restore, never Build.
    let mut shared_train = Train::new("policy".into(), 60);
    let a = Request {
        attempt: "a".into(),
        target: "atlas".into(),
        source: "git:a".into(),
        roots: BTreeSet::from([goal("shared_fail"), goal("keep_restore")]),
        activates: false,
    };
    let c = request("c", "nomad", "shared_fail");
    let b = request("b", "edge", "keep_restore");
    let a_graph = Graph::from([
        (
            goal("shared_fail"),
            Definition {
                output_path: "/store/shared_fail".into(),
                dependencies: BTreeSet::new(),
                operation: Operation::Build,
            },
        ),
        (
            goal("keep_restore"),
            Definition {
                output_path: "/store/keep_restore".into(),
                dependencies: BTreeSet::new(),
                operation: Operation::Restore,
            },
        ),
    ]);
    let c_graph = Graph::from([(
        goal("shared_fail"),
        Definition {
            output_path: "/store/shared_fail".into(),
            dependencies: BTreeSet::new(),
            operation: Operation::Build,
        },
    )]);
    let b_graph = Graph::from([
        (
            goal("keep_restore"),
            Definition {
                output_path: "/store/keep_restore".into(),
                dependencies: BTreeSet::from([goal("src")]),
                operation: Operation::Build,
            },
        ),
        (
            goal("src"),
            Definition {
                output_path: "/store/src".into(),
                dependencies: BTreeSet::new(),
                operation: Operation::Build,
            },
        ),
    ]);

    shared_train.submit(a, a_graph, 1).unwrap();
    shared_train.submit(c, c_graph, 2).unwrap();
    // Dispatch and fail `shared_fail` while `keep_restore` stays Pending.
    let dispatched = shared_train.dispatch(3).unwrap().expect("dispatched goal");
    assert_eq!(dispatched.goal, goal("shared_fail"));
    shared_train.finish(&dispatched, Err("boom".into()));
    // Retrying `c` captures `a`'s failure into `a.preparation_error`.
    shared_train.retry("c").unwrap();
    assert!(shared_train.requests["a"].prepared);
    assert!(shared_train.requests["a"].preparation_error.is_some());

    // `b` submitting a Build plan for `keep_restore` must not convert `a`'s Restore to Build.
    shared_train.submit(b, b_graph, 5).unwrap();
    assert_eq!(
        shared_train.nodes[&goal("keep_restore")]
            .definition
            .operation,
        Operation::Restore
    );
    assert!(
        shared_train.nodes[&goal("keep_restore")]
            .definition
            .dependencies
            .is_empty()
    );

    // Retrying `a` reuses its prepared graph with `keep_restore` still a Restore.
    shared_train.retry("a").unwrap();
    shared_train.admit("a").unwrap();
    assert_eq!(
        shared_train.nodes[&goal("keep_restore")]
            .definition
            .operation,
        Operation::Restore
    );
}
