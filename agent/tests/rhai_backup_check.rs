use common::rhaihandler::{Module, Script};
use std::sync::{Arc, Mutex};

fn lane_script(lane: &str) -> Script {
    let base = env!("CARGO_MANIFEST_DIR");
    Script::new_mock(
        vec![format!("{base}/scripts/lib"), format!("{base}/scripts/{lane}")],
        vec![],
        vec![],
        Arc::default(),
    )
}

/// Enregistrements capturés par le `host` natif : commandes shell et warns.
type Recorded = Arc<Mutex<Vec<String>>>;

/// `host` natif : `shell_run` enregistre la commande et rend `unlock_rc` pour un `restic unlock`,
/// `check_rc` sinon ; `log_warn` enregistre le message ; les autres logs sont muets.
fn native_host(rhai: &mut Script, unlock_rc: i64, check_rc: i64) -> (Recorded, Recorded) {
    let cmds = Arc::new(Mutex::new(Vec::new()));
    let warns = Arc::new(Mutex::new(Vec::new()));
    let mut m = Module::new();
    let c = cmds.clone();
    m.set_native_fn("shell_run", move |cmd: &str| {
        c.lock().unwrap().push(cmd.to_string());
        Ok(if cmd.contains("restic unlock") {
            unlock_rc
        } else {
            check_rc
        })
    });
    let w = warns.clone();
    m.set_native_fn("log_warn", move |msg: &str| {
        w.lock().unwrap().push(msg.to_string());
        Ok(())
    });
    m.set_native_fn("log_info", |_m: &str| Ok(()));
    m.set_native_fn("log_debug", |_m: &str| Ok(()));
    m.set_native_fn("log_error", |_m: &str| Ok(()));
    rhai.engine.register_static_module("host", m.into());
    (cmds, warns)
}

/// Exécute `backup_check::run` sur le jumeau `lane` avec un `host` natif : rend l'erreur levée
/// (texte si `throw`), les commandes shell enregistrées et les warns enregistrés.
fn run_lane(lane: &str, unlock_rc: i64, check_rc: i64) -> (Option<String>, Vec<String>, Vec<String>) {
    let mut rhai = lane_script(lane);
    let (cmds, warns) = native_host(&mut rhai, unlock_rc, check_rc);
    let result = rhai.eval(
        r#"import "backup_check" as bc; bc::run(#{ s3_url: "s3:https://s3.example/b/p", restic_args: " --insecure-tls" });"#,
    );
    let err = result.err().map(|e| e.to_string());
    (err, cmds.lock().unwrap().clone(), warns.lock().unwrap().clone())
}

// Scenario: stale locks are removed before the check (backup_check.sdd, #336)
#[test]
fn stale_locks_are_removed_before_the_check() {
    for lane in ["service", "tenant"] {
        let (err, cmds, _warns) = run_lane(lane, 0, 0);
        assert!(err.is_none(), "lane {lane}: unexpected error {err:?}");
        assert_eq!(
            cmds.len(),
            2,
            "lane {lane}: expected exactly two commands (unlock then check), got {cmds:?}"
        );
        assert!(
            cmds[0].contains("restic unlock"),
            "lane {lane}: first command must be the unlock, got {cmds:?}"
        );
        assert!(
            cmds[1].contains("restic check"),
            "lane {lane}: second command must be the check, got {cmds:?}"
        );
        for (i, cmd) in cmds.iter().enumerate() {
            assert!(
                cmd.contains("export RESTIC_REPOSITORY=\"s3:https://s3.example/b/p\""),
                "lane {lane}: command {i} lacks the RESTIC_REPOSITORY export: {cmd}"
            );
            assert!(
                cmd.contains("--insecure-tls"),
                "lane {lane}: command {i} lacks restic_args: {cmd}"
            );
            assert!(
                !cmd.contains("--remove-all"),
                "lane {lane}: command {i} must not carry --remove-all: {cmd}"
            );
        }
    }
}

// Scenario: a failed unlock does not prevent the check (backup_check.sdd, #336)
#[test]
fn a_failed_unlock_does_not_prevent_the_check() {
    for lane in ["service", "tenant"] {
        let (err, cmds, warns) = run_lane(lane, 1, 0);
        assert!(
            err.is_none(),
            "lane {lane}: a failed unlock must not raise, got {err:?}"
        );
        assert_eq!(
            cmds.len(),
            2,
            "lane {lane}: the check must still run after the failed unlock, got {cmds:?}"
        );
        assert!(
            cmds[0].contains("restic unlock"),
            "lane {lane}: first command must be the unlock, got {cmds:?}"
        );
        assert!(
            cmds[1].contains("restic check"),
            "lane {lane}: second command must be the check, got {cmds:?}"
        );
        assert!(
            warns.iter().any(|w| w.contains("restic unlock returned 1")),
            "lane {lane}: expected a warn naming the unlock rc, got {warns:?}"
        );
    }
}

// Scenario: a failing check still fails after the unlock (backup_check.sdd, #336)
#[test]
fn a_failing_check_still_fails_after_the_unlock() {
    for lane in ["service", "tenant"] {
        let (err, _cmds, _warns) = run_lane(lane, 0, 11);
        let err = err.unwrap_or_else(|| panic!("lane {lane}: expected the check to throw"));
        assert!(
            err.contains("restic check FAILED returning 11"),
            "lane {lane}: unexpected error text: {err}"
        );
    }
}
