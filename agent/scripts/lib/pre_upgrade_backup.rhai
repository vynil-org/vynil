// (#206) Sauvegarde des vitals avant un changement de version du paquet
// (pre_upgrade_backup.sdd). Appelé en toute première instruction des deux install.rhai,
// sans try : une levée arrête l'installation avant tout changement.

fn run(instance, context) {
    import "required_backup" as rb;
    let current = context.instance.current;
    let requested = context.instance.requested;
    if current == () || current == "" || current == requested || !rb::has_vitals(instance) {
        return;
    }

    let annotations = instance.metadata.annotations;
    if type_of(annotations) == "map" && annotations["vynil.solidite.fr/skip-backup-on-upgrade"] == requested {
        host::log_warn(
            `Skipping the pre-upgrade backup of ${instance.metadata.namespace}/${instance.metadata.name}: annotation vynil.solidite.fr/skip-backup-on-upgrade names ${requested}`
        );
        rb::remove_job(
            instance.metadata.namespace,
            rb::job_name(context.instance.appslug, "pre-upgrade-backup"),
            "pre-upgrade-backup"
        );
        return;
    }
    if !rb::configured(instance, context) {
        return;
    }

    rb::ensure(instance, context, #{
        suffix: "pre-upgrade-backup",
        label: "Pre-upgrade",
        escape: `vynil.solidite.fr/skip-backup-on-upgrade="${requested}"`,
        passage: `${current} -> ${requested}`,
        // Pas de suspension : la réinstallation ne la lèverait pas forcément.
        suspend: false
    });
}
