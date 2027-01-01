//! `restore_run.rhai` des deux jumeaux : `rustic restore` du snapshot figé dans le contexte,
//! garde « snapshot vide » avant toute commande (#206), avec un `host` natif simulé et des
//! hooks de slot qui laissent une trace.

use common::rhaihandler::{Module, Script};
use std::sync::{Arc, Mutex};

const LANES: [&str; 2] = ["service", "tenant"];

/// Préfixe rustic réaliste, celui que produit `backup_context::from_args` pour
/// `BASE_REPO_URL="https://s3.exemple:9000/seau/prefixe"` et `SUB_PATH="ns/app"`.
const RUSTIC_ENV: &str = "export RUSTIC_REPOSITORY='rclone:backup:seau/prefixe/ns/app' \
                          RUSTIC_PASSWORD=\"$RESTIC_PASSWORD\" RCLONE_CONFIG=/dev/null \
                          RCLONE_CONFIG_BACKUP_TYPE=s3 RCLONE_CONFIG_BACKUP_PROVIDER=Other \
                          RCLONE_CONFIG_BACKUP_ENV_AUTH=true \
                          RCLONE_CONFIG_BACKUP_ENDPOINT='https://s3.exemple:9000' \
                          RCLONE_CONFIG_BACKUP_REGION=\"$AWS_DEFAULT_REGION\";";

/// La commande figée par le `Must` de `restore_run.sdd`.
fn restore_cmd(snapshot: &str) -> String {
    format!(
        "{RUSTIC_ENV}rustic --no-progress restore \"{snapshot}\" / --numeric-id \
         --verify-existing"
    )
}

/// Commandes shell (hooks compris), logs et erreurs, dans l'ordre.
type Recorded = Arc<Mutex<Vec<String>>>;

/// Script sur `hooks` (qui laissent une trace via `shell_run`), `lane` et `lib`, avec un
/// `host` natif : `shell_run` enregistre la commande et rend `restore_rc` ; les autres logs
/// sont muets.
fn lane_script(lane: &str, restore_rc: i64) -> (Script, Recorded, Recorded, tempfile::TempDir) {
    let base = env!("CARGO_MANIFEST_DIR");
    let hooks = tempfile::tempdir().unwrap();
    for hook in ["restore_run_pre", "restore_run_post"] {
        std::fs::write(
            hooks.path().join(format!("{hook}.rhai")),
            format!("fn run(context) {{ host::shell_run(\"hook {hook}\"); }}"),
        )
        .unwrap();
    }
    let mut rhai = Script::new_mock(
        vec![
            hooks.path().display().to_string(),
            format!("{base}/scripts/{lane}"),
            format!("{base}/scripts/lib"),
        ],
        vec![],
        vec![],
        Arc::default(),
    );
    let trace = Recorded::default();
    let logs = Recorded::default();
    let mut m = Module::new();
    let t = trace.clone();
    m.set_native_fn("shell_run", move |cmd: &str| {
        t.lock().unwrap().push(cmd.to_string());
        Ok(restore_rc)
    });
    let l = logs.clone();
    m.set_native_fn("log_info", move |msg: &str| {
        l.lock().unwrap().push(msg.to_string());
        Ok(())
    });
    m.set_native_fn("log_warn", |_m: &str| Ok(()));
    m.set_native_fn("log_debug", |_m: &str| Ok(()));
    m.set_native_fn("log_error", |_m: &str| Ok(()));
    rhai.engine.register_static_module("host", m.into());
    (rhai, trace, logs, hooks)
}

/// Exécute `restore_run::run` sur le jumeau `lane` avec le snapshot donné ; rend l'erreur
/// levée (texte si `throw`), la trace complète (commandes shell et hooks) et les logs.
fn run_lane(lane: &str, restore_rc: i64, snapshot: &str) -> (Option<String>, Vec<String>, Vec<String>) {
    let (mut rhai, trace, logs, _hooks) = lane_script(lane, restore_rc);
    let result = rhai.eval(&format!(
        "import \"restore_run\" as rr; rr::run(#{{ snapshot: \"{snapshot}\", \
         rustic_env: `{RUSTIC_ENV}` }});"
    ));
    let err = result.err().map(|e| e.to_string());
    (err, trace.lock().unwrap().clone(), logs.lock().unwrap().clone())
}

/// Texte levé, débarrassé de l'enveloppe du moteur : première ligne, préfixe
/// `Runtime error:` et suffixe de position de module retirés.
fn thrown(err: &str) -> &str {
    let first = err.lines().next().unwrap_or(err);
    let (_, rest) = first.split_once("Runtime error: ").unwrap_or((first, first));
    rest.split_once(" @ '").map_or(rest, |(msg, _)| msg)
}

// Scenario: restauration nominale (restore_run.sdd)
#[test]
fn restauration_nominale() {
    for lane in LANES {
        let (err, trace, logs) = run_lane(lane, 0, "abcd1234");
        assert!(err.is_none(), "lane {lane}: unexpected error {err:?}");
        assert_eq!(
            trace,
            vec![
                "hook restore_run_pre".to_string(),
                restore_cmd("abcd1234"),
                "hook restore_run_post".to_string()
            ],
            "lane {lane}"
        );
        assert_eq!(
            logs,
            vec!["Starting rustic restore for abcd1234".to_string()],
            "lane {lane}: the log of the Must"
        );
    }
}

// Scenario: restauration qui échoue (restore_run.sdd)
#[test]
fn restauration_qui_echoue() {
    for lane in LANES {
        let (err, trace, _logs) = run_lane(lane, 2, "abcd1234");
        let err = err.unwrap_or_else(|| panic!("lane {lane}: expected the restore to throw"));
        assert_eq!(
            thrown(&err),
            "rustic restore FAILED returning 2",
            "lane {lane}: unexpected error text: {err}"
        );
        assert!(
            !trace.contains(&"hook restore_run_post".to_string()),
            "lane {lane}: the post hook must not run after a failed restore: {trace:?}"
        );
    }
}

// Scenario: snapshot vide (restore_run.sdd)
#[test]
fn snapshot_vide() {
    for lane in LANES {
        let (err, trace, _logs) = run_lane(lane, 0, "");
        let err = err.unwrap_or_else(|| panic!("lane {lane}: expected the empty snapshot to throw"));
        assert_eq!(
            thrown(&err),
            "rustic restore: empty snapshot",
            "lane {lane}: unexpected error text: {err}"
        );
        assert!(
            trace.is_empty(),
            "lane {lane}: no command, no hook, before the guard: {trace:?}"
        );
    }
}
