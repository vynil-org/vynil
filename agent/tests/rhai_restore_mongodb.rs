// Tests of the `restore_mongodb` leg — agent/scripts/tenant/restore_mongodb.sdd
// (issue #367). One test per Scenario of the spec, run on the tenant resolver
// (`scripts/lib` + `scripts/tenant`) with `Script::new_mock`.
//
// The `host` module is mocked natively (same pattern as rhai_backup_check.rs):
// `get_env` answers from a fixture map and records every query, `shell_run`
// records every command and returns 1 only for the command containing `fail_on`
// (0 otherwise — a mismatch never reaches the real shell), `log_info` records.
// The BARE `log_debug` — the one the core `import_run` shims log their skip
// markers through, not `host::log_debug` — is replaced with the same signature
// so the hook-slot activity is observable too.
use common::rhaihandler::{ImmutableString, Module, Script};
use rhai::{Dynamic, EvalAltResult};
use std::sync::{Arc, Mutex};

/// Enregistrements capturés par le `host` natif de la jambe.
type Recorded = Arc<Mutex<Vec<String>>>;

/// Ce que la jambe a produit face au mock : l'erreur éventuelle (brute du
/// moteur), les commandes `shell_run`, les `log_info`, les `log_debug` (les
/// skip-markers des hooks `import_run`) et les noms interrogés via `get_env`.
#[derive(Debug)]
struct Leg {
    err: Option<Box<EvalAltResult>>,
    cmds: Vec<String>,
    infos: Vec<String>,
    debugs: Vec<String>,
    gets: Vec<String>,
}

fn make_tenant_script() -> Script {
    let base = env!("CARGO_MANIFEST_DIR");
    Script::new_mock(
        vec![format!("{base}/scripts/lib"), format!("{base}/scripts/tenant")],
        vec![],
        vec![],
        Arc::default(),
    )
}

/// Exécute la jambe `restore_mongodb` sur la fixture `mongo_list` avec le `host`
/// mocké : `get_env` répond depuis `envs` (nom inconnu → `""`, comme le vrai),
/// `shell_run` rend 1 seulement aux commandes contenant `fail_on`.
fn run_leg(envs: &[(&str, &str)], mongo_list: &[&str], fail_on: Option<&str>) -> Leg {
    let mut rhai = make_tenant_script();

    let cmds: Recorded = Arc::new(Mutex::new(Vec::new()));
    let infos: Recorded = Arc::new(Mutex::new(Vec::new()));
    let debugs: Recorded = Arc::new(Mutex::new(Vec::new()));
    let gets: Recorded = Arc::new(Mutex::new(Vec::new()));
    let env_map: std::collections::HashMap<String, String> = envs
        .iter()
        .map(|&(key, value)| (key.to_string(), value.to_string()))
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

    let infos_cloned = infos.clone();
    host.set_native_fn("log_info", move |msg: &str| {
        infos_cloned.lock().unwrap().push(msg.to_string());
        Ok(())
    });

    let debugs_host = debugs.clone();
    host.set_native_fn("log_debug", move |msg: &str| {
        debugs_host.lock().unwrap().push(msg.to_string());
        Ok(())
    });
    host.set_native_fn("log_warn", |_msg: &str| Ok(()));
    host.set_native_fn("log_error", |_msg: &str| Ok(()));
    rhai.engine.register_static_module("host", host.into());

    // Les skip-markers des hooks `import_run` passent par le `log_debug` NU du
    // core, pas par `host::log_debug` : on remplace la fonction enregistrée
    // (même nom, même signature → même hash) pour les capturer aussi.
    let debugs_bare = debugs.clone();
    rhai.engine.register_fn("log_debug", move |msg: ImmutableString| {
        debugs_bare.lock().unwrap().push(msg.to_string());
    });

    let list = mongo_list
        .iter()
        .map(|s| format!("\"{s}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let code = format!(r#"import "restore_mongodb" as rm; rm::run(#{{ mongo_list: [{list}] }});"#);
    // Évaluation par le moteur brut plutôt que par le wrapper `Script::eval`, qui
    // encapsule l'erreur dans `common::Error::Core(vynil_core::Error)` — un type
    // non nommable ici. Le scénario « rc non nul » exige le texte levé EXACT, il
    // faut donc garder le `Box<EvalAltResult>` nu. Le scope `ctx` du script est
    // vide (une seule évaluation, aucun état porté), le résultat est identique.
    let result = rhai.engine.eval::<Dynamic>(&code);

    Leg {
        err: result.err(),
        cmds: cmds.lock().unwrap().clone(),
        infos: infos.lock().unwrap().clone(),
        debugs: debugs.lock().unwrap().clone(),
        gets: gets.lock().unwrap().clone(),
    }
}

/// Le texte exact levé par le `throw` du gate rc, en traversant
/// l'encapsulation `ErrorInFunctionCall` que rhai ajoute aux appels de
/// fonction : la spec gèle `mongorestore failed for <target>` — sans le rc.
fn thrown_text(err: &EvalAltResult) -> String {
    let mut cur = err;
    loop {
        match cur {
            EvalAltResult::ErrorRuntime(value, _) => {
                return value.clone().into_string().unwrap_or_else(|_| value.to_string());
            }
            EvalAltResult::ErrorInFunctionCall(_, _, nested, _) => cur = nested,
            other => panic!("unexpected error variant on throw: {other}"),
        }
    }
}

// Commande verbatim attendue par la spec (Must) pour la cible `shop` avec hôte
// seul : les `${...}` restent déployés par le `sh` du Pod, seule la cible est
// interpolée par Rhai. La sélection vient entre `--drop` et `--archive=`.
const CMD_NAMED_DB: &str = r#"mongorestore --host="${shop_host}" --username="${shop_username}" --password="${shop_password}" --authenticationDatabase=admin --drop --nsInclude="${shop_dbname}.*" --archive=/backup/mongodb_shop.archive"#;
const CMD_WILDCARD: &str = r#"mongorestore --host="${shop_host}" --username="${shop_username}" --password="${shop_password}" --authenticationDatabase=admin --drop --nsExclude="admin.*" --archive=/backup/mongodb_shop.archive"#;
const CMD_REPLICASET: &str = r#"mongorestore --host="${shop_replicaset}/${shop_host}" --username="${shop_username}" --password="${shop_password}" --authenticationDatabase=admin --drop --nsInclude="${shop_dbname}.*" --archive=/backup/mongodb_shop.archive"#;

const PRE_MARKER: &str = "No restore_mongodb_pre module, skipping.";
const POST_MARKER: &str = "No restore_mongodb_post module, skipping.";

// Scenario: base nommée, nsInclude inséré
#[test]
fn named_db_inserts_nsinclude_between_drop_and_archive() {
    let leg = run_leg(&[("shop_dbname", "orders")], &["shop"], None);
    assert!(leg.err.is_none(), "unexpected error: {:?}", leg.err);
    assert_eq!(leg.cmds, [CMD_NAMED_DB]);
    assert_eq!(leg.infos, ["Starting MongoDB restore for shop"]);
    assert!(
        leg.gets.iter().any(|name| name == "shop_dbname"),
        "the dbname gate must read shop_dbname, got {:?}",
        leg.gets
    );
    // Le hook post s'exécute : son slot `import_run` est atteint (skip-marker).
    assert!(
        leg.debugs.iter().any(|m| m == POST_MARKER),
        "the post hook slot must be reached, got {:?}",
        leg.debugs
    );
}

// Scenario: wildcard *, archive rejouée sans admin
#[test]
fn wildcard_star_excludes_admin_namespace() {
    let leg = run_leg(&[("shop_dbname", "*")], &["shop"], None);
    assert!(leg.err.is_none(), "unexpected error: {:?}", leg.err);
    assert_eq!(leg.cmds, [CMD_WILDCARD]);
    assert!(
        !leg.cmds[0].contains("--nsInclude"),
        "the wildcard must not carry --nsInclude: {}",
        leg.cmds[0]
    );
    assert!(
        leg.cmds[0].contains(r#" --nsExclude="admin.*""#),
        "the wildcard must exclude admin.*: {}",
        leg.cmds[0]
    );
}

// Scenario: replica set connu, restauration sur le primaire
#[test]
fn known_replicaset_targets_the_primary() {
    let leg = run_leg(&[("shop_replicaset", "shop-db")], &["shop"], None);
    assert!(leg.err.is_none(), "unexpected error: {:?}", leg.err);
    assert_eq!(leg.cmds, [CMD_REPLICASET]);
    assert!(
        leg.cmds[0].contains(r#"--host="${shop_replicaset}/${shop_host}""#),
        "a known replicaset must be targeted with the host: {}",
        leg.cmds[0]
    );
}

// Scenario: replica set inconnu, hôte seul
#[test]
fn unknown_replicaset_targets_host_alone() {
    let leg = run_leg(&[("shop_replicaset", "")], &["shop"], None);
    assert!(leg.err.is_none(), "unexpected error: {:?}", leg.err);
    assert_eq!(leg.cmds, [CMD_NAMED_DB]);
    assert!(
        !leg.cmds[0].contains("replicaset"),
        "an empty replicaset must leave the host alone: {}",
        leg.cmds[0]
    );
}

// Scenario: rc non nul, texte sans rc, boucle coupée
#[test]
fn nonzero_rc_throws_without_rc_and_cuts_the_loop() {
    // `mongorestore` rend 1 sur la première des deux targets ; le exit-5 de la
    // lane Rust est le compte de ./restore.sdd, hors de ce harnais.
    let leg = run_leg(
        &[("shop_dbname", "orders")],
        &["shop", "other"],
        Some("mongodb_shop.archive"),
    );
    let err = leg.err.expect("the leg must throw on a non-zero rc");
    assert_eq!(
        thrown_text(&err),
        "mongorestore failed for shop",
        "the thrown text is verbatim, without the rc"
    );
    assert_eq!(
        leg.cmds.len(),
        1,
        "the second target must not be attempted, got {:?}",
        leg.cmds
    );
    // Le hook post ne s'exécute pas : la boucle s'arrête avant son slot.
    assert!(
        !leg.debugs.iter().any(|m| m == POST_MARKER),
        "the post hook slot must not be reached, got {:?}",
        leg.debugs
    );
}

// Scenario: cible sans dbname, regex universel avec drop
#[test]
fn absent_dbname_sends_universal_regex_with_drop() {
    // `shop_dbname` non posée : @get_env rend `""` ≠ `"*"` → le gate passe,
    // `--nsInclude="${shop_dbname}.*"` part en regex universel une fois déployé
    // par le `sh` (valeur vide, guillemets présents), `--drop` actif. Ni branche
    // propre ni message distinct : c'est le rc de mongorestore qui décide.
    let leg = run_leg(&[], &["shop"], None);
    assert!(leg.err.is_none(), "unexpected error: {:?}", leg.err);
    assert_eq!(leg.cmds, [CMD_NAMED_DB]);
    assert!(
        leg.cmds[0].contains(r#" --nsInclude="${shop_dbname}.*""#),
        "the absent dbname must send the universal-regex selection: {}",
        leg.cmds[0]
    );
    assert!(
        leg.cmds[0].contains(" --drop "),
        "the drop must stay active: {}",
        leg.cmds[0]
    );
}

// Scenario: liste vide, la jambe quand même traversée
#[test]
fn empty_list_traverses_the_leg_silently() {
    // ./restore.sdd route sur l'existence des fichiers, jamais sur les listes :
    // la jambe est quand même importée, mais ne fait aucun geste.
    let leg = run_leg(&[], &[], None);
    assert!(leg.err.is_none(), "unexpected error: {:?}", leg.err);
    assert!(leg.gets.is_empty(), "no target must be read: {:?}", leg.gets);
    assert!(leg.cmds.is_empty(), "no shell must run: {:?}", leg.cmds);
    assert!(leg.infos.is_empty(), "no log must be emitted: {:?}", leg.infos);
    assert_eq!(
        leg.debugs,
        [PRE_MARKER, POST_MARKER],
        "both hook slots skip as debug markers"
    );
}
