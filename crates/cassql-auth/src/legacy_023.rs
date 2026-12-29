//! Regras de GRANT/DENY/REVOKE da 0.2.3, para as entradas do log Raft no formato antigo.
//! Durante a atualização de um cluster, nós 0.2.3 e atuais aplicam (e reaplicam) as mesmas
//! entradas e precisam gravar as mesmas permissões.
//! Pode sair quando não houver mais atualização direta da 0.2.3.

use super::*;

/// Verdadeiro ao aplicar uma entrada Raft no formato antigo.
pub(crate) fn ativo() -> bool {
    det::is_active() && !det::is_raft_sql_v2()
}

impl AuthManager {
    pub(crate) fn can_grant_023(&self, guard: &AuthState, caller: &Caller, db_key: &str, spec: &PermSpec) -> bool {
        let Some(ctx) = guard.resolve_ctx(caller, db_key) else {
            return false;
        };
        if ctx.sysadmin || ctx.dbo {
            return true;
        }
        let dbs = guard.db_view(db_key);
        let target = spec.object.clone();
        let object = target.as_deref().unwrap_or("");
        let (schema, name) = match spec.class {
            PermClass::Object => object.split_once('.').unwrap_or(("dbo", object)),
            PermClass::Schema => (object, ""),
            _ => ("", ""),
        };
        if matches!(AuthState::verdict(&dbs, &ctx, schema, name, spec.permission, &spec.columns), Verdict::Denied) {
            return false;
        }
        if ctx.control || ctx.effective.contains("db_securityadmin") { return true; }
        dbs.permissions.iter().any(|p| {
            p.state == PermissionState::GrantWithGrantOption
                && ctx.effective.contains(&p.grantee)
                && p.permission.covers(spec.permission)
                && p.class == spec.class
                && (p.object == target
                    || (p.class == PermClass::Object && object_matches(&p.object, &target))
                    || (p.class == PermClass::Database))
                // A opção de concessão por coluna não autoriza conceder a tabela inteira.
                && (!p.col_scoped || (!spec.columns.is_empty()
                    && spec.columns.iter().all(|col| p.columns.contains(&col.to_ascii_lowercase()))))
        })
    }

    pub(crate) fn change_permission_023(&self, guard: &mut AuthState, caller: &Caller, db_key: &str, grantee: &str, spec: &PermSpec,
        (verb, grantor_as): (PermVerb, Option<&str>)) -> CasResult<&'static str> {
        let grantee_key = normalize_ident(grantee);
        // quem pode conceder?
        if !self.can_grant_023(guard, caller, db_key, spec) {
            let what = spec.object.clone().unwrap_or_else(|| db_key.to_string());
            return Err(if spec.class == PermClass::Database {
                sql_err(15247, "User does not have permission to perform this action.")
            } else {
                sql_err(15151, format!("Cannot find the object '{what}', because it does not exist or you do not have permission."))
            });
        }
        let grantor = grantor_as.map(normalize_ident).unwrap_or_else(|| {
            guard.resolve_ctx(caller, db_key).map(|ctx| ctx.user).unwrap_or_default()
        });
        let now = det::now_utc();
        // Recusa antes de criar o registro do banco em memória.
        if !guard.db_view(db_key).has_principal(&grantee_key) && grantee_key != "guest" {
            return Err(sql_err(15151, format!("Cannot find the user '{grantee}', because it does not exist or you do not have permission.")));
        }
        let dbs = guard.databases.entry(db_key.to_string()).or_insert_with(|| DatabaseSecurity::new_bootstrapped(now));
        dbs.ensure_builtin_roles(now);
        let cols: Vec<String> = spec.columns.iter().map(|c| c.to_ascii_lowercase()).collect();
        let same = |p: &PermissionEntry| {
            p.grantee == grantee_key
                && p.class == spec.class
                && p.object == spec.object
                && p.permission == spec.permission
        };
        match verb {
            PermVerb::Grant { .. } | PermVerb::Deny { .. } => {
                let st = match verb {
                    PermVerb::Grant { with_grant_option: true } => PermissionState::GrantWithGrantOption,
                    PermVerb::Grant { .. } => PermissionState::Grant,
                    _ => PermissionState::Deny,
                };
                // Escopo "objeto inteiro" e escopo por coluna sao entradas distintas.
                if cols.is_empty() {
                    dbs.permissions.retain(|p| !(same(p) && !p.col_scoped));
                } else {
                    // GRANT/DENY de uma coluna tira a coluna de entradas do estado oposto.
                    for p in dbs.permissions.iter_mut().filter(|p| same(p) && p.col_scoped && p.state != st) {
                        p.columns.retain(|c| !cols.contains(c));
                    }
                }
                let target = if cols.is_empty() {
                    None
                } else {
                    dbs.permissions.iter_mut().find(|p| same(p) && p.state == st && p.col_scoped)
                };
                match target {
                    Some(ex) => {
                        for c in &cols {
                            if !ex.columns.contains(c) {
                                ex.columns.push(c.clone());
                            }
                        }
                    }
                    None => dbs.permissions.push(PermissionEntry {
                        grantee: grantee_key.clone(),
                        object: spec.object.clone(),
                        permission: spec.permission,
                        state: st,
                        class: spec.class,
                        col_scoped: !cols.is_empty(),
                        columns: cols,
                        grantor,
                    }),
                }
            }
            PermVerb::Revoke { cascade, .. } => {
                if cols.is_empty() {
                    dbs.permissions.retain(|p| !(same(p) && !p.col_scoped));
                } else {
                    for p in dbs.permissions.iter_mut().filter(|p| same(p) && p.col_scoped) {
                        p.columns.retain(|c| !cols.contains(c));
                    }
                }
                if cascade {
                    dbs.permissions.retain(|p| {
                        !(p.grantor == grantee_key
                            && p.class == spec.class
                            && p.object == spec.object
                            && p.permission == spec.permission)
                    });
                }
            }
        }
        // entradas por coluna que ficaram sem nenhuma coluna somem
        dbs.permissions.retain(|p| !(p.col_scoped && p.columns.is_empty()));
        guard.grantors_normalized = false;
        Ok(verb.audit_action())
    }

    pub(crate) fn apply_server_permissions_023(&self, caller: &Caller, entries: &[(String, Permission)],
        object_login: Option<&str>, verb: PermVerb) -> CasResult<()> {
        if !self.has_server_permission(caller, Permission::ControlServer) {
            return Err(sql_err(15247, "User does not have permission to perform this action."));
        }
        let result = (|| {
            let mut guard = self.wr()?;
            for (grantee, _) in entries {
                let grantee_key = normalize_ident(grantee);
                if !guard.logins.contains_key(&grantee_key) && !guard.server_roles.contains_key(&grantee_key) {
                    return Err(sql_err(15151, format!("Cannot find the server principal '{grantee}', because it does not exist or you do not have permission.")));
                }
            }
            let obj = object_login.map(normalize_ident);
            let mut next = guard.clone();
            let mut events = Vec::with_capacity(entries.len());
            for (grantee, perm) in entries {
                let (grantee_key, permission) = (normalize_ident(grantee), *perm);
                next.server_permissions
                    .retain(|e| !(e.grantee == grantee_key && e.permission == permission && e.object == obj));
                let state = match verb {
                    PermVerb::Grant { with_grant_option: true } => Some(PermissionState::GrantWithGrantOption),
                    PermVerb::Grant { .. } => Some(PermissionState::Grant),
                    PermVerb::Deny { .. } => Some(PermissionState::Deny),
                    PermVerb::Revoke { .. } => None,
                };
                if let Some(state) = state {
                    next.server_permissions.push(ServerPermissionEntry {
                        grantee: grantee_key.clone(), permission, state, grantor: "sa".to_string(), object: obj.clone(),
                    });
                }
                events.push(AuditEvent::PermissionChange {
                    timestamp: det::now_utc(), database: "master".into(), grantee: grantee_key,
                    object: obj.clone(), permission, action: verb.audit_action().into(),
                });
            }
            self.queue_audit(&mut next, events.into_iter())?;
            self.persist_state_locked(&mut next)?;
            *guard = next;
            Ok(())
        })();
        self.export_pending();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GRANT: PermVerb = PermVerb::Grant { with_grant_option: false };
    const OPTION: PermVerb = PermVerb::Grant { with_grant_option: true };
    const DENY: PermVerb = PermVerb::Deny { cascade: false };
    const REVOKE: PermVerb = PermVerb::Revoke { cascade: false, grant_option_for: false };

    fn spec(permission: Permission, columns: &[&str]) -> PermSpec {
        PermSpec { class: PermClass::Object, object: Some("dbo.t".into()),
            columns: columns.iter().map(|c| c.to_string()).collect(), permission }
    }

    fn db(permission: Permission) -> PermSpec {
        PermSpec { class: PermClass::Database, object: None, columns: Vec::new(), permission }
    }

    /// Roda o mesmo cenário nos dois formatos: `true` = antigo.
    fn nos_dois(cenario: impl Fn(&AuthManager, bool)) {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        for antigo in [true, false] {
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("cassql_023_{}_{n}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            let m = AuthManager::open_with_sa_password(&dir, Some("SaPass!123")).unwrap();
            for login in ["u", "u2", "u3", "v", "l", "l2"] { m.create_login(login, "Abc12345", None).unwrap(); }
            for user in ["u", "u2", "u3", "v"] { m.create_user_ex("d", user, user, None).unwrap(); }
            m.create_role("d", "r").unwrap();
            let run = || cenario(&m, antigo);
            det::scope(det::DetSeed::fresh(), || if antigo { run() } else { det::raft_sql_v2_scope(1, run) });
            let _ = fs::remove_dir_all(&dir);
        }
    }

    fn como(m: &AuthManager, login: &str, to: &str, spec: PermSpec, verb: PermVerb) -> CasResult<()> {
        m.apply_permissions(&Caller::login(login), "d", &[(to.into(), spec)], verb, None)
    }

    #[track_caller]
    fn sa(m: &AuthManager, to: &str, spec: PermSpec, verb: PermVerb) {
        como(m, "sa", to, spec, verb).unwrap();
    }

    fn linhas(m: &AuthManager, to: &str) -> Vec<(PermissionState, Vec<String>, String)> {
        m.rd().unwrap().databases["d"].permissions.iter().filter(|p| p.grantee == to)
            .map(|p| (p.state, p.columns.clone(), p.grantor.clone())).collect()
    }

    fn servidor(m: &AuthManager, login: &str, to: &str, verb: PermVerb) -> CasResult<()> {
        m.apply_server_permission(&Caller::login(login), to, Permission::ViewServerState, None, verb)
    }

    fn servidor_linhas(m: &AuthManager, to: &str) -> Vec<PermissionState> {
        m.rd().unwrap().server_permissions.iter().filter(|p| p.grantee == to).map(|p| p.state).collect()
    }

    fn numero(r: CasResult<()>) -> Option<i32> {
        match r {
            Ok(()) => None,
            Err(CasError::Sql { number, .. }) => Some(number),
            Err(e) => panic!("{e:?}"),
        }
    }

    #[test]
    fn banco_escopo_de_concedente_e_coluna() {
        use Permission::Select;
        // 1
        nos_dois(|m, antigo| {
            sa(m, "u2", spec(Select, &[]), OPTION);
            como(m, "u2", "u3", spec(Select, &[]), GRANT).unwrap();
            sa(m, "u3", spec(Select, &[]), REVOKE);
            assert_eq!(linhas(m, "u3").len(), usize::from(!antigo));
        });
        // 2
        nos_dois(|m, antigo| {
            sa(m, "u", spec(Select, &["id"]), GRANT);
            sa(m, "u", spec(Select, &[]), REVOKE);
            assert_eq!(linhas(m, "u").len(), usize::from(antigo));
        });
        // 3
        nos_dois(|m, antigo| {
            sa(m, "u", spec(Select, &["id"]), DENY);
            sa(m, "u", spec(Select, &[]), GRANT);
            assert_eq!(linhas(m, "u").iter().any(|p| p.0 == PermissionState::Deny), antigo);
        });
        // 4
        nos_dois(|m, antigo| {
            sa(m, "u", spec(Select, &[]), GRANT);
            sa(m, "u", spec(Select, &["id"]), REVOKE);
            assert_eq!(linhas(m, "u").iter().any(|p| p.0 == PermissionState::Revoke), !antigo);
        });
    }

    #[test]
    fn banco_opcao_de_concessao_e_concedente() {
        use Permission::{CreateTable, Select};
        // 5
        for verb in [REVOKE, DENY] {
            nos_dois(|m, antigo| {
                sa(m, "u", spec(Select, &[]), OPTION);
                assert_eq!(numero(como(m, "sa", "u", spec(Select, &[]), verb)), (!antigo).then_some(4611));
            });
        }
        // 6
        nos_dois(|m, antigo| {
            sa(m, "u", spec(Select, &[]), OPTION);
            sa(m, "u", spec(Select, &[]), GRANT);
            let esperado = if antigo { PermissionState::Grant } else { PermissionState::GrantWithGrantOption };
            assert_eq!(linhas(m, "u")[0].0, esperado);
        });
        // 7
        nos_dois(|m, antigo| {
            m.add_role_member("d", "r", "u").unwrap();
            sa(m, "r", spec(Select, &[]), OPTION);
            assert_eq!(numero(como(m, "u", "v", spec(Select, &[]), GRANT)), (!antigo).then_some(4618));
            if antigo { assert_eq!(linhas(m, "v")[0].2, "u"); }
        });
        // 8
        nos_dois(|m, antigo| {
            m.add_role_member("d", "db_securityadmin", "u").unwrap();
            sa(m, "u", db(CreateTable), DENY);
            assert_eq!(como(m, "u", "v", db(CreateTable), GRANT).is_err(), antigo);
        });
        // 9
        nos_dois(|m, antigo| {
            m.add_role_member("d", "db_securityadmin", "u").unwrap();
            sa(m, "u", spec(Select, &[]), GRANT);
            como(m, "u", "v", spec(Select, &[]), GRANT).unwrap();
            assert_eq!(linhas(m, "v")[0].2, if antigo { "u" } else { "" });
        });
        nos_dois(|m, antigo| {
            m.add_role_member("d", "db_securityadmin", "u").unwrap();
            assert_eq!(como(m, "u", "v", db(Permission::Connect), GRANT).is_err(), antigo);
        });
        nos_dois(|m, _| {
            m.add_role_member("d", "db_securityadmin", "u").unwrap();
            m.add_role_member("d", "db_ddladmin", "u").unwrap();
            como(m, "u", "v", db(Permission::Alter), GRANT).unwrap();
        });
    }

    #[test]
    fn principais_de_banco() {
        use Permission::Select;
        let concede = |m: &AuthManager| {
            sa(m, "u2", spec(Select, &[]), OPTION);
            como(m, "u2", "u3", spec(Select, &[]), GRANT).unwrap();
        };
        // 10
        nos_dois(|m, antigo| {
            concede(m);
            assert_eq!(numero(m.drop_user("d", "u2")), (!antigo).then_some(15284));
        });
        // 12
        for amplo in [Permission::Alter, Permission::All] {
            nos_dois(|m, antigo| {
                sa(m, "u", db(amplo), GRANT);
                for usuarios in [true, false] {
                    assert_eq!(m.can_manage_principals(&Caller::login("u"), "d", usuarios), !antigo);
                }
            });
        }
        // 18
        nos_dois(|m, antigo| {
            concede(m);
            m.alter_user("d", "u2", Some("novo"), None, None).unwrap();
            assert_eq!(linhas(m, "u3")[0].2, if antigo { "u2" } else { "novo" });
        });
        nos_dois(|m, antigo| {
            sa(m, "r", spec(Select, &[]), OPTION);
            m.add_role_member("d", "r", "u").unwrap();
            m.apply_permissions(&Caller::login("u"), "d", &[("v".into(), spec(Select, &[]))], GRANT, Some("r")).unwrap();
            m.rename_role("d", "r", "r2").unwrap();
            assert_eq!(linhas(m, "v")[0].2, if antigo { "r" } else { "r2" });
        });
    }

    #[test]
    fn servidor_regras() {
        // 13
        nos_dois(|m, antigo| {
            servidor(m, "sa", "l", OPTION).unwrap();
            assert_eq!(numero(servidor(m, "l", "l2", GRANT)), antigo.then_some(15247));
        });
        // 14
        nos_dois(|m, antigo| {
            servidor(m, "sa", "l", OPTION).unwrap();
            assert_eq!(numero(servidor(m, "sa", "l", REVOKE)), (!antigo).then_some(4611));
        });
        // 15
        nos_dois(|m, antigo| {
            servidor(m, "sa", "l", OPTION).unwrap();
            servidor(m, "sa", "l", GRANT).unwrap();
            let esperado = if antigo { PermissionState::Grant } else { PermissionState::GrantWithGrantOption };
            assert_eq!(servidor_linhas(m, "l"), [esperado]);
        });
        // 16
        nos_dois(|m, antigo| {
            servidor(m, "sa", "l", OPTION).unwrap();
            // A delegação só existe nas regras atuais: é gravada fora do formato antigo.
            det::raft_sql_v2_scope(1, || servidor(m, "l", "l2", GRANT)).unwrap();
            servidor(m, "sa", "l2", REVOKE).unwrap();
            assert_eq!(servidor_linhas(m, "l2").len(), usize::from(!antigo));
        });
    }
}
