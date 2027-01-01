fn run(context) {
    if context.snapshot == "" {
        throw "rustic restore: empty snapshot";
    }
    import_run("restore_run_pre", context);
    host::log_info(`Starting rustic restore for ${context.snapshot}`);
    let rc = host::shell_run(`${context.rustic_env}rustic --no-progress restore "${context.snapshot}" / --numeric-id --verify-existing`);
    if rc != 0 {
        throw `rustic restore FAILED returning ${rc}`;
    }
    import_run("restore_run_post", context);
}
