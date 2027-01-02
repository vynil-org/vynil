// Mécanique commune des sauvegardes obligatoires (required_backup.sdd), partagée par
// pre_delete_backup.rhai et pre_upgrade_backup.rhai : un Job séparé, repris du CronJob
// <appslug>-backups, rejouable, dont les Pods ne retiennent aucun volume.

// NotFound est la seule erreur signifiant « absent » : toute autre erreur d'API
// ne doit jamais être prise pour une absence de configuration de sauvegarde
// (pre_delete_backup.sdd, Must not).
fn is_not_found(e) {
    type_of(e) == "string" && e.contains("NotFound")
}

// `<appslug>-<kind>`, tronqué pour tenir en 63 caractères sans perdre le suffixe.
fn job_name(appslug, suffix) {
    let name = `${appslug}-${suffix}`;
    if name.len() > 63 {
        let res = `${appslug}`;
        res.truncate(63 - suffix.len() - 1);
        `${res}-${suffix}`
    } else {
        name
    }
}

fn has_vitals(instance) {
    instance.status != () && instance.status.vitals != () && instance.status.vitals.len() > 0
}

// Le contexte dit « pas de sauvegarde » : le vérifier. Son script, surchargeable,
// avale une lecture de namespace en échec. Le CronJob de l'instance, lui, prouve
// que la sauvegarde était active à la dernière installation.
fn configured(instance, context) {
    if context.namespace.use_backup == true {
        return true;
    }
    let ns = instance.metadata.namespace;
    let cron_name = `${context.instance.appslug}-backups`;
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

fn failed_motif(opts, name) {
    `${opts.label} backup job ${name} failed: delete that job to retry a backup on the next attempt, or set annotation ${opts.escape} on the instance to skip the backup`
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
fn wait_finished(instance, api, name, escape) {
    // Publié avant l'attente : le Job appelant est remplacé au bout de quelques
    // minutes, un Job qui ne démarre pas ne remonterait jamais autrement.
    publish(instance, "pending", `Waiting for backup job ${name} to finish: if it does not start, check its Pod, or set annotation ${escape} on the instance to skip the backup`);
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

fn passage_of(job) {
    let annotations = job.metadata.annotations;
    if type_of(annotations) == "map" { annotations["vynil.solidite.fr/upgrade"] } else { () }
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

// Supprime le Job de sauvegarde `name` (Pods compris) s'il existe.
fn remove_job(ns, name, component) {
    let api = k8s::resource("Job", ns);
    for j in api.list(`app.kubernetes.io/component=${component}`).items {
        if j.metadata.name == name {
            let job = api.get_obj(name);
            job.delete();
            job.wait_deleted(5 * 60);
        }
    }
}

// Sauvegarde les vitals, ou lève. `opts` : suffix (aussi le label component), label,
// escape (l'annotation à poser pour passer outre), passage (() ou texte noté sur le Job :
// un Job d'un autre passage est remplacé), suspend (suspendre le CronJob avant d'attendre).
fn ensure(instance, context, opts) {
    let ns = instance.metadata.namespace;
    let appslug = context.instance.appslug;
    let name = job_name(appslug, opts.suffix);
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
        if owner_uid(existing, kind, instance.metadata.name) != uid || passage_of(existing) != opts.passage {
            // Job d'un autre propriétaire ou d'un autre passage : supprimé, puis recréé.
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
            fail_backup(instance, failed_motif(opts, name));
        } else {
            // Encore en cours : l'attendre, puis juger sur l'état rafraîchi.
            wait_finished(instance, job_api, name, opts.escape);
            if job_failed(job_api.get(name)) {
                fail_backup(instance, failed_motif(opts, name));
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
                `CronJob ${cron_name} is absent while a backup is configured (was the installation interrupted?): create it, or set annotation ${opts.escape} to skip the backup`
            );
        }
        // fail_backup lève dans le cas NotFound ; ici, autre erreur d'API.
        fail_backup(instance, `Cannot read CronJob ${cron_name}: ${e}`);
    }

    // Suspendu avant d'attendre : aucune sauvegarde planifiée ne doit démarrer à
    // côté de la dernière, rustic ne pose aucun verrou.
    if opts.suspend {
        try {
            // L'objet entier : `patch` est un server-side apply, un envoi partiel
            // retirerait les champs posés par l'installation.
            let suspended = cron;
            suspended.spec.suspend = true;
            k8s::resource("CronJob", ns).replace(cron_name, suspended);
        } catch (e) {
            fail_backup(instance, `Cannot suspend CronJob ${cron_name}: ${e}`);
        }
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
        wait_finished(instance, job_api, j.metadata.name, opts.escape);
    }

    // Ni TTL ni annotation d'expiration posés sur le Job : il reste consultable
    // tant que la suppression dure et disparaît avec l'instance.
    let labels = #{};
    labels["app.kubernetes.io/component"] = opts.suffix;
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
    if opts.passage != () {
        let annotations = #{};
        annotations["vynil.solidite.fr/upgrade"] = opts.passage;
        job.metadata.annotations = annotations;
    }
    try {
        job_api.create(job);
    } catch (e) {
        fail_backup(
            instance,
            `Cannot create Job ${name}: ${e} — set annotation ${opts.escape} to proceed without a backup`
        );
    }

    wait_finished(instance, job_api, name, opts.escape);
    if job_failed(job_api.get(name)) {
        fail_backup(instance, failed_motif(opts, name));
    }
    publish(instance, "done", `Backup job ${name} completed`);
    remove_pods(ns, name);
    host::log_info(`${opts.label} backup job ${name} completed`);
}