fn run(context) {
    import_run("backup_init_pre", context);
    host::log_info("Checking for backup repository existence");
    let rc = host::shell_run(`${context.rustic_env}rustic cat config`);
    if rc != 0 {
        // `rustic` rend 1 à un dépôt absent comme à un mot de passe faux: c'est `init` qui
        // tranche, car il refuse d'écraser un dépôt existant.
        host::log_info("Create backup repository");
        let init_rc = host::shell_run(`${context.rustic_env}rustic init`);
        if init_rc != 0 {
            throw `rustic init FAILED returning ${init_rc}`;
        }
    }
    import_run("backup_init_post", context);
}
