fn run(context) {
    import_run("backup_check_pre", context);
    host::log_info("Checking rustic repository");
    let rc = host::shell_run(`${context.rustic_env}rustic --no-progress check`);
    if rc != 0 {
        throw `rustic check FAILED returning ${rc}`;
    }
    import_run("backup_check_post", context);
}
