// Exports inter-packages (#361) — geste fournisseur : publier les exports d'une
// instance en fin d'installation. Le geste consommateur (`load`) arrive en #361-T3.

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