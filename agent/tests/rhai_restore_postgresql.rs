// Tests of the `restore_postgresql` leg — agent/scripts/service/restore_postgresql.sdd
// (issue #369). Scenarios « erreurs SQL signalées » and « restauration sans erreur »,
// plus the frozen psql command (Must), run on BOTH lanes: the service resolver
// (`scripts/lib` + `scripts/service`) and the tenant resolver (`scripts/lib` +
// `scripts/tenant`). The two `.rhai` files are byte-identical twins (spec References),
// so every check is run once per lane against its own resolver.
//
// The `host` module is mocked natively (same pattern as rhai_restore_mongodb.rs):
// `get_env` answers from a fixture map and records every query, `shell_run` records
// every command and returns 1 only for the command containing `fail_on` (0 otherwise),
// `is_file` always answers false (no `_cleaned` dump in the fixtures), `file_read`
// answers from a path→content fixture map (unknown path → `""`, never reaching the
// real shell), `log_info` and `log_warn` record. The BARE `log_debug` — the one the
// core `import_run` shims log their skip markers through, not `host::log_debug` — is
// replaced with the same signature so the hook-slot activity is observable too.
use common::rhaihandler::{ImmutableString, Module, Script};
use rhai::{Dynamic, EvalAltResult};
use std::sync::{Arc, Mutex};

/// Enregistrements capturés par le `host` natif de la jambe.
type Recorded = Arc<Mutex<Vec<String>>>;

/// Ce que la jambe a produit face au mock : l'erreur éventuelle (brute du moteur),
/// les commandes `shell_run`, les `log_info`, les `log_warn`, les `log_debug` (les
/// skip-markers des hooks `import_run`), les noms interrogés via `get_env` et les
/// commandes passées à `shell_output`.
#[derive(Debug)]
struct Leg {
    err: Option<Box<EvalAltResult>>,
    cmds: Vec<String>,
    infos: Vec<String>,
    warns: Vec<String>,
    debugs: Vec<String>,
    gets: Vec<String>,
    reads: Vec<String>,
}

/// Exécute la jambe `restore_postgresql` sur la lane `lane` (`service` ou `tenant`)
/// avec le `host` mocké : `get_env` répond depuis `envs` (nom inconnu → `""`, comme
/// le vrai), `shell_run` rend 1 seulement aux commandes contenant `fail_on`,
/// `shell_output` compte dans `logs` (chemin inconnu → `0`).
fn run_leg(
    lane: &str,
    envs: &[(&str, &str)],
    pg_list: &[&str],
    logs: &[(&str, &str)],
    fail_on: Option<&str>,
) -> Leg {
    let base = env!("CARGO_MANIFEST_DIR");
    let mut rhai = Script::new_mock(
        vec![format!("{base}/scripts/lib"), format!("{base}/scripts/{lane}")],
        vec![],
        vec![],
        Arc::default(),
    );

    let cmds: Recorded = Arc::new(Mutex::new(Vec::new()));
    let infos: Recorded = Arc::new(Mutex::new(Vec::new()));
    let warns: Recorded = Arc::new(Mutex::new(Vec::new()));
    let debugs: Recorded = Arc::new(Mutex::new(Vec::new()));
    let gets: Recorded = Arc::new(Mutex::new(Vec::new()));
    let reads: Recorded = Arc::new(Mutex::new(Vec::new()));
    let env_map: std::collections::HashMap<String, String> = envs
        .iter()
        .map(|&(key, value)| (key.to_string(), value.to_string()))
        .collect();
    let log_map: std::collections::HashMap<String, String> = logs
        .iter()
        .map(|&(path, content)| (path.to_string(), content.to_string()))
        .collect();

    let mut host = Module::new();

    let gets_cloned = gets.clone();
    host.set_native_fn("get_env", move |name: &str| {
        gets_cloned.lock().unwrap().push(name.to_string());
        Ok(env_map.get(name).cloned().unwrap_or_default())
    });

    let cmds_cloned = cmds.clone();
    let fail_needle = fail_on.map(str::to_string);
    host.set_native_fn("shell_run", move |cmd: &str| {
        cmds_cloned.lock().unwrap().push(cmd.to_string());
        let rc: i64 = match &fail_needle {
            Some(needle) if cmd.contains(needle.as_str()) => 1,
            _ => 0,
        };
        Ok(rc)
    });

    let reads_cloned = reads.clone();
    host.set_native_fn("shell_output", move |cmd: &str| {
        reads_cloned.lock().unwrap().push(cmd.to_string());
        let count = log_map
            .iter()
            .find(|(path, _)| cmd.contains(path.as_str()))
            .map_or(0, |(_, content)| {
                content.lines().filter(|l| l.contains("ERROR:")).count()
            });
        Ok(format!("{count}\n"))
    });

    let infos_cloned = infos.clone();
    host.set_native_fn("log_info", move |msg: &str| {
        infos_cloned.lock().unwrap().push(msg.to_string());
        Ok(())
    });

    let warns_cloned = warns.clone();
    host.set_native_fn("log_warn", move |msg: &str| {
        warns_cloned.lock().unwrap().push(msg.to_string());
        Ok(())
    });

    let debugs_host = debugs.clone();
    host.set_native_fn("log_debug", move |msg: &str| {
        debugs_host.lock().unwrap().push(msg.to_string());
        Ok(())
    });
    host.set_native_fn("is_file", |_path: &str| Ok(false));
    host.set_native_fn("log_error", |_msg: &str| Ok(()));
    rhai.engine.register_static_module("host", host.into());

    // Les skip-markers des hooks `import_run` passent par le `log_debug` NU du
    // core, pas par `host::log_debug` : on remplace la fonction enregistrée
    // (même nom, même signature → même hash) pour les capturer aussi.
    let debugs_bare = debugs.clone();
    rhai.engine.register_fn("log_debug", move |msg: ImmutableString| {
        debugs_bare.lock().unwrap().push(msg.to_string());
    });

    let list = pg_list
        .iter()
        .map(|s| format!("\"{s}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let code = format!(r#"import "restore_postgresql" as rp; rp::run(#{{ pg_list: [{list}] }});"#);
    // Évaluation par le moteur brut plutôt que par le wrapper `Script::eval`, qui
    // encapsule l'erreur dans `common::Error::Core(vynil_core::Error)` — un type
    // non nommable ici (même motif que rhai_restore_mongodb.rs). Le scope `ctx` du
    // script est vide (une seule évaluation, aucun état porté), le résultat est
    // identique.
    let result = rhai.engine.eval::<Dynamic>(&code);

    Leg {
        err: result.err(),
        cmds: cmds.lock().unwrap().clone(),
        infos: infos.lock().unwrap().clone(),
        warns: warns.lock().unwrap().clone(),
        debugs: debugs.lock().unwrap().clone(),
        gets: gets.lock().unwrap().clone(),
        reads: reads.lock().unwrap().clone(),
    }
}

// Commande verbatim attendue par la spec (Must) pour la cible `app` : les `${...}`
// restent déployés par le `sh` du Pod, seule la cible est interpolée par Rhai. Le
// stderr de psql est relayé au fil de l'eau et copié dans `/tmp/psql_<pg>.log`, le rc
// restant celui de psql (#369).
const CMD_NAMED_DB: &str = r#"export PGPASSWORD="${app_password}";{ { psql -h "${app_host}" -U "${app_username}" -d "${app_dbname}" < /backup/postgresql_app.sql 2>&1 1>&3; echo $? > /tmp/psql_app.rc; } | tee /tmp/psql_app.log >&2; } 3>&1; exit "$(cat /tmp/psql_app.rc)""#;
const CMD_WILDCARD: &str = r#"export PGPASSWORD="${app_password}";{ { psql -h "${app_host}" -U "${app_username}" < /backup/postgresql_app.sql 2>&1 1>&3; echo $? > /tmp/psql_app.rc; } | tee /tmp/psql_app.log >&2; } 3>&1; exit "$(cat /tmp/psql_app.rc)""#;

fn count_cmd(pg: &str) -> String {
    format!("grep -a -c 'ERROR:' /tmp/psql_{pg}.log || true")
}

// Scenario: log non UTF-8 — la vraie commande de comptage sur des octets latin-1.
#[test]
fn a_non_utf8_log_is_still_counted() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("psql.log");
    std::fs::write(
        &log,
        b"ERROR:  duplicate key\nDETAIL:  Key (k)=(caf\xe9) already exists.\nERROR:  caf\xe9\n",
    )
    .unwrap();
    let cmd = count_cmd("app").replace("/tmp/psql_app.log", &log.display().to_string());
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .output()
        .unwrap();
    assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    assert_eq!(out.stdout, b"2\n");
}

const PRE_MARKER: &str = "No restore_postgresql_pre module, skipping.";
const POST_MARKER: &str = "No restore_postgresql_post module, skipping.";

// Vérification de la commande shell (Must) : export PGPASSWORD, `-d` seulement hors
// wildcard, redirection du dump puis capture stderr dans le log psql, chaîne rc.
fn command_is_the_frozen_verbatim(lane: &str) {
    let leg = run_leg(lane, &[("app_dbname", "appdb")], &["app"], &[], None);
    assert!(leg.err.is_none(), "unexpected error: {:?}", leg.err);
    assert_eq!(leg.cmds, [CMD_NAMED_DB]);
    assert!(
        leg.gets.iter().any(|name| name == "app_dbname"),
        "the dbname gate must read app_dbname, got {:?}",
        leg.gets
    );

    let leg = run_leg(lane, &[("app_dbname", "*")], &["app"], &[], None);
    assert!(leg.err.is_none(), "unexpected error: {:?}", leg.err);
    assert_eq!(leg.cmds, [CMD_WILDCARD]);
}

// Scenario: erreurs SQL signalées — psql rend 0 malgré des instructions en échec :
// un warning verbatim par cible touchée, la boucle continue sur les cibles suivantes.
fn sql_errors_are_warned_and_the_loop_continues(lane: &str) {
    let leg = run_leg(
        lane,
        &[("app_dbname", "appdb"), ("other_dbname", "otherdb")],
        &["app", "other"],
        &[
            (
                "/tmp/psql_app.log",
                "ERROR:  role \"admin\" already exists\nERROR:  extension \"plperl\" must be installed\n",
            ),
            ("/tmp/psql_other.log", "SET\n"),
        ],
        None,
    );
    assert!(leg.err.is_none(), "unexpected error: {:?}", leg.err);
    assert_eq!(
        leg.warns,
        ["psql restore of app reported 2 SQL error(s), the restore may be partial"],
        "one verbatim warning for the target carrying the SQL errors"
    );
    assert_eq!(
        leg.cmds.len(),
        2,
        "the following targets must be played, got {:?}",
        leg.cmds
    );
    assert!(
        leg.cmds[1].contains("/tmp/psql_other.log"),
        "the second target must carry its own psql log: {}",
        leg.cmds[1]
    );
    assert_eq!(
        leg.reads,
        [count_cmd("app"), count_cmd("other")],
        "each target counts its own psql log in the shell"
    );
    assert_eq!(leg.infos, [
        "Starting postgreSQL restore for app",
        "Starting postgreSQL restore for other"
    ]);
}

// Scenario: restauration sans erreur — log psql sans ligne `ERROR:` : aucun warning.
fn clean_restore_emits_no_warning(lane: &str) {
    let leg = run_leg(
        lane,
        &[("app_dbname", "appdb")],
        &["app"],
        &[("/tmp/psql_app.log", "SET\n")],
        None,
    );
    assert!(leg.err.is_none(), "unexpected error: {:?}", leg.err);
    assert!(
        leg.warns.is_empty(),
        "a clean psql log must not warn, got {:?}",
        leg.warns
    );
    assert_eq!(leg.reads, [count_cmd("app")]);
    // Le hook post s'exécute : son slot `import_run` est atteint (skip-marker).
    assert!(
        leg.debugs.iter().any(|m| m == PRE_MARKER) && leg.debugs.iter().any(|m| m == POST_MARKER),
        "both hook slots must be reached, got {:?}",
        leg.debugs
    );
}

// Lane service (résolveur scripts/service).
#[test]
fn service_command_is_the_frozen_verbatim() {
    command_is_the_frozen_verbatim("service");
}

#[test]
fn service_sql_errors_are_warned_and_the_loop_continues() {
    sql_errors_are_warned_and_the_loop_continues("service");
}

#[test]
fn service_clean_restore_emits_no_warning() {
    clean_restore_emits_no_warning("service");
}

// Lane tenant (résolveur scripts/tenant) — jumeau byte-identique, même contrat.
#[test]
fn tenant_command_is_the_frozen_verbatim() {
    command_is_the_frozen_verbatim("tenant");
}

#[test]
fn tenant_sql_errors_are_warned_and_the_loop_continues() {
    sql_errors_are_warned_and_the_loop_continues("tenant");
}

#[test]
fn tenant_clean_restore_emits_no_warning() {
    clean_restore_emits_no_warning("tenant");
}
