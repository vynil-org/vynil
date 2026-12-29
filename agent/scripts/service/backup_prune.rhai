fn run(context) {
    if !context.prune {
        host::log_info("Pruning restic backup disabled");
        return;
    }
    import_run("backup_prune_pre", context);
    host::log_info("Pruning restic backup");
    let rc = host::shell_run(`export RESTIC_REPOSITORY="${context.s3_url}";restic forget ${context.restic_args} --keep-daily "${context.max_dayly}" --keep-weekly "${context.max_weekly}" --keep-monthly "${context.max_monthly}" --keep-yearly "${context.max_yearly}" --prune`);
    // Today's snapshot is already written and checked: failing the Job would replay the whole backup.
    if rc != 0 {
        host::log_warn(`restic prune FAILED returning ${rc}`);
    } else {
        import_run("backup_prune_post", context);
    }
}
