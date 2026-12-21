use super::*;
use anyhow::bail;
use std::{cell::RefCell, rc::Rc};

#[test]
fn trusted_snapshot_sees_applied_route_and_model_once() {
    let environment = RefCell::new(("original-route", "original-model"));
    let events = RefCell::new(Vec::new());
    let (trust, snapshot) = resolve_after_trust(
        true,
        || {
            events.borrow_mut().push("trust");
            Ok(true)
        },
        |accepted| {
            events.borrow_mut().push("gate");
            *accepted
        },
        || {
            events.borrow_mut().push("apply");
            *environment.borrow_mut() = ("project-route", "project-model");
        },
        || {
            events.borrow_mut().push("resolve");
            Ok(*environment.borrow())
        },
    )
    .unwrap();
    assert_eq!(trust, Some(true));
    assert_eq!(snapshot, ("project-route", "project-model"));
    assert_eq!(*events.borrow(), ["trust", "gate", "apply", "resolve"]);
}

#[test]
fn no_apply_outcome_keeps_the_existing_environment() {
    let events = RefCell::new(Vec::new());
    let (trust, snapshot) = resolve_after_trust(
        true,
        || Ok("demo-or-unapproved"),
        |_| false,
        || panic!("unapproved environment must not be applied"),
        || {
            events.borrow_mut().push("resolve");
            Ok("existing-route")
        },
    )
    .unwrap();
    assert_eq!(trust, Some("demo-or-unapproved"));
    assert_eq!(snapshot, "existing-route");
    assert_eq!(*events.borrow(), ["resolve"]);
}

#[test]
fn headless_does_not_repeat_trust_or_environment_application() {
    let (trust, snapshot) = resolve_after_trust(
        false,
        || -> Result<()> { panic!("no interactive trust") },
        |_| panic!("no interactive gate"),
        || panic!("stage 2a already applied the environment"),
        || Ok("headless-route"),
    )
    .unwrap();
    assert_eq!(trust, None);
    assert_eq!(snapshot, "headless-route");
}

#[test]
fn trust_failure_stops_before_apply_or_resolve() {
    let error = resolve_after_trust(
        true,
        || -> Result<()> { bail!("trust cancelled") },
        |_| panic!("no gate after failure"),
        || panic!("no apply after failure"),
        || -> Result<()> { panic!("no snapshot after failure") },
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "trust cancelled");
}

#[test]
fn snapshot_failure_is_returned_after_apply_without_retrying() {
    let events = RefCell::new(Vec::new());
    let error = resolve_after_trust(
        true,
        || Ok(()),
        |_| true,
        || events.borrow_mut().push("apply"),
        || -> Result<()> {
            events.borrow_mut().push("resolve");
            bail!("invalid route")
        },
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "invalid route");
    assert_eq!(*events.borrow(), ["apply", "resolve"]);
}

#[test]
fn move_only_outcome_and_snapshot_are_returned_without_cloning() {
    let token = Rc::new(());
    let snapshot = Rc::new(());
    let (outcome, resolved) = resolve_after_trust(
        true,
        || Ok(token.clone()),
        |_| true,
        || {},
        || Ok(snapshot.clone()),
    )
    .unwrap();
    assert!(Rc::ptr_eq(&outcome.unwrap(), &token));
    assert!(Rc::ptr_eq(&resolved, &snapshot));
    assert_eq!(Rc::strong_count(&snapshot), 2);
}
