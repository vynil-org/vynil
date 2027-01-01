//! `backup_init.rhai` des deux jumeaux : sonde `rustic cat config`, création `rustic init`
//! quand le dépôt ne s'ouvre pas, levée fatale si la création échoue (#206), avec un `host`
//! natif simulé et des hooks de slot qui laissent une trace.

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

/// Les deux commandes figées par le `Must` de `backup_init.sdd`.
fn probe_cmd() -> String {
    format!("{RUSTIC_ENV}rustic cat config")
}
fn init_cmd() -> String {
    format!("{RUSTIC_ENV}rustic init")
}

/// Commandes shell (hooks compris), logs et erreurs, dans l'ordre.
type Recorded = Arc<Mutex<Vec<String>>>;

/// Script sur `hooks` (qui laissent une trace via `shell_run`), `lane` et `lib`, avec un
/// `host` natif : `shell_run` enregistre la commande et rend `probe_rc` à la sonde, `init_rc`
/// à la création, `0` aux hooks ; `log_info` enregistre le message.
fn lane_script(lane: &str, probe_rc: i64, init_rc: i64) -> (Script, Recorded, Recorded, tempfile::TempDir) {
    let base = env!("CARGO_MANIFEST_DIR");
    let hooks = tempfile::tempdir().unwrap();
    for hook in ["backup_init_pre", "backup_init_post"] {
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
        Ok(if cmd.contains("cat config") {
            probe_rc
        } else if cmd.contains("rustic init") {
            init_rc
        } else {
            0
        })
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

/// Exécute `backup_init::run` sur le jumeau `lane` ; rend l'erreur levée (texte si `throw`),
/// la trace complète (commandes shell et hooks, dans l'ordre) et les logs.
fn run_lane(lane: &str, probe_rc: i64, init_rc: i64) -> (Option<String>, Vec<String>, Vec<String>) {
    let (mut rhai, trace, logs, _hooks) = lane_script(lane, probe_rc, init_rc);
    let result = rhai.eval(&format!(
        "import \"backup_init\" as bi; bi::run(#{{ rustic_env: `{RUSTIC_ENV}` }});"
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

// Scenario: dépôt existant (backup_init.sdd)
#[test]
fn depot_existant() {
    for lane in LANES {
        // L'init répondrait 1 : s'il était lancé malgré tout, le test le verrait lever.
        let (err, trace, _logs) = run_lane(lane, 0, 1);
        assert!(err.is_none(), "lane {lane}: unexpected error {err:?}");
        assert!(
            !trace.iter().any(|c| c.contains("rustic init")),
            "lane {lane}: `rustic init` must never run when the probe passes: {trace:?}"
        );
        assert_eq!(
            trace,
            vec![
                "hook backup_init_pre".to_string(),
                probe_cmd(),
                "hook backup_init_post".to_string()
            ],
            "lane {lane}"
        );
    }
}

// Scenario: dépôt absent (backup_init.sdd)
#[test]
fn depot_absent() {
    for lane in LANES {
        let (err, trace, logs) = run_lane(lane, 1, 0);
        assert!(err.is_none(), "lane {lane}: unexpected error {err:?}");
        assert_eq!(
            trace,
            vec![
                "hook backup_init_pre".to_string(),
                probe_cmd(),
                init_cmd(),
                "hook backup_init_post".to_string()
            ],
            "lane {lane}: the repository must be created, then the post hook called"
        );
        assert_eq!(
            logs,
            vec![
                "Checking for backup repository existence".to_string(),
                "Create backup repository".to_string()
            ],
            "lane {lane}: the logs of the Must"
        );
    }
}

// Scenario: mot de passe faux ou S3 injoignable (backup_init.sdd)
#[test]
fn mot_de_passe_faux_ou_s3_injoignable() {
    for lane in LANES {
        let (err, trace, _logs) = run_lane(lane, 1, 1);
        let err = err.unwrap_or_else(|| panic!("lane {lane}: expected the init to throw"));
        assert_eq!(
            thrown(&err),
            "rustic init FAILED returning 1",
            "lane {lane}: unexpected error text: {err}"
        );
        assert!(
            !trace.contains(&"hook backup_init_post".to_string()),
            "lane {lane}: the post hook must not run after a failed init: {trace:?}"
        );
    }
}
