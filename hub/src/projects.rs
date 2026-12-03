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

fn ensure_valid(ok: bool, msg: &'static str) -> Result<()> {
    ok.then_some(()).ok_or_else(|| invalid(msg))
}

fn ensure_perm(ok: bool, msg: &'static str) -> Result<()> {
    ok.then_some(()).ok_or(Error(StatusCode::FORBIDDEN, msg))
}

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
        match (quote, ch) {
            ('\0', c) if c.is_ascii_whitespace() => {
                if in_tok {
                    argv.push(std::mem::take(&mut cur));
                    in_tok = false;
                }
            }
            ('\0', '\'' | '"') => (quote, in_tok) = (ch, true),
            ('\0', '\\') => {
                let nx = chars
                    .next()
                    .filter(|c| !SHELL_META_OR_GLOB.contains(*c))
                    .ok_or_else(|| invalid("bad escape"))?;
                cur.push(nx);
                in_tok = true;
            }
            ('\0', c) => {
                ensure_valid(!SHELL_META_OR_GLOB.contains(c), "forbidden shell operator")?;
                cur.push(c);
                in_tok = true;
            }
            ('\'', '\'') | ('"', '"') => quote = '\0',
            ('\'', c) => cur.push(c),
            (_, '`' | '$') => return Err(invalid("forbidden expansion")),
            (_, '\\') => {
                let nx = chars
                    .next()
                    .filter(|c| !matches!(c, '`' | '$'))
                    .ok_or_else(|| invalid("bad escape"))?;
                if !matches!(nx, '"' | '\\') {
                    cur.push('\\');
                }
                cur.push(nx);
            }
            (_, c) => cur.push(c),
        }
    }
    ensure_valid(quote == '\0', "unclosed quote")?;
    if in_tok {
        argv.push(cur);
    }
    ensure_valid(
        !argv.is_empty() && argv.iter().all(|t| !t.trim().is_empty()),
        "empty token",
    )?;
    Ok(argv)
}

fn validate_py_verify_args(args: &[String]) -> Result<()> {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--" {
            let ok = args
                .get(i + 1)
                .is_some_and(|s| !s.starts_with('-') && s.ends_with(".py"));
            return ensure_valid(ok, "bad python target");
        }
        if let Some(v) = a.strip_prefix("--check-hash-based-pycs=") {
            ensure_valid(matches!(v, "default" | "always" | "never"), "bad pycs mode")?;
            i += 1;
            continue;
        }
        if a == "--check-hash-based-pycs" {
            let ok = args
                .get(i + 1)
                .is_some_and(|v| matches!(v.as_str(), "default" | "always" | "never"));
            ensure_valid(ok, "bad pycs mode")?;
            i += 2;
            continue;
        }
        if let Some(sh) = a.strip_prefix('-') {
            ensure_valid(
                !sh.is_empty() && !sh.starts_with('-'),
                "forbidden python option",
            )?;
            for (ci, ch) in sh.char_indices() {
                let rest = &sh[ci + ch.len_utf8()..];
                if "bBdEIOqRsSuvx".contains(ch) {
                    continue;
                }
                if matches!(ch, 'W' | 'X' | 'Q') {
                    if rest.is_empty() {
                        ensure_valid(
                            args.get(i + 1).is_some_and(|s| !s.is_empty()),
                            "missing opt val",
                        )?;
                        i += 1;
                    }
                    break;
                }
                ensure_valid(ch == 'm', "forbidden python flag")?;
                let m = if rest.is_empty() {
                    args.get(i + 1).map_or("", String::as_str)
                } else {
                    rest
                };
                return ensure_valid(is_allowed_py_mod(m), "disallowed python -m");
            }
            i += 1;
            continue;
        }
        return ensure_valid(a.ends_with(".py"), "python target must be .py");
    }
    Err(invalid("missing python target"))
}

fn validate_verify_runner(exe: &str, args: &[String]) -> Result<()> {
    if exe.contains(['/', '\\']) {
        let r = exe.strip_prefix("./").unwrap_or(exe);
        let ok = !exe.contains('\\')
            && r.starts_with("scripts/")
            && (r.ends_with(".py") || r.ends_with(".mjs") || r.ends_with(".js"));
        return ensure_valid(ok, "script must be ./scripts/*.{py,mjs,js}");
    }
    let base = exe.to_ascii_lowercase();
    if is_python_bin(&base) {
        return validate_py_verify_args(args);
    }
    let sub = args.first().map_or("", String::as_str);
    let npm_ok = sub == "test"
        || (sub == "run"
            && args
                .get(1)
                .is_some_and(|s| !s.is_empty() && !s.starts_with('-')));
    match base.as_str() {
        "pytest" => Ok(()),
        "cargo"
            if "test check clippy fmt bench nextest"
                .split(' ')
                .any(|x| x == sub) =>
        {
            Ok(())
        }
        "npm" if npm_ok => Ok(()),
        "go" if matches!(sub, "test" | "vet") => Ok(()),
        "node" => {
            let mut has_js = false;
            for a in args {
                if let Some(sh) = a.strip_prefix('-') {
                    let bad = "- -e -p -r --print --require".split(' ').any(|x| x == a)
                        || a.starts_with("--print=")
                        || a.starts_with("--require=")
                        || a.starts_with("--inspect")
                        || (!sh.starts_with('-')
                            && sh.chars().any(|c| matches!(c, 'e' | 'p' | 'r')));
                    ensure_valid(!bad, "forbidden node flag")?;
                } else if !has_js {
                    ensure_valid(
                        a.ends_with(".js") || a.ends_with(".mjs") || a.ends_with(".cjs"),
                        "bad node script",
                    )?;
                    has_js = true;
                }
            }
            ensure_valid(has_js, "missing node script")
        }
        _ => Err(invalid("disallowed verify runner")),
    }
}

pub fn normalize_verify_cmd(raw: Option<&str>) -> Result<String> {
    let trimmed = raw.unwrap_or("").trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    ensure_valid(
        trimmed.len() <= 512 && !trimmed.chars().any(char::is_control),
        "invalid verify_cmd",
    )?;
    if trimmed.eq_ignore_ascii_case("auto") {
        return Ok("auto".to_owned());
    }
    let argv = parse_safe_verify_argv(trimmed)?;
    let exe = argv[0].trim();
    ensure_valid(
        !exe.is_empty() && !exe.starts_with(['-', '@']) && !is_unsafe_rel_or_abs_arg(exe),
        "unsafe exe",
    )?;
    let is_py = is_python_bin(&exe.to_ascii_lowercase());
    for arg in &argv[1..] {
        let fk = arg.split_once('=').map_or(arg.as_str(), |(k, _)| k);
        let py_bad = is_py
            && (arg.starts_with("-c")
                || arg
                    .strip_prefix("-m")
                    .is_some_and(|r| !r.is_empty() && !is_allowed_py_mod(r)));
        let bad = arg == "-"
            || arg.starts_with('@')
            || is_forbidden_verify_flag(fk)
            || py_bad
            || has_unsafe_arg_path(arg);
        ensure_valid(!bad, "forbidden verify_cmd argument")?;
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

fn find_deleted_tombstone(
    conn: &Connection,
    uid: &str,
    q: &str,
) -> Result<Option<(bool, String, String)>> {
    let mut st = conn.prepare("SELECT user_id, detail FROM audit_logs WHERE action='project_delete' ORDER BY id DESC LIMIT 100")?;
    let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows {
        let (ruid, det) = row?;
        let Some(v) = serde_json::from_str::<Value>(&det).ok() else {
            continue;
        };
        let hit = ["name", "id"]
            .iter()
            .any(|k| v[*k].as_str().is_some_and(|s| s.eq_ignore_ascii_case(q)));
        let sc = v["scope"].as_str().unwrap_or("personal");
        if hit && (ruid == uid || sc == "group") {
            return Ok(Some((
                ruid == uid,
                sc.into(),
                v["verify_cmd"].as_str().unwrap_or("").into(),
            )));
        }
    }
    Ok(None)
}

fn active_user_admin(conn: &Connection, uid: &str) -> Result<bool> {
    let (adm, st): (bool, String) = conn
        .query_row(
            "SELECT is_admin, status FROM users WHERE id=?1",
            [uid],
            |r| Ok((r.get::<_, i64>(0)? != 0, r.get(1)?)),
        )
        .optional()?
        .ok_or(Error(StatusCode::FORBIDDEN, "user not found"))?;
    ensure_perm(st == "active", "account disabled")?;
    Ok(adm)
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
    let (has_vc, name, repo_path) = (
        input.verify_cmd.is_some(),
        normalize_project_name(&input.name)?,
        normalize_repo_path(&input.repo_path)?,
    );
    let req_sc = match input
        .scope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => None,
        Some(s @ ("personal" | "group")) => Some(s.to_owned()),
        Some(_) => return Err(invalid("invalid project scope")),
    };
    let req_br = input
        .base_branch
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(normalize_branch_name)
        .transpose()?;
    let req_vc = input
        .verify_cmd
        .as_deref()
        .map(|v| normalize_verify_cmd(Some(v)))
        .transpose()?;
    let req_nd = input
        .node_id
        .as_deref()
        .map(|s| truncate_bytes(s.trim(), 64));
    let uid = user_id.to_owned();
    let project = hub.db.write(move |conn| {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let is_admin = active_user_admin(&tx, &uid)?;
        let id_hit: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM projects WHERE lower(id)=lower(?1) AND owner_id!=?2)", params![name, uid], |r| r.get(0))?;
        ensure_perm(!id_hit, "project name collides with project id")?;
        let ex: Option<(String, String, String, String, String)> = tx
            .query_row("SELECT id, scope, node_id, base_branch, verify_cmd FROM projects WHERE owner_id=?1 AND lower(name)=lower(?2)", params![uid, name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .optional()?;
        let tomb = if ex.is_none() { find_deleted_tombstone(&tx, &uid, &name)? } else { None };
        let (t_grp, t_gate) = (tomb.as_ref().is_some_and(|t| t.1 == "group"), tomb.as_ref().is_some_and(|t| !t.2.trim().is_empty()));
        let sc = req_sc.or_else(|| ex.as_ref().map(|e| e.1.clone())).or_else(|| tomb.as_ref().filter(|t| t.0 && is_admin && t_grp).map(|t| t.1.clone())).unwrap_or_else(|| "personal".into());
        let nd = req_nd.or_else(|| ex.as_ref().map(|e| e.2.clone())).unwrap_or_default();
        let br = req_br.or_else(|| ex.as_ref().map(|e| e.3.clone()).filter(|b| !b.is_empty())).unwrap_or_else(|| "master".into());
        let vc = match req_vc {
            Some(v) => v,
            None => ex.as_ref().map(|e| e.4.as_str()).or_else(|| tomb.as_ref().filter(|t| t.0).map(|t| t.2.as_str())).filter(|s| !s.trim().is_empty()).map(|s| normalize_verify_cmd(Some(s))).transpose()?.unwrap_or_default(),
        };
        let prev_grp = ex.as_ref().is_some_and(|e| e.1 == "group");
        let prev_grp_gate = (prev_grp && ex.as_ref().is_some_and(|e| !e.4.trim().is_empty())) || (t_grp && t_gate && sc == "group");
        ensure_perm(!(unpriv && (sc == "group" || prev_grp || has_vc || t_grp || t_gate)), "unprivileged project mutation")?;
        ensure_perm(is_admin || !((sc == "group" && !vc.is_empty()) || prev_grp_gate), "admin required for group gate")?;
        if sc == "group" && tx.query_row("SELECT EXISTS(SELECT 1 FROM projects WHERE scope='group' AND lower(name)=lower(?1) AND owner_id!=?2)", params![name, uid], |r| r.get::<_, bool>(0))? {
            return Err(Error(if is_admin { StatusCode::CONFLICT } else { StatusCode::FORBIDDEN }, "group project exists"));
        }
        let now = now_unix();
        let id = if let Some((eid, ..)) = ex {
            tx.execute("UPDATE projects SET scope=?2, name=?3, node_id=?4, repo_path=?5, base_branch=?6, verify_cmd=?7, updated_at=?8 WHERE id=?1 AND owner_id=?9", params![eid, sc, name, nd, repo_path, br, vc, now, uid])?;
            eid
        } else {
            let nid = format!("prj_{}", &Uuid::new_v4().simple().to_string()[..10]);
            tx.execute("INSERT INTO projects VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?9)", params![nid, uid, sc, name, nd, repo_path, br, vc, now])?;
            nid
        };
        record_audit(&tx, &uid, "project_upsert", "ok", &format!("Saved project {name}"), &format!("id={id} scope={sc} path={repo_path} branch={br}"))?;
        let view = get_project_sync(&tx, &uid, &id)?.ok_or_else(denied)?;
        tx.commit()?;
        Ok(view)
    }).await?;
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
    unpriv: bool,
) -> Result<()> {
    let (uid, pid) = (user_id.to_owned(), project_id.trim().to_owned());
    ensure_valid(!pid.is_empty(), "project_id is required")?;
    hub.db.write(move |conn| {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let is_admin = active_user_admin(&tx, &uid)?;
        let (name, sc, vc): (String, String, String) = tx
            .query_row("SELECT name, scope, verify_cmd FROM projects WHERE id=?1 AND owner_id=?2", params![pid, uid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?.ok_or_else(denied)?;
        let gated = !vc.trim().is_empty();
        ensure_perm(!((unpriv && (sc == "group" || gated)) || (!is_admin && sc == "group" && gated)), "delete forbidden")?;
        let busy: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM tasks WHERE project_id=?1 AND status IN ('pending','running')) OR EXISTS(SELECT 1 FROM goals WHERE project_id=?1 AND status NOT IN ('done','canceled'))", [&pid], |r| r.get(0))?;
        if busy { return Err(Error(StatusCode::CONFLICT, "project bound to active task or goal")); }
        tx.execute("DELETE FROM projects WHERE id=?1 AND owner_id=?2", params![pid, uid])?;
        let det = json!({"id": pid, "name": name, "scope": sc, "verify_cmd": vc}).to_string();
        tx.execute("INSERT INTO audit_logs(user_id, action, status, title, detail, created_at) VALUES (?1, 'project_delete', 'ok', ?2, ?3, ?4)", params![uid, truncate_bytes(&format!("Deleted project {name}"), 120), det, now_unix()])?;
        tx.commit()?;
        Ok(())
    }).await?;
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
