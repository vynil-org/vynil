//! `backup_check.rhai` des deux jumeaux : `rustic check` après le snapshot (#206), sans
//! verrou posé ni levé, avec un `host` natif simulé et des hooks de slot qui laissent une trace.

use common::rhaihandler::{Module, Script};
use std::sync::{Arc, Mutex};

const LANES: [&str; 2] = ["service", "tenant"];

/// Préfixe rustic réaliste, celui que produit `backup_context::from_args` pour
/// `BASE_REPO_URL="https://s3.exemple:9000/seau/prefixe"` et `SUB_PATH=""`.
const RUSTIC_ENV: &str = "export RUSTIC_REPOSITORY='rclone:backup:seau/prefixe' \
                          RUSTIC_PASSWORD=\"$RESTIC_PASSWORD\" RCLONE_CONFIG=/dev/null \
                          RCLONE_CONFIG_BACKUP_TYPE=s3 RCLONE_CONFIG_BACKUP_PROVIDER=Other \
                          RCLONE_CONFIG_BACKUP_ENV_AUTH=true \
                          RCLONE_CONFIG_BACKUP_ENDPOINT='https://s3.exemple:9000' \
                          RCLONE_CONFIG_BACKUP_REGION=\"$AWS_DEFAULT_REGION\";";

/// La commande figée par le `Must` de `backup_check.sdd`.
fn check_cmd() -> String {
    format!("{RUSTIC_ENV}rustic --no-progress check")
}

/// Commandes shell et passages par les hooks, dans l'ordre.
type Recorded = Arc<Mutex<Vec<String>>>;

/// Script sur `hooks` (qui laissent une trace), `lane` et `lib`, avec un `host` natif :
/// `shell_run` enregistre la commande et rend `check_rc` ; `log_info` enregistre le message.
fn lane_script(lane: &str, check_rc: i64) -> (Script, Recorded, Recorded, tempfile::TempDir) {
    let base = env!("CARGO_MANIFEST_DIR");
    let hooks = tempfile::tempdir().unwrap();
    for hook in ["backup_check_pre", "backup_check_post"] {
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
        Ok(check_rc)
    });
    let l = logs.clone();
    m.set_native_fn("log_info", move |msg: &str| {
        l.lock().unwrap().push(msg.to_string());
        Ok(())
    });
    m.set_native_fn("log_debug", |_m: &str| Ok(()));
    m.set_native_fn("log_error", |_m: &str| Ok(()));
    m.set_native_fn("log_warn", |_m: &str| Ok(()));
    rhai.engine.register_static_module("host", m.into());
    (rhai, trace, logs, hooks)
}

/// Exécute `backup_check::run` sur le jumeau `lane` ; rend l'erreur levée (texte si `throw`),
/// la trace complète (commandes et hooks) et les logs.
fn run_lane(lane: &str, check_rc: i64) -> (Option<String>, Vec<String>, Vec<String>) {
    let (mut rhai, trace, logs, _hooks) = lane_script(lane, check_rc);
    let result = rhai.eval(&format!(
        "import \"backup_check\" as bc; bc::run(#{{ rustic_env: `{RUSTIC_ENV}` }});"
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

// Scenario: dépôt sain (backup_check.sdd)
#[test]
fn depot_sain() {
    for lane in LANES {
        let (err, trace, logs) = run_lane(lane, 0);
        assert!(err.is_none(), "lane {lane}: unexpected error {err:?}");
        assert_eq!(
            trace,
            vec![
                "hook backup_check_pre".to_string(),
                check_cmd(),
                "hook backup_check_post".to_string()
            ],
            "lane {lane}: exactly one command, the one of the Must, between the two hooks"
        );
        assert_eq!(
            logs,
            vec!["Checking rustic repository".to_string()],
            "lane {lane}: the log of the Must"
        );
    }
}

// Scenario: dépôt abîmé (backup_check.sdd)
#[test]
fn depot_abime() {
    for lane in LANES {
        let (err, trace, _logs) = run_lane(lane, 1);
        let err = err.unwrap_or_else(|| panic!("lane {lane}: expected the check to throw"));
        assert_eq!(
            thrown(&err),
            "rustic check FAILED returning 1",
            "lane {lane}: unexpected error text: {err}"
        );
        assert_eq!(
            trace,
            vec!["hook backup_check_pre".to_string(), check_cmd(),],
            "lane {lane}: the post hook must not run after a failed check"
        );
    }
}
