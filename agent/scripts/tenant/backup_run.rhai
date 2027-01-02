fn run(context) {
    import_run("backup_run_pre", context);
    host::log_info("Starting rustic backup");
    let rc = host::shell_run(`${context.rustic_env}rustic --no-progress backup /backup --host "$RESTIC_HOST" --tag "${context.restic_tags}"`);
    if rc != 0 {
        throw `rustic backup FAILED returning ${rc}`;
    }
    import_run("backup_run_post", context);
}
