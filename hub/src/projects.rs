//! First-class Project registry (personal & group-shared repos, base branches, and verify commands).
use crate::{
    auth::AuthUser,
    config::{now_unix, truncate_bytes},
    db::record_audit,
    denied, invalid, Error, Hub, Result,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

#[derive(Clone, Debug, Serialize)]
pub struct ProjectView {
    pub id: String,
    pub owner_id: String,
    pub scope: String,
    pub name: String,
    pub node_id: String,
    pub repo_path: String,
    pub base_branch: String,
    pub verify_cmd: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveProjectInput {
    pub name: String,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub node_id: Option<String>,
    pub repo_path: String,
    #[serde(default)]
    pub base_branch: Option<String>,
    #[serde(default)]
    pub verify_cmd: Option<String>,
}

pub fn normalize_project_name(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || trimmed
            .chars()
            .any(|c| c.is_control() || c == '/' || c == '\\')
    {
        return Err(invalid("project name must be 1..64 safe characters"));
    }
    Ok(trimmed.to_owned())
}

pub fn normalize_branch_name(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 120
        || trimmed.starts_with('-')
        || trimmed.contains("..")
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
    {
        return Err(invalid("invalid git branch name"));
    }
    Ok(trimmed.to_owned())
}

fn normalize_repo_path(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let bad = trimmed.is_empty()
        || trimmed.len() > 512
        || trimmed.chars().any(char::is_control)
        || trimmed.starts_with('~')
        || trimmed.split(['/', '\\']).any(|seg| seg == "..");
    (!bad)
        .then(|| trimmed.to_owned())
        .ok_or_else(|| invalid("repo_path must be 1..512 safe chars"))
}

const SHELL_META_OR_GLOB: &str = ";|&><`$(){}*?[]";

fn is_allowed_py_mod(m: &str) -> bool {
    "unittest pytest py_compile compileall mypy ruff flake8 black coverage"
        .split(' ')
        .any(|x| x == m)
}

fn is_forbidden_verify_flag(f: &str) -> bool {
    "-c -e --eval --input-type --import --loader --experimental-loader --script-shell --userconfig --globalconfig --prefix --config -exec -toolexec".split(' ').any(|x| x == f)
}

fn is_unsafe_rel_or_abs_arg(s: &str) -> bool {
    let b = s.as_bytes();
    s.starts_with(['~', '/', '\\'])
        || s.contains("~/")
        || s.contains("~\\")
        || s.ends_with('~')
        || s.contains("://")
        || (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
        || s.split(['/', '\\', '=', ':']).any(|seg| seg == "..")
}

fn has_unsafe_arg_path(arg: &str) -> bool {
    is_unsafe_rel_or_abs_arg(arg)
        || arg
            .split_once('=')
            .is_some_and(|(_, r)| !r.is_empty() && is_unsafe_rel_or_abs_arg(r))
        || arg
            .strip_prefix('-')
            .filter(|s| !s.starts_with('-'))
            .and_then(|s| s.chars().next().map(|c| &s[c.len_utf8()..]))
            .is_some_and(is_unsafe_rel_or_abs_arg)
}

fn is_python_bin(base: &str) -> bool {
    matches!(base, "python" | "python3")
        || base
            .strip_prefix("python3.")
            .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
}

fn parse_safe_verify_argv(raw: &str) -> Result<Vec<String>> {
    let (mut argv, mut cur, mut in_tok, mut quote) = (Vec::new(), String::new(), false, '\0');
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        match quote {
            '\0' => match ch {
                c if c.is_ascii_whitespace() => {
                    if in_tok {
                        argv.push(std::mem::take(&mut cur));
                        in_tok = false;
                    }
                }
                '\'' | '"' => {
                    quote = ch;
                    in_tok = true;
                }
                '\\' => {
                    let nx = chars
                        .next()
                        .ok_or_else(|| invalid("verify_cmd trailing escape"))?;
                    if SHELL_META_OR_GLOB.contains(nx) {
                        return Err(invalid(
                            "verify_cmd must not escape shell metacharacters or wildcards",
                        ));
                    }
                    cur.push(nx);
                    in_tok = true;
                }
                c if SHELL_META_OR_GLOB.contains(c) => {
                    return Err(invalid(
                        "verify_cmd must not contain shell operators, wildcards, redirection, or subshells",
                    ));
                }
                c => {
                    cur.push(c);
                    in_tok = true;
                }
            },
            '\'' => {
                if ch == '\'' {
                    quote = '\0';
                } else {
                    cur.push(ch);
                }
            }
            _ => match ch {
                '"' => quote = '\0',
                '`' | '$' => return Err(invalid("verify_cmd must not contain command expansion")),
                '\\' => {
                    let nx = chars
                        .next()
                        .ok_or_else(|| invalid("verify_cmd trailing escape"))?;
                    if matches!(nx, '`' | '$') {
                        return Err(invalid("verify_cmd must not contain command expansion"));
                    }
                    if !matches!(nx, '"' | '\\') {
                        cur.push('\\');
                    }
                    cur.push(nx);
                }
                c => cur.push(c),
            },
        }
    }
    if quote != '\0' {
        return Err(invalid("verify_cmd has unclosed quote"));
    }
    if in_tok {
        argv.push(cur);
    }
    if argv.is_empty() || argv.iter().any(|tok| tok.trim().is_empty()) {
        return Err(invalid(
            "verify_cmd must not be empty or contain empty arguments",
        ));
    }
    Ok(argv)
}

fn validate_verify_runner(exe: &str, args: &[String]) -> Result<()> {
    if exe.contains('/') || exe.contains('\\') {
        let rel = exe.strip_prefix("./").unwrap_or(exe);
        let ok = !exe.contains('\\')
            && rel.starts_with("scripts/")
            && (rel.ends_with(".py") || rel.ends_with(".mjs") || rel.ends_with(".js"));
        return ok
            .then_some(())
            .ok_or_else(|| invalid("verify_cmd path executable must be ./scripts/*.{py,mjs,js}"));
    }
    let base = exe.to_ascii_lowercase();
    if is_python_bin(&base) {
        let mut idx = 0usize;
        while idx < args.len() {
            let a = args[idx].as_str();
            if let Some(rest) = a.strip_prefix("-m") {
                let m = if rest.is_empty() {
                    args.get(idx + 1).map_or("", String::as_str)
                } else {
                    rest
                };
                return is_allowed_py_mod(m)
                    .then_some(())
                    .ok_or_else(|| invalid("python -m module is not in verify allowlist"));
            }
            if let Some(short) = a.strip_prefix('-') {
                if short.is_empty() || (!short.starts_with('-') && short.contains('c')) {
                    return Err(invalid("verify_cmd cannot use inline python -c or stdin"));
                }
                idx += 1;
                continue;
            }
            return a
                .ends_with(".py")
                .then_some(())
                .ok_or_else(|| invalid("python verify_cmd target must be a .py script"));
        }
        return Err(invalid("python verify_cmd requires a script or -m module"));
    }
    let sub = args.first().map_or("", String::as_str);
    match base.as_str() {
        "pytest" => Ok(()),
        "cargo" if matches!(sub, "test" | "check" | "clippy" | "fmt" | "bench" | "nextest") => Ok(()),
        "npm" if sub == "test" || (sub == "run" && args.get(1).is_some_and(|s| !s.is_empty() && !s.starts_with('-'))) => Ok(()),
        "go" if matches!(sub, "test" | "vet") => Ok(()),
        "node" => {
            let mut has_script = false;
            for a in args {
                if let Some(short) = a.strip_prefix('-') {
                    let bad = matches!(a.as_str(), "-" | "-e" | "-p" | "-r" | "--print" | "--require")
                        || a.starts_with("--print=")
                        || a.starts_with("--require=")
                        || a.starts_with("--inspect")
                        || (!short.starts_with('-') && short.chars().any(|c| matches!(c, 'e' | 'p' | 'r')));
                    if bad {
                        return Err(invalid("node verify_cmd cannot use eval/print/require/stdin flags"));
                    }
                } else if !has_script {
                    if !(a.ends_with(".js") || a.ends_with(".mjs") || a.ends_with(".cjs")) {
                        return Err(invalid("node verify_cmd target must be a .js/.mjs/.cjs file"));
                    }
                    has_script = true;
                }
            }
            has_script.then_some(()).ok_or_else(|| invalid("node verify_cmd requires a script file"))
        }
        _ => Err(invalid(
            "verify_cmd must use an allowlisted runner (python3, pytest, cargo, npm, node, go, or ./scripts/*.py)",
        )),
    }
}

pub fn normalize_verify_cmd(raw: Option<&str>) -> Result<String> {
    let trimmed = raw.unwrap_or("").trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.len() > 512 || trimmed.chars().any(char::is_control) {
        return Err(invalid("verify_cmd must be <=512 non-control characters"));
    }
    if trimmed.eq_ignore_ascii_case("auto") {
        return Ok("auto".to_owned());
    }
    let argv = parse_safe_verify_argv(trimmed)?;
    let exe = argv[0].trim();
    if exe.is_empty()
        || exe.starts_with('-')
        || exe.starts_with('@')
        || is_unsafe_rel_or_abs_arg(exe)
    {
        return Err(invalid(
            "verify_cmd executable must be a safe workspace-scoped command",
        ));
    }
    for arg in &argv[1..] {
        let flag_key = arg.split_once('=').map_or(arg.as_str(), |(k, _)| k);
        if arg.starts_with('@') || is_forbidden_verify_flag(flag_key) {
            return Err(invalid(
                "verify_cmd cannot use inline code evaluation, config override, or wrapper flags",
            ));
        }
        if has_unsafe_arg_path(arg) {
            return Err(invalid(
                "verify_cmd arguments must stay within workspace-relative paths",
            ));
        }
    }
    validate_verify_runner(exe, &argv[1..])?;
    Ok(trimmed.to_owned())
}

fn project_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ProjectView> {
    Ok(ProjectView {
        id: r.get(0)?,
        owner_id: r.get(1)?,
        scope: r.get(2)?,
        name: r.get(3)?,
        node_id: r.get(4)?,
        repo_path: r.get(5)?,
        base_branch: r.get(6)?,
        verify_cmd: r.get(7)?,
        created_at: r.get(8)?,
        updated_at: r.get(9)?,
    })
}

pub fn list_projects_sync(conn: &Connection, user_id: &str) -> Result<Vec<ProjectView>> {
    let mut stmt = conn.prepare(
        "SELECT id, owner_id, scope, name, node_id, repo_path, base_branch, verify_cmd, created_at, updated_at
         FROM projects
         WHERE owner_id = ?1 OR scope = 'group'
         ORDER BY CASE WHEN owner_id = ?1 THEN 0 ELSE 1 END, updated_at DESC
         LIMIT 50",
    )?;
    let rows = stmt
        .query_map([user_id], project_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn get_project_sync(
    conn: &Connection,
    user_id: &str,
    project_id: &str,
) -> Result<Option<ProjectView>> {
    Ok(conn
        .query_row(
            "SELECT id, owner_id, scope, name, node_id, repo_path, base_branch, verify_cmd, created_at, updated_at
             FROM projects
             WHERE id = ?1 AND (owner_id = ?2 OR scope = 'group')",
            params![project_id, user_id],
            project_from_row,
        )
        .optional()?)
}

/// Authoritative execution-time project lookup: verifies access, owner admin status on shared gates,
/// and current `verify_cmd` allowlist compliance inside the caller's write transaction.
pub fn get_authoritative_project_for_exec_sync(
    conn: &Connection,
    user_id: &str,
    project_id: &str,
) -> Result<std::result::Result<Option<ProjectView>, &'static str>> {
    let pid = project_id.trim();
    if pid.is_empty() {
        return Ok(Err("关联项目 ID 为空，已阻断任务执行"));
    }
    let row: Option<(ProjectView, bool, String)> = conn
        .query_row(
            "SELECT p.id, p.owner_id, p.scope, p.name, p.node_id, p.repo_path, p.base_branch, p.verify_cmd, p.created_at, p.updated_at, u.is_admin, u.status
             FROM projects p JOIN users u ON u.id = p.owner_id WHERE p.id = ?1",
            [pid],
            |r| Ok((project_from_row(r)?, r.get::<_, i64>(10)? != 0, r.get(11)?)),
        )
        .optional()?;
    let Some((proj, is_admin, status)) = row else {
        return Ok(Err("关联项目不存在或已被删除，已阻断无门禁执行"));
    };
    let gated = !proj.verify_cmd.trim().is_empty();
    if proj.owner_id != user_id && proj.scope != "group" {
        return Ok(if gated {
            Err("关联门禁项目非群体共享或访问权限已撤销，已阻断无门禁执行")
        } else {
            Ok(None)
        });
    }
    if proj.scope == "group" && gated && (!is_admin || status != "active") {
        return Ok(Err("共享项目门禁归属非活跃管理员，已熔断任务执行"));
    }
    if gated && normalize_verify_cmd(Some(&proj.verify_cmd)).is_err() {
        return Ok(Err("项目门禁命令未通过安全白名单复核，已熔断任务执行"));
    }
    Ok(Ok(Some(proj)))
}

/// Resolves a project by exact id or case-insensitive name (preferring user's own project, then admin group projects).
pub fn resolve_project_sync(
    conn: &Connection,
    user_id: &str,
    query: &str,
) -> Result<Option<ProjectView>> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            "SELECT p.id, p.owner_id, p.scope, p.name, p.node_id, p.repo_path, p.base_branch, p.verify_cmd, p.created_at, p.updated_at
             FROM projects p JOIN users u ON u.id = p.owner_id
             WHERE (p.owner_id = ?1 OR p.scope = 'group') AND (p.id = ?2 OR lower(p.name) = lower(?2))
             ORDER BY CASE WHEN p.owner_id = ?1 THEN 0 WHEN u.is_admin = 1 AND u.status = 'active' THEN 1 ELSE 2 END, p.updated_at DESC LIMIT 1",
            params![user_id, q],
            project_from_row,
        )
        .optional()?)
}

pub async fn upsert_project_service(
    hub: &Hub,
    user_id: &str,
    input: SaveProjectInput,
) -> Result<ProjectView> {
    upsert_project_from_source(hub, user_id, input, false).await
}

pub async fn upsert_project_from_source(
    hub: &Hub,
    user_id: &str,
    input: SaveProjectInput,
    unpriv: bool,
) -> Result<ProjectView> {
    let has_verify_in = input.verify_cmd.is_some();
    let name = normalize_project_name(&input.name)?;
    let req_scope = match input.scope.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(s @ ("personal" | "group")) => Some(s.to_owned()),
        Some(_) => return Err(invalid("project scope must be 'personal' or 'group'")),
    };
    let repo_path = normalize_repo_path(&input.repo_path)?;
    let req_branch = input
        .base_branch
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(normalize_branch_name)
        .transpose()?;
    let req_verify = input
        .verify_cmd
        .as_deref()
        .map(|v| normalize_verify_cmd(Some(v)))
        .transpose()?;
    let req_node = input
        .node_id
        .as_deref()
        .map(|s| truncate_bytes(s.trim(), 64));

    let uid = user_id.to_owned();
    let project = hub
        .db
        .write(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (is_admin, status): (bool, String) = tx
                .query_row("SELECT is_admin, status FROM users WHERE id = ?1", [&uid], |r| Ok((r.get::<_, i64>(0)? != 0, r.get(1)?)))
                .optional()?
                .ok_or(Error(StatusCode::FORBIDDEN, "user not found"))?;
            if status != "active" {
                return Err(Error(StatusCode::FORBIDDEN, "account disabled"));
            }
            let existing: Option<(String, String, String, String, String)> = tx
                .query_row(
                    "SELECT id, scope, node_id, base_branch, verify_cmd FROM projects WHERE owner_id=?1 AND lower(name)=lower(?2)",
                    params![uid, name],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?;
            let scope = req_scope.or_else(|| existing.as_ref().map(|e| e.1.clone())).unwrap_or_else(|| "personal".into());
            let node_id = req_node.or_else(|| existing.as_ref().map(|e| e.2.clone())).unwrap_or_default();
            let base_branch = req_branch.or_else(|| existing.as_ref().map(|e| e.3.clone()).filter(|b| !b.is_empty())).unwrap_or_else(|| "master".into());
            let verify_cmd = match req_verify {
                Some(v) => v,
                None => existing.as_ref().filter(|e| !e.4.trim().is_empty()).map(|e| normalize_verify_cmd(Some(&e.4))).transpose()?.unwrap_or_default(),
            };
            let prev_grp = existing.as_ref().is_some_and(|e| e.1 == "group");
            let prev_grp_gate = prev_grp && existing.as_ref().is_some_and(|e| !e.4.trim().is_empty());
            if unpriv && (scope == "group" || prev_grp || has_verify_in) {
                return Err(Error(StatusCode::FORBIDDEN, "unprivileged channel cannot modify shared projects or verify_cmd"));
            }
            if !is_admin && ((scope == "group" && !verify_cmd.is_empty()) || prev_grp_gate) {
                return Err(Error(StatusCode::FORBIDDEN, "only admins may configure verify_cmd on shared group projects"));
            }
            if scope == "group" && tx.query_row("SELECT EXISTS(SELECT 1 FROM projects WHERE scope='group' AND lower(name)=lower(?1) AND owner_id!=?2)", params![name, uid], |r| r.get::<_, bool>(0))? {
                return Err(Error(if is_admin { StatusCode::CONFLICT } else { StatusCode::FORBIDDEN }, "a shared group project with this name already exists"));
            }
            let now = now_unix();
            let id = if let Some((eid, ..)) = existing {
                tx.execute(
                    "UPDATE projects
                     SET scope = ?2, name = ?3, node_id = ?4, repo_path = ?5,
                         base_branch = ?6, verify_cmd = ?7, updated_at = ?8
                     WHERE id = ?1 AND owner_id = ?9",
                    params![
                        eid,
                        scope,
                        name,
                        node_id,
                        repo_path,
                        base_branch,
                        verify_cmd,
                        now,
                        uid
                    ],
                )?;
                eid
            } else {
                let nid = format!("prj_{}", &Uuid::new_v4().simple().to_string()[..10]);
                tx.execute(
                    "INSERT INTO projects(id, owner_id, scope, name, node_id, repo_path, base_branch, verify_cmd, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
                    params![
                        nid,
                        uid,
                        scope,
                        name,
                        node_id,
                        repo_path,
                        base_branch,
                        verify_cmd,
                        now
                    ],
                )?;
                nid
            };
            record_audit(
                &tx,
                &uid,
                "project_upsert",
                "ok",
                &format!("Saved project {name}"),
                &format!("id={id} scope={scope} path={repo_path} branch={base_branch}"),
            )?;
            let view = get_project_sync(&tx, &uid, &id)?.ok_or_else(denied)?;
            tx.commit()?;
            Ok(view)
        })
        .await?;

    hub.events.emit(
        user_id,
        "project",
        json!({"action": "upserted", "project_id": project.id}),
    );
    Ok(project)
}

pub async fn delete_project_service(hub: &Hub, user_id: &str, project_id: &str) -> Result<()> {
    delete_project_from_source(hub, user_id, project_id, false).await
}

pub async fn delete_project_from_source(
    hub: &Hub,
    user_id: &str,
    project_id: &str,
    unprivileged_source: bool,
) -> Result<()> {
    let uid = user_id.to_owned();
    let pid = project_id.trim().to_owned();
    if pid.is_empty() {
        return Err(invalid("project_id is required"));
    }
    hub.db
        .write(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let row: Option<(String, String)> = tx
                .query_row(
                    "SELECT name, scope FROM projects WHERE id = ?1 AND owner_id = ?2",
                    params![pid, uid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((name, scope)) = row else {
                return Err(denied());
            };
            if unprivileged_source && scope == "group" {
                return Err(Error(
                    StatusCode::FORBIDDEN,
                    "unprivileged channel cannot delete shared group projects",
                ));
            }
            tx.execute(
                "DELETE FROM projects WHERE id = ?1 AND owner_id = ?2",
                params![pid, uid],
            )?;
            record_audit(
                &tx,
                &uid,
                "project_delete",
                "ok",
                &format!("Deleted project {name}"),
                &pid,
            )?;
            tx.commit()?;
            Ok(())
        })
        .await?;

    hub.events.emit(
        user_id,
        "project",
        json!({"action": "deleted", "project_id": project_id}),
    );
    Ok(())
}

pub async fn list(
    State(hub): State<Hub>,
    AuthUser(user): AuthUser,
) -> Result<Json<Vec<ProjectView>>> {
    let uid = user.id;
    let items = hub
        .db
        .read(move |conn| list_projects_sync(conn, &uid))
        .await?;
    Ok(Json(items))
}

pub async fn upsert(
    State(hub): State<Hub>,
    AuthUser(user): AuthUser,
    Json(input): Json<SaveProjectInput>,
) -> Result<Json<ProjectView>> {
    upsert_project_service(&hub, &user.id, input)
        .await
        .map(Json)
}

pub async fn remove(
    State(hub): State<Hub>,
    AuthUser(user): AuthUser,
    Path(project_id): Path<String>,
) -> Result<Json<Value>> {
    delete_project_service(&hub, &user.id, &project_id).await?;
    Ok(Json(json!({"ok": true, "id": project_id})))
}
