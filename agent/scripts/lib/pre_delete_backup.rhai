// (#206) Dernière sauvegarde des vitals avant que la lane delete ne détruise quoi
// que ce soit.
//
// Appelé en toute première instruction de service/delete.rhai et
// tenant/delete.rhai, sans try : une levée arrête la lane alors que rien n'est
// encore détruit. La sauvegarde tourne dans un Job séparé du Job de suppression
// (l'operator supprime et recrée ce dernier tant qu'il dépasse son délai de 3
// minutes), et la lane est rejouable : un Job existant du même propriétaire est
// attendu, jamais doublé ; terminé avec succès, la sauvegarde est déjà acquise.

// NotFound est la seule erreur signifiant « absent » : toute autre erreur d'API
// ne doit jamais être prise pour une absence de configuration de sauvegarde
// (pre_delete_backup.sdd, Must not).
fn is_not_found(e) {
    type_of(e) == "string" && e.contains("NotFound")
}

// `<appslug>-pre-delete-backup`, tronqué pour tenir en 63 caractères sans perdre
// le suffixe.
fn job_name(appslug) {
    let name = `${appslug}-pre-delete-backup`;
    if name.len() > 63 {
        let res = `${appslug}`;
        res.truncate(63 - "-pre-delete-backup".len());
        `${res}-pre-delete-backup`
    } else {
        name
    }
}

fn cond_true(o, cond_type) {
    if type_of(o) != "map" || type_of(o.status) != "map" {
        return false;
    }
    let conds = o.status.conditions;
    type_of(conds) == "array"
        && conds.filter(|c| c.type == cond_type && c.status == "True").len() > 0
}

// Un Job n'est terminé que par une condition Complete=True ou Failed=True : un
// Job en échec ne doit jamais faire boucler l'attente.
fn job_done(o) {
    cond_true(o, "Complete")
}

fn job_failed(o) {
    cond_true(o, "Failed")
}

// uid de l'ownerReference vers l'instance (kind + name), () si aucune.
fn owner_uid(obj, kind, inst_name) {
    if type_of(obj) != "map" {
        return ();
    }
    let refs = obj.metadata.ownerReferences;
    if type_of(refs) != "array" {
        return ();
    }
    for r in refs {
        if r.kind == kind && r.name == inst_name {
            return r.uid;
        }
    }
    ()
}

// Le prédicat de wait_for est inliné : l'attente se termine sur Complete=True ou
// Failed=True. Il ne lève jamais : un status absent signifie « pas encore fini ».
fn wait_finished(instance, api, name) {
    // Publié avant l'attente : le Job de suppression est remplacé au bout de 3
    // minutes, un Job qui ne démarre pas ne remonterait jamais autrement.
    publish(instance, "pending", `Waiting for backup job ${name} to finish: if it does not start, check its Pod, or set annotation vynil.solidite.fr/skip-backup-on-delete to "true" to skip the backup`);
    try {
        api.get_obj(name).wait_for(
            |o| {
                let conds = ();
                if type_of(o) == "map" && type_of(o.status) == "map" {
                    conds = o.status.conditions;
                }
                type_of(conds) == "array"
                    && conds
                        .filter(|c| (c.type == "Complete" || c.type == "Failed") && c.status == "True")
                        .len() > 0
            },
            // Borne haute : expirée, la lane lève et l'operator rejoue ; un Job de
            // suppression tué pendant l'attente reprend simplement l'attente au
            // passage suivant.
            60 * 60
        );
    } catch (e) {
        fail_backup(instance, `Backup job ${name} did not finish: ${e}`);
    }
}

// Un statut qui ne se publie pas n'arrête pas la lane.
fn publish(instance, state, message) {
    try {
        if state == "pending" {
            instance.set_status_backup_pending(message);
        } else {
            instance.set_status_backup_done(message);
        }
    } catch (e) {
        host::log_warn(`Cannot publish the backup status: ${e}`);
    }
}

// Le contexte dit « pas de sauvegarde » : le vérifier. Son script, surchargeable,
// avale une lecture de namespace en échec. Le CronJob de l'instance, lui, prouve
// que la sauvegarde était active à la dernière installation.
fn backup_configured(instance, ns, cron_name) {
    try {
        k8s::resource("Namespace").get(ns);
    } catch (e) {
        if !is_not_found(e) {
            fail_backup(instance, `Cannot read Namespace ${ns}: ${e}`);
        }
    }
    try {
        k8s::resource("CronJob", ns).get(cron_name);
    } catch (e) {
        if is_not_found(e) {
            return false;
        }
        fail_backup(instance, `Cannot read CronJob ${cron_name}: ${e}`);
    }
    true
}

fn failed_motif(name) {
    `Pre-delete backup job ${name} failed: delete that job to retry a backup on the next attempt, or set annotation vynil.solidite.fr/skip-backup-on-delete to "true" on the instance to skip the backup`
}

// Pose le statut d'échec puis lève : toute levée de cette lane est précédée de
// set_status_backup_failed (pre_delete_backup.sdd, Raises).
fn fail_backup(instance, reason) {
    instance.set_status_backup_failed(reason);
    throw reason;
}

// Un Pod qui monte un volume le retient, même terminé (protection `pvc-protection`) :
// les Pods du Job partent avant que la lane ne supprime les vitals. Le Job, lui, reste.
fn remove_pods(ns, job) {
    let api = k8s::resource("Pod", ns);
    for p in api.list(`job-name=${job}`).items {
        let labels = p.metadata.labels;
        // Refiltré ici : un `list` mocké ignore le sélecteur.
        if type_of(labels) != "map" || labels["job-name"] != job {
            continue;
        }
        let pod = api.get_obj(p.metadata.name);
        pod.delete();
        pod.wait_deleted(5 * 60);
    }
}

// Contournement demandé : un Job de pré-suppression resté là retiendrait les volumes.
fn remove_job(ns, name) {
    let api = k8s::resource("Job", ns);
    for j in api.list("app.kubernetes.io/component=pre-delete-backup").items {
        if j.metadata.name == name {
            let job = api.get_obj(name);
            job.delete();
            job.wait_deleted(5 * 60);
        }
    }
}

fn run(instance, context) {
    // ── Gates : rien de configuré, rien à sauvegarder ──
    if instance.status == () || instance.status.vitals == () || instance.status.vitals.len() == 0 {
        return;
    }
    let annotations = instance.metadata.annotations;
    if type_of(annotations) == "map" && annotations["vynil.solidite.fr/skip-backup-on-delete"] == "true" {
        host::log_warn(
            `Skipping the pre-delete backup of ${instance.metadata.namespace}/${instance.metadata.name}: annotation vynil.solidite.fr/skip-backup-on-delete is set`
        );
        remove_job(instance.metadata.namespace, job_name(context.instance.appslug));
        return;
    }
    if context.namespace.use_backup != true
        && !backup_configured(instance, instance.metadata.namespace, `${context.instance.appslug}-backups`) {
        return;
    }

    let ns = instance.metadata.namespace;
    let appslug = context.instance.appslug;
    let name = job_name(appslug);
    let uid = instance.metadata.uid;
    let kind = if type_of(instance) == "TenantInstance" {
        "TenantInstance"
    } else {
        "ServiceInstance"
    };

    // ── Secret backup-settings : NotFound = aucune sauvegarde configurée ──
    try {
        k8s::resource("Secret", ns).get("backup-settings");
    } catch (e) {
        if is_not_found(e) {
            return;
        }
        fail_backup(instance, `Cannot read Secret backup-settings: ${e}`);
    }

    let job_api = k8s::resource("Job", ns);

    // ── Un Job existant du même propriétaire est repris, jamais doublé ──
    let existing = ();
    try {
        existing = job_api.get(name);
    } catch (e) {
        if !is_not_found(e) {
            fail_backup(instance, `Cannot read Job ${name}: ${e}`);
        }
    }

    if existing != () {
        if owner_uid(existing, kind, instance.metadata.name) != uid {
            // Job d'un autre propriétaire : supprimé, puis recréé ci-dessous.
            let foreign = job_api.get_obj(name);
            foreign.delete();
            foreign.wait_deleted(5 * 60);
        } else if job_done(existing) {
            // Terminé avec succès : la sauvegarde est acquise, même si le
            // CronJob a déjà été balayé par delete_backup. Le passage qui l'a
            // attendu a pu être tué avant de le dire.
            publish(instance, "done", `Backup job ${name} completed`);
            remove_pods(ns, name);
            return;
        } else if job_failed(existing) {
            // Laissé en place pour ses logs ; le supprimer relance une sauvegarde
            // au prochain essai.
            fail_backup(instance, failed_motif(name));
        } else {
            // Encore en cours : l'attendre, puis juger sur l'état rafraîchi.
            wait_finished(instance, job_api, name);
            if job_failed(job_api.get(name)) {
                fail_backup(instance, failed_motif(name));
            }
            publish(instance, "done", `Backup job ${name} completed`);
            remove_pods(ns, name);
            return;
        }
    }

    // ── Chemin de création ──

    // La définition du Job est reprise de spec.jobTemplate.spec du CronJob
    // <appslug>-backups, telle quelle (y compris s'il est suspendu), sans être
    // re-rendue. CronJob absent alors qu'une sauvegarde est configurée :
    // installation interrompue — la lane lève, seule l'annotation débloque.
    let cron_name = `${appslug}-backups`;
    let cron = ();
    try {
        cron = k8s::resource("CronJob", ns).get(cron_name);
    } catch (e) {
        if is_not_found(e) {
            fail_backup(
                instance,
                `CronJob ${cron_name} is absent while a backup is configured (was the installation interrupted?): create it, or set annotation vynil.solidite.fr/skip-backup-on-delete to "true" to skip the backup`
            );
        }
        // fail_backup lève dans le cas NotFound ; ici, autre erreur d'API.
        fail_backup(instance, `Cannot read CronJob ${cron_name}: ${e}`);
    }

    // Suspendu avant d'attendre : aucune sauvegarde planifiée ne doit démarrer à
    // côté de la dernière, rustic ne pose aucun verrou.
    try {
        // L'objet entier : `patch` est un server-side apply, un envoi partiel
        // retirerait les champs posés par l'installation.
        let suspended = cron;
        suspended.spec.suspend = true;
        k8s::resource("CronJob", ns).replace(cron_name, suspended);
    } catch (e) {
        fail_backup(instance, `Cannot suspend CronJob ${cron_name}: ${e}`);
    }

    // Attendre la fin des sauvegardes encore actives de l'instance. Un Job planifié
    // appartient à son CronJob : il se reconnaît à ses labels, pas à son propriétaire.
    let inst_name = instance.metadata.name;
    let pkg_name = context.instance["package"].name;
    let query = `app.kubernetes.io/component=backup,app.kubernetes.io/instance=${inst_name},app.kubernetes.io/name=${pkg_name}`;
    for j in job_api.list(query).items {
        let labels = j.metadata.labels;
        // Refiltré ici : un `list` mocké ignore le sélecteur.
        if type_of(labels) != "map"
            || labels["app.kubernetes.io/component"] != "backup"
            || labels["app.kubernetes.io/instance"] != inst_name
            || labels["app.kubernetes.io/name"] != pkg_name
        {
            continue;
        }
        if job_done(j) || job_failed(j) {
            continue;
        }
        host::log_info(`Waiting for backup job ${j.metadata.name} to finish`);
        wait_finished(instance, job_api, j.metadata.name);
    }

    // Ni TTL ni annotation d'expiration posés sur le Job : il reste consultable
    // tant que la suppression dure et disparaît avec l'instance.
    let labels = #{};
    labels["app.kubernetes.io/component"] = "pre-delete-backup";
    let owner = #{};
    owner["apiVersion"] = "vynil.solidite.fr/v1";
    owner["kind"] = kind;
    owner["name"] = instance.metadata.name;
    owner["uid"] = uid;
    let job = #{
        apiVersion: "batch/v1",
        kind: "Job",
        metadata: #{
            name: name,
            namespace: ns,
            labels: labels,
            ownerReferences: [owner]
        },
        spec: cron.spec.jobTemplate.spec
    };
    try {
        job_api.create(job);
    } catch (e) {
        fail_backup(
            instance,
            `Cannot create Job ${name}: ${e} — if the namespace is being deleted, set annotation vynil.solidite.fr/skip-backup-on-delete to "true" to proceed with the deletion`
        );
    }

    wait_finished(instance, job_api, name);
    if job_failed(job_api.get(name)) {
        fail_backup(instance, failed_motif(name));
    }
    publish(instance, "done", `Backup job ${name} completed`);
    remove_pods(ns, name);
    host::log_info(`Pre-delete backup job ${name} completed`);
}