//! Tests du module Rhai `agent/scripts/lib/crd_ready.rhai` (scénarios de
//! `agent/scripts/lib/crd_ready.sdd`, issue #329).
//!
//! Le module `k8s` est remplacé par un faux : pour `established`, un faux Rhai
//! dont `wait_condition` lève un texte prouvant l'appel ; pour `served`, un faux
//! natif qui compte les rafraîchissements et ne rend `exist()` vrai qu'après
//! `ready_after` rafraîchissements.

use common::rhaihandler::{Module, Scope, Script};
use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};

fn lib_script() -> Script {
    let base = env!("CARGO_MANIFEST_DIR");
    Script::new_mock(
        vec![format!("{base}/scripts/lib")],
        vec![],
        vec![],
        Arc::default(),
    )
}

// Faux `k8s` en Rhai pour established : wait_condition lève un texte qui prouve l'appel.
/// Texte du faux module `k8s` : `wait_condition` lève un texte nommant CRD, condition et budget.
const K8S_WAIT_THROWS: &str = r"fn resource(kind) { #{ get_obj: |n| #{ name: n, wait_condition: |c, t| { throw `waited ${this.name} ${c} ${t}` } } } }";

fn rhai_module(rhai: &mut Script, name: &str, code: &str) {
    let ast = rhai.engine.compile(code).unwrap();
    let module = Module::eval_ast_as_new(Scope::new(), &ast, &rhai.engine).unwrap();
    rhai.engine.register_static_module(name, module.into());
}

// Faux `k8s` natif pour served : compte les rafraîchissements ; `exist` vrai pour (group, plural)
// connu une fois `ready_after` rafraîchissements faits.
#[derive(Clone)]
struct FakeApi(bool);

fn native_k8s(
    rhai: &mut Script,
    known: &'static [(&'static str, &'static str)],
    ready_after: i64,
) -> Arc<AtomicI64> {
    let refreshes = Arc::new(AtomicI64::new(0));
    let mut m = Module::new();
    let r1 = Arc::clone(&refreshes);
    m.set_native_fn("update_crd_cache", move || {
        r1.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    let r2 = Arc::clone(&refreshes);
    m.set_native_fn("resource", move |g: &str, p: &str, _ns: &str| {
        Ok(FakeApi(
            known.iter().any(|(kg, kp)| *kg == g && *kp == p) && r2.load(Ordering::SeqCst) >= ready_after,
        ))
    });
    rhai.engine.register_type_with_name::<FakeApi>("FakeApi");
    rhai.engine.register_fn("exist", |a: &mut FakeApi| a.0);
    rhai.engine.register_static_module("k8s", m.into());
    refreshes
}

fn established_script() -> Script {
    let mut rhai = lib_script();
    rhai_module(&mut rhai, "k8s", K8S_WAIT_THROWS);
    rhai
}

/// Scenario: each applied CRD is awaited established
///
/// Test @each-applied-crd-is-awaited-established
#[test]
fn each_applied_crd_is_awaited_established() {
    let mut rhai = established_script();
    let err = rhai
        .eval(r#"import "crd_ready" as crd_ready; crd_ready::established(["foos.example.com"], 60)"#)
        .unwrap_err()
        .to_string();
    assert!(err.contains("foos.example.com"), "error must name the CRD: {err}");
    assert!(
        err.contains("Established"),
        "error must name the condition: {err}"
    );
    assert!(err.contains("60"), "error must name the budget: {err}");
}

/// Scenario: no applied CRD waits for nothing
///
/// Test @no-applied-crd-waits-for-nothing
#[test]
fn no_applied_crd_waits_for_nothing() {
    let mut rhai = established_script();
    let out = rhai
        .eval(
            r#"import "crd_ready" as crd_ready;
               crd_ready::established([], 60);
               crd_ready::established((), 60)"#,
        )
        .unwrap();
    assert!(out.is_unit());
}

/// Scenario: discovery is refreshed until the kind is served
///
/// Test @discovery-is-refreshed-until-the-kind-is-served
#[test]
fn discovery_is_refreshed_until_the_kind_is_served() {
    let mut rhai = lib_script();
    let refreshes = native_k8s(&mut rhai, &[("example.com", "foos")], 2);
    let out = rhai
        .eval(r#"import "crd_ready" as crd_ready; crd_ready::served(["foos.example.com"], 5, 0)"#)
        .unwrap();
    assert_eq!(out.as_int().unwrap(), 2);
    assert_eq!(refreshes.load(Ordering::SeqCst), 2);
}

/// Scenario: a kind never served fails the install
///
/// Test @a-kind-never-served-fails-the-install
#[test]
fn a_kind_never_served_fails_the_install() {
    let mut rhai = lib_script();
    let refreshes = native_k8s(&mut rhai, &[("example.com", "foos")], 0);
    let e = rhai
        .eval(r#"import "crd_ready" as crd_ready; crd_ready::served(["foos.example.com", "bars.other.io"], 3, 0)"#)
        .unwrap_err();
    let err = e.to_string();
    let thrown = err
        .split_once("Runtime error: ")
        .map_or(err.as_str(), |(_, rest)| rest);
    assert!(
        thrown.starts_with("CRD kinds not served by discovery after "),
        "thrown text must start with the stable prefix: {thrown}"
    );
    assert!(
        thrown.contains("bars.other.io"),
        "error must name the missing CRD: {err}"
    );
    assert!(
        !thrown.contains("foos.example.com"),
        "thrown text must not name the served CRD: {thrown}"
    );
    assert_eq!(refreshes.load(Ordering::SeqCst), 3);
}

/// Scenario: the group is part of the match
///
/// Test @the-group-is-part-of-the-match
#[test]
fn the_group_is_part_of_the_match() {
    let mut rhai = lib_script();
    let _refreshes = native_k8s(&mut rhai, &[("example.com", "foos")], 0);
    let err = rhai
        .eval(r#"import "crd_ready" as crd_ready; crd_ready::served(["foos.other.io"], 2, 0)"#)
        .unwrap_err()
        .to_string();
    let thrown = err
        .split_once("Runtime error: ")
        .map_or(err.as_str(), |(_, rest)| rest);
    assert!(
        thrown.starts_with("CRD kinds not served by discovery after "),
        "thrown text must start with the stable prefix: {thrown}"
    );
}

/// Scenario: no applied CRD refreshes once
///
/// Test @no-applied-crd-refreshes-once
#[test]
fn no_applied_crd_refreshes_once() {
    let mut rhai = lib_script();
    let refreshes = native_k8s(&mut rhai, &[], 0);
    let out = rhai
        .eval(r#"import "crd_ready" as crd_ready; crd_ready::served([], 5, 0)"#)
        .unwrap();
    assert_eq!(out.as_int().unwrap(), 1);
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
}
