//! First-class Project registry (personal & group-shared repos, base branches, and verify commands).
use crate::{
    auth::AuthUser,
    config::{now_unix, truncate_bytes},
    db::record_audit,
    denied, invalid, Hub, Result,
};
use axum::{
    extract::{Path, State},
    Json,
};
use rusqlite::{params, Connection, OptionalExtension};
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
    if trimmed.is_empty() || trimmed.len() > 512 || trimmed.chars().any(char::is_control) {
        return Err(invalid("repo_path must be 1..512 non-control characters"));
    }
    Ok(trimmed.to_owned())
}

fn is_forbidden_verify_bin(name: &str) -> bool {
    matches!(
        name.trim_end_matches(".exe"),
        "sh" | "bash"
            | "dash"
            | "zsh"
            | "ksh"
            | "csh"
            | "tcsh"
            | "fish"
            | "cmd"
            | "powershell"
            | "pwsh"
            | "env"
            | "eval"
            | "exec"
            | "sudo"
            | "su"
            | "nohup"
            | "ssh"
            | "scp"
            | "sftp"
            | "curl"
            | "wget"
            | "nc"
            | "ncat"
            | "socat"
            | "git"
    )
}

fn is_unsafe_rel_or_abs_arg(s: &str) -> bool {
    let b = s.as_bytes();
    s.starts_with('~')
        || s.starts_with('/')
        || s.starts_with('\\')
        || (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
        || s.split(['/', '\\']).any(|seg| seg == "..")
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
                    cur.push(
                        chars
                            .next()
                            .ok_or_else(|| invalid("verify_cmd trailing escape"))?,
                    );
                    in_tok = true;
                }
                ';' | '|' | '&' | '>' | '<' | '`' | '$' | '(' | ')' | '{' | '}' => {
                    return Err(invalid(
                        "verify_cmd must not contain shell operators, redirection, or subshells",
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
    if argv.is_empty() {
        return Err(invalid("verify_cmd must not be empty"));
    }
    Ok(argv)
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
    if exe.is_empty() || exe.starts_with('-') || is_unsafe_rel_or_abs_arg(exe) {
        return Err(invalid(
            "verify_cmd executable must be a safe workspace-scoped command",
        ));
    }
    let exe_base = exe
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(exe)
        .to_ascii_lowercase();
    if is_forbidden_verify_bin(&exe_base) {
        return Err(invalid(
            "verify_cmd cannot invoke shell wrappers, git, or remote tools",
        ));
    }
    for arg in &argv[1..] {
        if matches!(arg.as_str(), "-c" | "-e" | "--eval" | "--input-type")
            || arg.starts_with("--eval=")
            || arg.starts_with("--input-type=")
        {
            return Err(invalid(
                "verify_cmd cannot use inline code evaluation flags",
            ));
        }
        let rhs = arg.split_once('=').map_or("", |(_, v)| v);
        if is_unsafe_rel_or_abs_arg(arg) || (!rhs.is_empty() && is_unsafe_rel_or_abs_arg(rhs)) {
            return Err(invalid(
                "verify_cmd arguments must stay within workspace-relative paths",
            ));
        }
    }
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

/// Resolves a project by exact id or case-insensitive name (preferring user's own project over group).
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
            "SELECT id, owner_id, scope, name, node_id, repo_path, base_branch, verify_cmd, created_at, updated_at
             FROM projects
             WHERE (owner_id = ?1 OR scope = 'group')
               AND (id = ?2 OR lower(name) = lower(?2))
             ORDER BY CASE WHEN owner_id = ?1 THEN 0 ELSE 1 END, updated_at DESC
             LIMIT 1",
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
    let name = normalize_project_name(&input.name)?;
    let scope = match input.scope.as_deref().map(str::trim).unwrap_or("personal") {
        "" | "personal" => "personal".to_owned(),
        "group" => "group".to_owned(),
        _ => return Err(invalid("project scope must be 'personal' or 'group'")),
    };
    let repo_path = normalize_repo_path(&input.repo_path)?;
    let base_branch = match input.base_branch.as_deref().map(str::trim) {
        Some(b) if !b.is_empty() => normalize_branch_name(b)?,
        _ => "master".to_owned(),
    };
    let verify_cmd = normalize_verify_cmd(input.verify_cmd.as_deref())?;
    let node_id = truncate_bytes(input.node_id.as_deref().unwrap_or("").trim(), 64);

    let uid = user_id.to_owned();
    let project = hub
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let now = now_unix();
            let existing_id: Option<String> = tx
                .query_row(
                    "SELECT id FROM projects WHERE owner_id = ?1 AND lower(name) = lower(?2)",
                    params![uid, name],
                    |r| r.get(0),
                )
                .optional()?;
            let id = if let Some(eid) = existing_id {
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
    let uid = user_id.to_owned();
    let pid = project_id.trim().to_owned();
    if pid.is_empty() {
        return Err(invalid("project_id is required"));
    }
    hub.db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let name: Option<String> = tx
                .query_row(
                    "SELECT name FROM projects WHERE id = ?1 AND owner_id = ?2",
                    params![pid, uid],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(name) = name else {
                return Err(denied());
            };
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
