fn run(_instance, context) {
    let extra = #{
        static_token: ""
    };
    // Le token statique n'est utilisé qu'en l'absence de cert-manager (mode JWT auto-signé sinon).
    if !(context.cluster.crds.contains("certificates.cert-manager.io") && context.cluster.crds.contains("issuers.cert-manager.io")) {
        try {
            let api = k8s_resource("Secret", context.instance.namespace);
            let secret = api.get(`${context.instance.appslug}-envs`);
            extra.static_token = base64_decode(secret.data["STATIC_TOKEN"]);
        } catch (e) {
            switch type_of(e) {
            "string" => print(e),
            _ => print(json_encode(e))
            }
            extra.static_token = gen_password(30);
        }
    }
    extra
}
