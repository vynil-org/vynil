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
        let hbs = new_hbs();
        hbs.register_partial_dir(`${context.package_dir}/handlebars/partials`);
        hbs.register_helper_dir(`${context.package_dir}/handlebars/helpers`);
        let files = #{};
        for file in exports_read_dir(exports_dir) {
            let content = if file.templated {
                hbs.render_from(file.content, context)
            } else {
                file.content
            };
            files[file.name] = content;
        }
        instance.set_exports(exports_pack(key, files));
    } else if instance.status != () && instance.status.exports != () {
        // un paquet qui cesse d'exporter retire sa publication
        instance.clear_exports();
    }
}