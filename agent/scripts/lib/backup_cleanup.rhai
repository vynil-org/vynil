// backup_cleanup.sdd — après une sauvegarde réussie, supprimer les Jobs de sauvegarde en
// échec plus anciens de la même instance : Kubernetes garde le dernier Job en échec d'un
// CronJob (`failedJobsHistoryLimit: 1`) et le signalerait en échec indéfiniment. Rien n'est
// levé : la sauvegarde est déjà acquise, le nettoyage ne peut pas la faire échouer.

fn run(context) {
    try {
        let pod_name = host::get_env("POD_NAME");
        if pod_name == "" {
            return;
        }
        let ns = context["namespace"];
        let pod = k8s::resource("Pod", ns).get(pod_name);
        // Job courant par l'ownerReference de kind Job du Pod ; sans, rien à nettoyer.
        let current = ();
        let owners = pod.metadata.ownerReferences;
        if type_of(owners) == "array" {
            for owner in owners {
                if owner["kind"] == "Job" {
                    current = k8s::resource("Job", ns).get(owner["name"]);
                    break;
                }
            }
        }
        if type_of(current) != "map" {
            return;
        }
        // Labels de l'instance ; si l'un manque, ou si ce n'est pas un backup, rien à nettoyer.
        let labels = current.metadata.labels;
        if type_of(labels) != "map" {
            return;
        }
        let component = labels["app.kubernetes.io/component"];
        let instance = labels["app.kubernetes.io/instance"];
        let app = labels["app.kubernetes.io/name"];
        if component != "backup" || instance == () || app == () {
            return;
        }
        let api = k8s::resource("Job", ns);
        let selector = `app.kubernetes.io/component=${component},app.kubernetes.io/instance=${instance},app.kubernetes.io/name=${app}`;
        let current_name = current.metadata.name;
        let current_ts = current.metadata.creationTimestamp;
        for job in api.list(selector).items {
            let name = job.metadata.name;
            if name == current_name {
                continue;
            }
            // Le sélecteur peut être ignoré côté serveur ou par un mock : on filtre ici.
            let jl = job.metadata.labels;
            if type_of(jl) != "map"
                || jl["app.kubernetes.io/component"] != "backup"
                || jl["app.kubernetes.io/instance"] != instance
                || jl["app.kubernetes.io/name"] != app {
                continue;
            }
            // Condition Failed=True seulement : un Job réussi ou actif reste.
            let failed = false;
            let conditions = job.status.conditions;
            if type_of(conditions) == "array" {
                for cond in conditions {
                    if cond["type"] == "Failed" && cond["status"] == "True" {
                        failed = true;
                        break;
                    }
                }
            }
            if ! failed {
                continue;
            }
            // Strictement plus ancien que le Job courant (RFC3339, comparaison lexicale).
            if job.metadata.creationTimestamp >= current_ts {
                continue;
            }
            // delete propage aux Pods du Job (Foreground). Un échec sur un Job (déjà
            // disparu) ne doit pas arrêter le traitement des suivants.
            try {
                api.get_obj(name).delete();
                host::log_info(`Deleted failed backup job ${name}`);
            } catch (e) {
                host::log_warn(`Cannot delete failed backup job ${name}: ${e}`);
            }
        }
    } catch (e) {
        switch type_of(e) {
            "string" => host::log_warn(e),
            _ => host::log_warn(core::json_encode(e))
        }
    }
}