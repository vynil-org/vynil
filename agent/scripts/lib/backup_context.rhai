// create a run context for backup/restore pod in from the preparation of the "run" function bellow
fn from_args(context) {
    context["deployment_list"] = host::get_env("DEPLOYMENT_LIST").split(" ").filter(|x| x!="");
    context["statefulset_list"] = host::get_env("STATEFULSET_LIST").split(" ").filter(|x| x!="");
    context["secret_list"] = host::get_env("SECRET_LIST").split(" ").filter(|x| x!="");
    context["pg_list"] = host::get_env("PG_LIST").split(" ").filter(|x| x!="");
    context["mysql_list"] = host::get_env("MYSQL_LIST").split(" ").filter(|x| x!="");
    context["mongo_list"] = host::get_env("MONGO_LIST").split(" ").filter(|x| x!="");
    context["redis_list"] = host::get_env("REDIS_LIST").split(" ").filter(|x| x!="");
    context["restic_tags"] = host::get_env("RESTIC_TAGS");
    context["snapshot"] = host::get_env("RESTIC_SNAPSHOT");
    context["max_dayly"] = host::get_env("RESTIC_MAX_DAYLY");
    if context["max_dayly"] == "" {context["max_dayly"] = "7";}
    context["max_weekly"] = host::get_env("RESTIC_MAX_WEEKLY");
    if context["max_weekly"] == "" {context["max_weekly"] = "5";}
    context["max_monthly"] = host::get_env("RESTIC_MAX_MONTHLY");
    if context["max_monthly"] == "" {context["max_monthly"] = "12";}
    context["max_yearly"] = host::get_env("RESTIC_MAX_YEARLY");
    if context["max_yearly"] == "" {context["max_yearly"] = "4";}
    // Retention runs unless the backup-settings Secret explicitly refuses it (#349).
    context["prune"] = host::get_env("RESTIC_PRUNE") != "false";
    context["namespace"] = host::get_env("NAMESPACE");
    try {
        context["scale_target"] = parse_int(host::get_env("SCALE_TARGET"));
    } catch {
        context["scale_target"] = 1;
    }
    let sub_path  = host::get_env("SUB_PATH");
    let base_path = host::get_env("BASE_REPO_URL");
    sub_path.replace("/"," ");
    sub_path.trim();
    sub_path.replace(" ","/");
    base_path.replace("/"," ");
    base_path.trim();
    base_path.replace(" ","/");
    context["sub_path"] = sub_path;
    context["base_path"] = base_path;
    context["s3_url"] = `s3:${base_path}/${sub_path}`;
    context["restic_args"] = "";
    if host::get_env("INSECURE_TLS") == "true" {
        context["restic_args"] += " --insecure-tls";
    }
    // #206: the shell prefix every `rustic` command carries — the repository and its rclone
    // backend declared inline, so nothing new is asked of the `backup-settings` Secret. The
    // repository designates the same S3 object as `s3_url`; no secret is ever interpolated,
    // they travel through the Pod environment.
    let scheme = "https";
    let rest = base_path;
    let sep = base_path.index_of("://");
    if sep >= 0 {
        scheme = base_path[..sep];
        let after = sep + 3;
        rest = base_path[after..];
    }
    let authority = rest;
    let repo_path = "";
    let slash = rest.index_of("/");
    if slash >= 0 {
        authority = rest[..slash];
        let after = slash + 1;
        repo_path = rest[after..];
    }
    let chemin = repo_path;
    if sub_path != "" {
        if chemin != "" {
            chemin = `${chemin}/${sub_path}`;
        } else {
            chemin = sub_path;
        }
    }
    context["rustic_env"] = `export RUSTIC_REPOSITORY='rclone:backup:${chemin}' RUSTIC_PASSWORD="$RESTIC_PASSWORD" RCLONE_CONFIG=/dev/null RCLONE_CONFIG_BACKUP_TYPE=s3 RCLONE_CONFIG_BACKUP_PROVIDER=Other RCLONE_CONFIG_BACKUP_ENV_AUTH=true RCLONE_CONFIG_BACKUP_ENDPOINT='${scheme}://${authority}' RCLONE_CONFIG_BACKUP_REGION="$AWS_DEFAULT_REGION" RCLONE_CONFIG_BACKUP_NO_CHECK_BUCKET=true MALLOC_ARENA_MAX=1`;
    if host::get_env("INSECURE_TLS") == "true" {
        context["rustic_env"] += " RCLONE_NO_CHECK_CERTIFICATE=true";
    }
    context["rustic_env"] += ";";
    context
}

// Extra pod metadata of section `key` of agent.yaml `backup` (#366): every value is a Handlebars
// template rendered with the instance context; reserved keys are dropped before rendering.
fn pod_metadata(backup, key, reserved, context) {
    let result = #{};
    if type_of(backup) != "map" || backup[key] == () {
        return result;
    }
    if type_of(backup[key]) != "map" {
        host::log_warn(`agent.yaml: backup.${key} is not a map, ignored`);
        return result;
    }
    let hbs = new_hbs();
    for name in backup[key].keys() {
        if reserved.index_of(name) >= 0 {
            continue;
        }
        let value = "";
        try {
            value = hbs.render_from(`${backup[key][name]}`, context);
        } catch (e) {
            throw `agent.yaml: backup.${key} "${name}": ${e}`;
        }
        if value != "" {
            result[name] = value;
        }
    }
    result
}

fn run(instance, context, use_init_from) {
    let secret_name = "backup-settings";
    let sub_path = `${context.instance.namespace}/${context.instance.appslug}`;
    if use_init_from {
        if instance.spec.initFrom.secretName != () {
            secret_name = instance.spec.initFrom.secretName;
        }
        if instance.spec.initFrom.subPath != () {
            sub_path = instance.spec.initFrom.subPath;
        }
    }
    context["volumes"] = [#{
        name: "empty-dir",
        emptyDir: #{}
    }];
    context["mounts"] = [#{
        name: "empty-dir",
        mountPath: `/backup`
    }];
    context["envs_from"] = [#{
        secretRef: #{
            name: secret_name
        }
    }];
    let restic_tags = `namespace:${context.instance.namespace},instance:${context.instance.name},component:${context.instance["package"].name},version:${context.instance.requested}`;
    if context.instance["package"].type == "tenant" {
        restic_tags += `,tenant:${context.tenant.name}`;
    }
    context["envs"] = [#{
        name: "RESTIC_TAGS",
        value: restic_tags
    }, #{
        name: "RESTIC_HOST",
        value: context.instance.appslug
    }, #{
        name: "GOMAXPROCS",
        value: "2"
    }, #{
        name: "GOMEMLIMIT",
        value: "1560MiB"
    }, #{
        name: "GOGC",
        value: "50"
    }, #{
        name: "AGENT_IMAGE",
        value: context.agent_image
    }, #{
        name: "SCALE_TARGET",
        value: if context.namespace.ha { "2" } else { "1" }
    }, #{
        name: "VYNIL_NAMESPACE",
        value: context.cluster.vynil_namespace
    }, #{
        name: "INSTANCE",
        value: context.instance.name
    }, #{
        name: "TAG",
        value: context.instance.requested
    }, #{
        name: "SUB_PATH",
        value: sub_path
    }, #{
        name: "APPSLUG",
        value: context.instance.appslug
    }, #{
        name: "NAMESPACE",
        valueFrom: #{
            fieldRef: #{
                apiVersion: "v1",
                fieldPath: "metadata.namespace"
            }
        }
    }, #{
        name: "POD_NAME",
        valueFrom: #{
            fieldRef: #{
                apiVersion: "v1",
                fieldPath: "metadata.name"
            }
        }
    }];
    if use_init_from {
        context["envs"] += #{
            name: "RESTIC_SNAPSHOT",
            value: instance.spec.initFrom.snapshot
        };
    }
    context["files"] = [];
    if host::is_dir(`${context.package_dir}/scripts`) {
        for f in host::read_dir(`${context.package_dir}/scripts`) {
            let base = core::basename(f);
            if base.starts_with("restore") || base.starts_with("backup") || base.starts_with("maintenance") {
                context["files"] += #{
                    name: base,
                    content: host::file_read(f)
                };
            }
        }
    }
    context["has_files"] = context["files"].len() > 0;
    if context["has_files"] {
        context["volumes"] += #{
            name: "backups-scripts",
            configMap: #{
                defaultMode: 493,
                name: `${context.instance.appslug}-backups-scripts`
            }
        };
        context["mounts"] += #{
            name: "backups-scripts",
            mountPath: "/package/scripts"
        };
    }
    context["schedule"] = `${context.namespace.maintenance_start_minut} ${context.namespace.maintenance_start_hour} * * *`;
    context["service_account"] = `${context.instance.appslug}-backup`;
    context["backup_affinity"] = context.instance["package"].backup_affinity;
    let pgs = [];
    let mysqls = [];
    let mongos = [];
    let redises = [];
    let secrets = [];
    for v in instance.status.vitals {
        let name = v.name;
        name.replace(context.instance.appslug,"");
        name.replace("-"," ");
        name.trim();
        name.replace(" ","-");
        if v.kind == "PersistentVolumeClaim" {
            if name.is_empty() {
                name = "data";
            }
            context["volumes"] += #{
                name: name,
                persistentVolumeClaim: #{
                    claimName: v.name
                }
            };
            context["mounts"] += #{
                name: name,
                mountPath: `/backup/${name}`
            };
        } else if v.kind == "Secret" {
            if name.is_empty() {
                name = "secret";
            }
            secrets += name;
            if ! use_init_from {
                context["volumes"] += #{
                    name: name,
                    secret: #{
                        secretName: v.name
                    }
                };
                context["mounts"] += #{
                    name: name,
                    mountPath: `/secrets/${name}`
                };
            }
            context["envs"] += #{
                name: `secret_${name}_target`,
                value: v.name
            };
        } else if v.kind == "Cluster" {
            if name.is_empty() {
                name = "postgres";
            }
            // Nom d'env des moteurs de base : sans `-` ni `.`, pour être expansé par le shell
            // (#368). Les valeurs, elles, gardent le nom brut du vital.
            let env_name = `${name}`;
            env_name.replace("-", "_");
            env_name.replace(".", "_");
            pgs += env_name;
            let lst = k8s::resource("Secret", context.instance.namespace).list_meta().items;
            let secret = `${v.name}-app`;
            if lst.filter(|s| s.metadata.name == `${v.name}-superuser`).len() > 0 {
                secret = `${v.name}-superuser`;
            }
            for i in ["host", "username", "password", "dbname"] {
                context["envs"] += #{
                    name: `${env_name}_${i}`,
                    valueFrom: #{
                        secretKeyRef: #{
                            name: secret,
                            key: i
                        }
                    }
                };
            }
        } else if v.kind == "MariaDB" {
            if name.is_empty() {
                name = "mariadb";
            }
            let env_name = `${name}`;
            env_name.replace("-", "_");
            env_name.replace(".", "_");
            try {
                let mariadb = k8s::resource("MariaDB", context.instance.namespace).get(v.name);
                let sname = mariadb.spec?.rootPasswordSecretKeyRef?.name;
                let username = mariadb.spec?.username;
                let upass = mariadb.spec?.passwordSecretKeyRef?.name;
                let dbname = mariadb.spec?.database;
                if sname != () {
                    mysqls += env_name;
                    context["envs"] += #{
                        name: `${env_name}_username`,
                        value: "root"
                    };
                    context["envs"] += #{
                        name: `${env_name}_password`,
                        valueFrom: #{
                            secretKeyRef: #{
                                name: sname,
                                key: mariadb.spec?.rootPasswordSecretKeyRef?.key ?? "password"
                            }
                        }
                    };
                    context["envs"] += #{
                        name: `${env_name}_host`,
                        value: `${v.name}.${context.instance.namespace}.svc`
                    };
                    context["envs"] += #{
                        name: `${env_name}_dbname`,
                        value: dbname ?? "*"
                    };
                } else if upass != () && username != () && dbname != () {
                    mysqls += env_name;
                    context["envs"] += #{
                        name: `${env_name}_username`,
                        value: username
                    };
                    context["envs"] += #{
                        name: `${env_name}_password`,
                        valueFrom: #{
                            secretKeyRef: #{
                                name: upass,
                                key: mariadb.spec?.passwordSecretKeyRef?.key ?? "password"
                            }
                        }
                    };
                    context["envs"] += #{
                        name: `${env_name}_host`,
                        value: `${v.name}.${context.instance.namespace}.svc`
                    };
                    context["envs"] += #{
                        name: `${env_name}_dbname`,
                        value: dbname
                    };
                }
            } catch (e) {
                switch type_of(e) {
                    "string" => host::log_warn(e),
                    _ => host::log_warn(core::json_encode(e))
                }
            }
        } else if v.kind == "NdbCluster" {
            if name.is_empty() {
                name = "ndb";
            }
            let env_name = `${name}`;
            env_name.replace("-", "_");
            env_name.replace(".", "_");
            try {
                let ndb = k8s::resource("NdbCluster", context.instance.namespace).get(v.name);
                let sname = ndb.spec?.mysqlNode?.rootPasswordSecretName;
                if sname != () {
                    mysqls += env_name;
                    for i in ["username", "password"] {
                        context["envs"] += #{
                            name: `${env_name}_${i}`,
                            valueFrom: #{
                                secretKeyRef: #{
                                    name: sname,
                                    key: i
                                }
                            }
                        };
                    }
                    context["envs"] += #{
                        name: `${env_name}_host`,
                        value: `${v.name}-mysqld.${context.instance.namespace}.svc`
                    };
                    context["envs"] += #{
                        name: `${env_name}_dbname`,
                        value: "*"
                    };
                }
            } catch (e) {
                switch type_of(e) {
                    "string" => host::log_warn(e),
                    _ => host::log_warn(core::json_encode(e))
                }
            }
        } else if v.kind == "MongoDBCommunity" {
            if name.is_empty() {
                name = "mongodb";
            }
            let env_name = `${name}`;
            env_name.replace("-", "_");
            env_name.replace(".", "_");
            try {
                let mongodb = k8s::resource("MongoDBCommunity", context.instance.namespace).get(v.name);
                let users = mongodb.spec?.users;
                if users != () && users.len() > 0 {
                    let conn_secret = users[0].connectionStringSecretName;
                    mongos += env_name;
                    context["envs"] += #{
                        name: `${env_name}_username`,
                        valueFrom: #{
                            secretKeyRef: #{
                                name: conn_secret,
                                key: "username"
                            }
                        }
                    };
                    context["envs"] += #{
                        name: `${env_name}_password`,
                        valueFrom: #{
                            secretKeyRef: #{
                                name: conn_secret,
                                key: "password"
                            }
                        }
                    };
                    context["envs"] += #{
                        name: `${env_name}_host`,
                        value: `${v.name}-svc.${context.instance.namespace}.svc`
                    };
                    context["envs"] += #{
                        name: `${env_name}_replicaset`,
                        value: v.name
                    };
                    context["envs"] += #{
                        name: `${env_name}_dbname`,
                        value: "*"
                    };
                }
            } catch (e) {
                switch type_of(e) {
                    "string" => host::log_warn(e),
                    _ => host::log_warn(core::json_encode(e))
                }
            }
        } else if v.kind == "Dragonfly" {
            if name.is_empty() {
                name = "dragonfly";
            }
            try {
                let df = k8s::resource("Dragonfly", context.instance.namespace).get(v.name);
                let sname = df.spec?.authentication?.passwordFromSecret?.name;
                let skey  = df.spec?.authentication?.passwordFromSecret?.key ?? "password";
                if sname != () {
                    redises += name;
                    context["envs"] += #{
                        name: `${name}_password`,
                        valueFrom: #{
                            secretKeyRef: #{
                                name: sname,
                                key: skey
                            }
                        }
                    };
                    context["envs"] += #{
                        name: `${name}_host`,
                        value: `${v.name}.${context.instance.namespace}.svc`
                    };
                    context["envs"] += #{
                        name: `${name}_kind`,
                        value: "Dragonfly"
                    };
                    context["envs"] += #{
                        name: `${name}_sts`,
                        value: v.name
                    };
                }
            } catch (e) {
                switch type_of(e) {
                    "string" => host::log_warn(e),
                    _ => host::log_warn(core::json_encode(e))
                }
            }
        } else if v.kind == "RedisCluster" {
            if name.is_empty() {
                name = "redis";
            }
            try {
                let rc = k8s::resource("RedisCluster", context.instance.namespace).get(v.name);
                let sname = rc.spec?.kubernetesConfig?.redisSecret?.name;
                let skey  = rc.spec?.kubernetesConfig?.redisSecret?.key ?? "password";
                if sname != () {
                    redises += name;
                    context["envs"] += #{
                        name: `${name}_password`,
                        valueFrom: #{
                            secretKeyRef: #{
                                name: sname,
                                key: skey
                            }
                        }
                    };
                    context["envs"] += #{
                        name: `${name}_host`,
                        value: `${v.name}-leader.${context.instance.namespace}.svc`
                    };
                    context["envs"] += #{
                        name: `${name}_kind`,
                        value: "RedisCluster"
                    };
                    context["envs"] += #{
                        name: `${name}_sts`,
                        value: `${v.name}-leader`
                    };
                }
            } catch (e) {
                switch type_of(e) {
                    "string" => host::log_warn(e),
                    _ => host::log_warn(core::json_encode(e))
                }
            }
        } else if v.kind == "RedisSentinel" {
            if name.is_empty() {
                name = "redis";
            }
            try {
                let rs = k8s::resource("RedisSentinel", context.instance.namespace).get(v.name);
                let sname = rs.spec?.kubernetesConfig?.redisSecret?.name;
                let skey  = rs.spec?.kubernetesConfig?.redisSecret?.key ?? "password";
                if sname != () {
                    redises += name;
                    context["envs"] += #{
                        name: `${name}_password`,
                        valueFrom: #{
                            secretKeyRef: #{
                                name: sname,
                                key: skey
                            }
                        }
                    };
                    context["envs"] += #{
                        name: `${name}_host`,
                        value: `${v.name}-master.${context.instance.namespace}.svc`
                    };
                    context["envs"] += #{
                        name: `${name}_kind`,
                        value: "RedisSentinel"
                    };
                    context["envs"] += #{
                        name: `${name}_sts`,
                        value: `${v.name}-master`
                    };
                }
            } catch (e) {
                switch type_of(e) {
                    "string" => host::log_warn(e),
                    _ => host::log_warn(core::json_encode(e))
                }
            }
        } else {
            host::log_warn(`vital ${v.kind} "${v.name}" is not backed up: unsupported kind`);
        }
    }
    let deploy = [];
    let sts = [];
    if instance.status.scalables != () {
        for s in instance.status.scalables {
            if s.kind == "Deployment" {
                deploy += s.name;
            } else if s.kind == "StatefulSet" {
                sts += s.name;
            }
        }
    }
    if deploy.len() > 0 {
        context["envs"] += #{
            name: `DEPLOYMENT_LIST`,
            value: deploy.reduce(|sum, v| if sum.type_of() == "()" { v } else { `${sum} ${v}` })
        };
    }
    if sts.len() > 0 {
        context["envs"] += #{
            name: `STATEFULSET_LIST`,
            value: sts.reduce(|sum, v| if sum.type_of() == "()" { v } else { `${sum} ${v}` })
        };
    }
    if pgs.len() > 0 {
        context["envs"] += #{
            name: `PG_LIST`,
            value: pgs.reduce(|sum, v| if sum.type_of() == "()" { v } else { `${sum} ${v}` })
        };
    }
    if mysqls.len() > 0 {
        context["envs"] += #{
            name: `MYSQL_LIST`,
            value: mysqls.reduce(|sum, v| if sum.type_of() == "()" { v } else { `${sum} ${v}` })
        };
    }
    if mongos.len() > 0 {
        context["envs"] += #{
            name: `MONGO_LIST`,
            value: mongos.reduce(|sum, v| if sum.type_of() == "()" { v } else { `${sum} ${v}` })
        };
    }
    if redises.len() > 0 {
        context["envs"] += #{
            name: `REDIS_LIST`,
            value: redises.reduce(|sum, v| if sum.type_of() == "()" { v } else { `${sum} ${v}` })
        };
    }
    if secrets.len() > 0 {
        context["envs"] += #{
            name: `SECRET_LIST`,
            value: secrets.reduce(|sum, v| if sum.type_of() == "()" { v } else { `${sum} ${v}` })
        };
    }
    let backup = context.cluster.backup;
    if backup != () && type_of(backup) != "map" {
        host::log_warn("agent.yaml: backup is not a map, ignored");
    }
    let reserved_annotations = [
        "mayfly.cloud.namecheap.com/expire",
        "cluster-autoscaler.kubernetes.io/safe-to-evict-local-volumes"
    ];
    let reserved_labels = ["app.kubernetes.io/component"];
    if type_of(context.instance.selector) == "map" {
        reserved_labels += context.instance.selector.keys();
    }
    // Both maps are rendered before either is set, so no value can read the other.
    let annotations = pod_metadata(backup, "podAnnotations", reserved_annotations, context);
    let labels = pod_metadata(backup, "podLabels", reserved_labels, context);
    context["pod_annotations"] = annotations;
    context["pod_labels"] = labels;
    context
}
