// (#206) Dernière sauvegarde des vitals avant que la lane delete ne détruise quoi que
// ce soit (pre_delete_backup.sdd). Appelé en toute première instruction des deux
// delete.rhai, sans try : une levée arrête la lane alors que rien n'est encore détruit.

fn run(instance, context) {
    import "required_backup" as rb;
    if !rb::has_vitals(instance) {
        return;
    }
    let ns = instance.metadata.namespace;
    let appslug = context.instance.appslug;
    // Un Job de montée de version resté en échec retiendrait les volumes par ses Pods.
    let upgrade_job = rb::job_name(appslug, "pre-upgrade-backup");

    let annotations = instance.metadata.annotations;
    if type_of(annotations) == "map" && annotations["vynil.solidite.fr/skip-backup-on-delete"] == "true" {
        host::log_warn(
            `Skipping the pre-delete backup of ${ns}/${instance.metadata.name}: annotation vynil.solidite.fr/skip-backup-on-delete is set`
        );
        rb::remove_job(ns, rb::job_name(appslug, "pre-delete-backup"), "pre-delete-backup");
        rb::remove_job(ns, upgrade_job, "pre-upgrade-backup");
        return;
    }
    if !rb::configured(instance, context) {
        return;
    }

    rb::ensure(instance, context, #{
        suffix: "pre-delete-backup",
        label: "Pre-delete",
        escape: `vynil.solidite.fr/skip-backup-on-delete="true"`,
        passage: (),
        // La lane détruit ensuite le CronJob : rien à rétablir.
        suspend: true
    });
    rb::remove_job(ns, upgrade_job, "pre-upgrade-backup");
}
