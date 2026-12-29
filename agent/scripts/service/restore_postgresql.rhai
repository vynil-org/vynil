fn run(context) {
    import_run("restore_postgresql_pre", context);
    for pg in context.pg_list {
        host::log_info(`Starting postgreSQL restore for ${pg}`);
        let dbname = host::get_env(`${pg}_dbname`);
        let args = "-h \"${"+pg+"_host}\" -U \"${"+pg+"_username}\"";
        let file = `/backup/postgresql_${pg}.sql`;
        if dbname != "*" {
            args += " -d \"${"+pg+"_dbname}\"";
        }
        if host::is_file(`/backup/postgresql_${pg}_cleaned.sql`) {
            file = `/backup/postgresql_${pg}_cleaned.sql`;
        }
        let log = `/tmp/psql_${pg}.log`;
        let rc = host::shell_run("export PGPASSWORD=\"${"+pg+"_password}\";psql "+args+" < "+file+" 2>"+log+"; rc=$?; cat "+log+" >&2; exit $rc");
        if rc != 0 {
            throw `psql failed for ${pg}`;
        }
        let n = 0;
        let out = host::file_read(log);
        for line in out.split("\n") {
            if line.contains("ERROR:") {
                n += 1;
            }
        }
        if n > 0 {
            host::log_warn(`psql restore of ${pg} reported ${n} SQL error(s), the restore may be partial`);
        }
    }
    import_run("restore_postgresql_post", context);
}
