// crd_ready.sdd — rendre utilisables les CRD posés par l'install courante avant que
// les stages suivants ne posent des objets de leurs kinds (#329).
// established : attend la condition `Established` de chaque CRD posé.
// served : rafraîchit la discovery jusqu'à ce que chaque kind se résolve.

fn established(names, timeout) {
    let list = names;
    if list == () {
        list = [];
    }
    for name in list {
        host::log_info(`Waiting for CRD ${name} to be established`);
        k8s::resource("CustomResourceDefinition").get_obj(name).wait_condition("Established", timeout);
    }
}

fn served(names, attempts, delay) {
    let list = names;
    if list == () {
        list = [];
    }
    for attempt in 1..=attempts {
        k8s::update_crd_cache();
        let missing = [];
        for name in list {
            let segs = name.split(".");
            let group = "";
            for idx in 1..segs.len() {
                group = if idx == 1 { segs[idx] } else { `${group}.${segs[idx]}` };
            }
            if ! k8s::resource(group, segs[0], "").exist() {
                missing.push(name);
            }
        }
        if missing.is_empty() {
            return attempt;
        }
        if attempt >= attempts {
            throw `CRD kinds not served by discovery after ${attempt} attempts, still missing: ${core::json_encode(missing)}`;
        }
        host::log_info(`CRD kinds not yet served by discovery after ${attempt} attempts: ${core::json_encode(missing)}`);
        core::sleep(delay);
    }
    0
}