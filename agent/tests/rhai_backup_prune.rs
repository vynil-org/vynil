//! `backup_prune.rhai` des deux jumeaux (`rustic forget --prune`, #206), son appel par les
//! lanes `backup.rhai` et la clé `prune` de `backup_context::from_args` (#349), avec un `host`
//! natif simulé.

use common::rhaihandler::{Module, Script};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

const LANES: [&str; 2] = ["service", "tenant"];

/// Préfixe rustic réaliste, celui que produit `backup_context::from_args` pour
/// `BASE_REPO_URL="https://s3.exemple:9000/seau/prefixe"` et `SUB_PATH=""`.
const RUSTIC_ENV: &str = "export RUSTIC_REPOSITORY='rclone:backup:seau/prefixe' \
                          RUSTIC_PASSWORD=\"$RESTIC_PASSWORD\" RCLONE_CONFIG=/dev/null \
                          RCLONE_CONFIG_BACKUP_TYPE=s3 RCLONE_CONFIG_BACKUP_PROVIDER=Other \
                          RCLONE_CONFIG_BACKUP_ENV_AUTH=true \
                          RCLONE_CONFIG_BACKUP_ENDPOINT='https://s3.exemple:9000' \
                          RCLONE_CONFIG_BACKUP_REGION=\"$AWS_DEFAULT_REGION\";";

/// La commande figée par le `Must` de `backup_prune.sdd` : `rustic forget` avec les quatre
/// `max_*` puis `--prune`, jamais `--instant-delete`.
fn forget_cmd() -> String {
    format!(
        "{RUSTIC_ENV}rustic --no-progress forget --keep-daily \"1\" --keep-weekly \"2\" \
         --keep-monthly \"3\" --keep-yearly \"4\" --prune"
    )
}

/// Commandes shell, warns et passages par les hooks, dans l'ordre.
type Recorded = Arc<Mutex<Vec<String>>>;

/// Script sur `lib` et `lane`, avec des hooks de prune qui laissent une trace, et un `host` natif :
/// `shell_run` rend `prune_rc` pour `rustic forget` et `0` sinon ; `get_env` lit `envs`.
fn lane_script(
    lane: &str,
    prune_rc: i64,
    envs: &[(&str, &str)],
) -> (Script, Recorded, Recorded, tempfile::TempDir) {
    let base = env!("CARGO_MANIFEST_DIR");
    let hooks = tempfile::tempdir().unwrap();
    for hook in ["backup_prune_pre", "backup_prune_post", "backup_post"] {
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
    let warns = Recorded::default();
    let envs: HashMap<String, String> = envs
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    let mut m = Module::new();
    let t = trace.clone();
    m.set_native_fn("shell_run", move |cmd: &str| {
        t.lock().unwrap().push(cmd.to_string());
        Ok(if cmd.contains("rustic --no-progress forget") {
            prune_rc
        } else {
            0
        })
    });
    let w = warns.clone();
    m.set_native_fn("log_warn", move |msg: &str| {
        w.lock().unwrap().push(msg.to_string());
        Ok(())
    });
    m.set_native_fn("get_env", move |name: &str| {
        Ok(envs.get(name).cloned().unwrap_or_default())
    });
    m.set_native_fn("is_file", |_p: &str| Ok(false));
    m.set_native_fn("log_info", |_m: &str| Ok(()));
    m.set_native_fn("log_debug", |_m: &str| Ok(()));
    m.set_native_fn("log_error", |_m: &str| Ok(()));
    rhai.engine.register_static_module("host", m.into());
    (rhai, trace, warns, hooks)
}

/// Appelle directement `backup_prune::run` et rend `(résultat, trace, warns)`.
fn prune(lane: &str, enabled: bool, rc: i64) -> (Result<(), String>, Vec<String>, Vec<String>) {
    let (mut rhai, trace, warns, _hooks) = lane_script(lane, rc, &[]);
    let result = rhai
        .eval(&format!(
            r#"import "backup_prune" as bp;
            bp::run(#{{ prune: {enabled}, rustic_env: `{RUSTIC_ENV}`,
                max_dayly: "1", max_weekly: "2", max_monthly: "3", max_yearly: "4" }});"#
        ))
        .map(|_| ())
        .map_err(|e| e.to_string());
    let trace = trace.lock().unwrap().clone();
    let warns = warns.lock().unwrap().clone();
    (result, trace, warns)
}

// Scenario: rétention appliquée (backup_prune.sdd)
#[test]
fn retention_appliquee() {
    for lane in LANES {
        let (result, trace, warns) = prune(lane, true, 0);
        result.unwrap();
        assert_eq!(
            trace,
            vec![
                "hook backup_prune_pre".to_string(),
                forget_cmd(),
                "hook backup_prune_post".to_string()
            ],
            "lane {lane}"
        );
        assert!(
            !trace[1].contains("--instant-delete"),
            "lane {lane}: the forget must not carry --instant-delete: {}",
            trace[1]
        );
        assert!(warns.is_empty(), "lane {lane}: {warns:?}");
    }
}

// Scenario: échec du prune non bloquant (backup_prune.sdd)
#[test]
fn echec_du_prune_non_bloquant() {
    for lane in LANES {
        let (result, trace, warns) = prune(lane, true, 1);
        result.unwrap();
        assert_eq!(
            trace,
            vec!["hook backup_prune_pre".to_string(), forget_cmd()],
            "lane {lane}"
        );
        assert_eq!(warns, ["rustic prune FAILED returning 1"], "lane {lane}");
    }
}

// Scenario: prune désactivé (backup_prune.sdd)
#[test]
fn prune_desactive() {
    for lane in LANES {
        let (result, trace, _warns) = prune(lane, false, 0);
        result.unwrap();
        assert!(trace.is_empty(), "lane {lane}: {trace:?}");
    }
}

// Scenario: prune activé sauf refus explicite (backup_context.sdd)
#[test]
fn prune_active_sauf_refus_explicite() {
    for (envs, expected) in [
        (&[][..], true),
        (&[("RESTIC_PRUNE", "false")][..], false),
        (&[("RESTIC_PRUNE", "true")][..], true),
    ] {
        let (mut rhai, _trace, _warns, _hooks) = lane_script("service", 0, envs);
        let prune = rhai
            .eval(r#"import "backup_context" as ctx; ctx::from_args(#{}).prune"#)
            .unwrap();
        assert_eq!(prune.as_bool(), Ok(expected), "envs: {envs:?}");
    }
}

// Scenario: le prune suit le check (service/backup.sdd, tenant/backup.sdd)
#[test]
fn le_prune_suit_le_check() {
    for lane in LANES {
        let (mut rhai, trace, _warns, _hooks) = lane_script(lane, 0, &[]);
        let _ = rhai
            .eval(r#"import "backup" as b; b::run(#{ package_dir: "/nonexistent" });"#)
            .unwrap();
        let trace = trace.lock().unwrap().clone();
        let position = |needle: &str| {
            trace
                .iter()
                .position(|c| c.contains(needle))
                .unwrap_or_else(|| panic!("lane {lane}: `{needle}` absent de {trace:?}"))
        };
        assert!(
            position("rustic --no-progress check") < position("rustic --no-progress forget"),
            "{trace:?}"
        );
        assert!(
            position("rustic --no-progress forget") < position("hook backup_post"),
            "{trace:?}"
        );
    }
}
