// Exports inter-packages (#361) — les deux gestes d'agent : publier les exports
// d'une instance en fin d'installation, et déposer sur disque ceux des
// fournisseurs d'un consommateur avant que ses scripts et templates ne
// s'exécutent.

fn publish(instance, context) {
    let exports_dir = `${context.package_dir}/exports`;
    if host::is_dir(exports_dir) {
        let pkg = read_package_yaml(`${context.package_dir}/package.yaml`);
        let key = pkg.get_exports_key();
        if key == "" {
            throw `${context.package_dir}/package.yaml declares an exports directory without exports.key`;
        }
        // Un moteur par famille d'exports (#361-T2b) : `module.rhai` est échappé
        // pour tenir dans une chaîne Rhai, les `.hbs` pour ne pas rouvrir d'expression
        // chez le consommateur. Les valeurs hors chaîne ou en `{{{x}}}` relèvent
        // de l'auteur du pré-template.
        let module_hbs = new_hbs();
        module_hbs.register_partial_dir(`${context.package_dir}/handlebars/partials`);
        module_hbs.register_helper_dir(`${context.package_dir}/handlebars/helpers`);
        module_hbs.escape_for_module();
        let template_hbs = new_hbs();
        template_hbs.register_partial_dir(`${context.package_dir}/handlebars/partials`);
        template_hbs.register_helper_dir(`${context.package_dir}/handlebars/helpers`);
        template_hbs.escape_for_template();
        let files = #{};
        for file in exports_read_dir(exports_dir) {
            let content = file.content;
            if file.templated {
                if file.name == "module.rhai" {
                    content = module_hbs.render_from(file.content, context);
                } else {
                    content = template_hbs.render_from(file.content, context);
                }
            }
            files[file.name] = content;
        }
        instance.set_exports(exports_pack(key, files));
    } else if instance.status != () && instance.status.exports != () {
        // un paquet qui cesse d'exporter retire sa publication
        instance.clear_exports();
    }
}
// Geste consommateur : `consumer` vaut "tenant", "service" ou "system"
// (`import` est un mot réservé Rhai, d'où `load`). Dépose dans `imports_dir`
// les exports des fournisseurs du paquet, avant que ses scripts et templates ne
// s'exécutent, et retire ceux des services déclarés non résolus. Ne modifie pas
// `context`.
fn load(consumer, context, imports_dir) {
    let pkg = read_package_yaml(`${context.package_dir}/package.yaml`);
    // Les services déclarés sont les clés d'exports : requirements et
    // recommandations. Un paquet qui ne déclare ni system_service ni
    // tenant_service ne touche jamais au cluster.
    let declared_keys = [];
    if type_of(pkg.requirements) == "array" {
        for req in pkg.requirements {
            if type_of(req) == "map" {
                if "system_service" in req {
                    declared_keys.push(req.system_service);
                }
                if "tenant_service" in req {
                    declared_keys.push(req.tenant_service);
                }
            }
        }
    }
    if type_of(pkg.recommandations) == "array" {
        for req in pkg.recommandations {
            if type_of(req) == "map" {
                if "system_service" in req {
                    declared_keys.push(req.system_service);
                }
                if "tenant_service" in req {
                    declared_keys.push(req.tenant_service);
                }
            }
        }
    }
    if declared_keys.len() == 0 {
        return;
    }
    let tenant = "";
    if consumer == "tenant" {
        tenant = `${context.tenant.name}`;
    }
    let service_instances = [];
    try {
        service_instances = k8s::resource("ServiceInstance").list().items;
    } catch (e) {
        switch type_of(e) {
            "string" => host::log_warn(e),
            _ => host::log_warn(core::json_encode(e))
        }
    }
    let tenant_instances = [];
    if consumer == "tenant" {
        for ns in context.tenant.namespaces {
            try {
                tenant_instances += k8s::resource("TenantInstance", ns).list().items;
            } catch (e) {
                switch type_of(e) {
                    "string" => host::log_warn(e),
                    _ => host::log_warn(core::json_encode(e))
                }
            }
        }
    }
    // Le choix du fournisseur revient à exports_resolve (/common/src/exports.sdd).
    let resolved = exports_resolve(consumer, tenant, pkg, tenant_instances, service_instances);
    // Un export illisible (fournisseur corrompu) est traité comme un fournisseur
    // absent : un warning, la clé n'entre pas dans `resolved_keys`, donc la boucle
    // de retrait ci-dessous retire les imports précédents de cette clé.
    let failed = [];
    for r in resolved {
        try {
            exports_write(r.exports, imports_dir);
        } catch (e) {
            let cause = if type_of(e) == "string" {
                e
            } else {
                core::json_encode(e)
            };
            host::log_warn(`exports ${r.key} from ${r.kind} ${r.namespace}/${r.name}: ${cause}`);
            failed.push(r.key);
        }
    }
    let resolved_keys = [];
    for r in resolved {
        if !failed.contains(r.key) {
            resolved_keys.push(r.key);
            host::log_info(`exports ${r.key} imported from ${r.kind} ${r.namespace}/${r.name}`);
        }
    }
    // Un fournisseur disparu ne doit rien laisser : un service déclaré qu'
    // `exports_resolve` ne résout pas perd ses imports précédents — la clé
    // d'export est le nom du service déclaré.
    for key in declared_keys {
        if !resolved_keys.contains(key) {
            exports_remove(key, imports_dir);
        }
    }
}
