fn run(context) {
    if !context.prune {
        host::log_info("Pruning rustic backup disabled");
        return;
    }
    import_run("backup_prune_pre", context);
    host::log_info("Pruning rustic backup");
    let rc = host::shell_run(`${context.rustic_env}rustic --no-progress forget --keep-daily "${context.max_dayly}" --keep-weekly "${context.max_weekly}" --keep-monthly "${context.max_monthly}" --keep-yearly "${context.max_yearly}" --prune`);
    // Today's snapshot is already written and checked: failing the Job would replay the whole backup.
    if rc != 0 {
        host::log_warn(`rustic prune FAILED returning ${rc}`);
    } else {
        import_run("backup_prune_post", context);
    }
}
