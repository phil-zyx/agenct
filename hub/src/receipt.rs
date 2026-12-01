//! Strongly-typed Protocol 2 execution receipts (Control-Plane ground truth, never forged by LLM).
use crate::config::truncate_bytes;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_RECEIPT_JSON_BYTES: usize = 16_384;

const ALLOWED_OUTCOMES: &[&str] = &["ok", "failed", "blocked"];
const ALLOWED_FAILURE_KINDS: &[&str] = &[
    "none",
    "env",
    "auth",
    "sandbox",
    "code_verify",
    "merge_conflict",
    "timeout",
    "stuck",
    "agent",
];

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct GateReceipt {
    #[serde(default)]
    pub name: String,
    /// `"pass"` | `"fail"` | `"skip"`
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub secs: f64,
    #[serde(default)]
    pub error: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TaskReceipt {
    /// `"ok"` | `"failed"` | `"blocked"`
    #[serde(default)]
    pub outcome: String,
    /// `"none"` | `"env"` | `"auth"` | `"sandbox"` | `"code_verify"` | `"merge_conflict"` | `"timeout"` | `"stuck"` | `"agent"`
    #[serde(default)]
    pub failure_kind: String,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub repo_path: String,
    #[serde(default)]
    pub base_branch: String,
    #[serde(default)]
    pub base_commit: String,
    #[serde(default)]
    pub branch: String,
    #[serde(default)]
    pub branch_kept: bool,
    #[serde(default)]
    pub merged: bool,
    #[serde(default)]
    pub head_commit: String,
    #[serde(default)]
    pub files_changed: Vec<String>,
    #[serde(default)]
    pub diff_stat: String,
    #[serde(default)]
    pub gates: Vec<GateReceipt>,
    #[serde(default)]
    pub verify_repair_attempts: u32,
    #[serde(default)]
    pub summary: String,
}

/// Normalizes and bounds an untrusted JSON receipt submitted by a node into a canonical `TaskReceipt`.
pub fn normalize_receipt(
    raw: Option<&Value>,
    final_status: &str,
    blocked_reason: &str,
) -> Option<TaskReceipt> {
    let val = raw?;
    let mut r: TaskReceipt = serde_json::from_value(val.clone()).ok()?;
    let default_outcome = if final_status == "done" {
        "ok"
    } else if !blocked_reason.is_empty() {
        "blocked"
    } else {
        "failed"
    };
    let norm_outcome = r.outcome.trim().to_ascii_lowercase();
    r.outcome = if ALLOWED_OUTCOMES.contains(&norm_outcome.as_str()) {
        norm_outcome
    } else {
        default_outcome.to_owned()
    };

    let norm_fk = r.failure_kind.trim().to_ascii_lowercase();
    r.failure_kind = if final_status == "done" {
        "none".to_owned()
    } else if ALLOWED_FAILURE_KINDS.contains(&norm_fk.as_str()) {
        norm_fk
    } else if !blocked_reason.is_empty() {
        "sandbox".to_owned()
    } else {
        "agent".to_owned()
    };

    r.repo = truncate_bytes(r.repo.trim(), 96);
    r.repo_path = truncate_bytes(r.repo_path.trim(), 320);
    r.base_branch = truncate_bytes(r.base_branch.trim(), 120);
    r.base_commit = truncate_bytes(r.base_commit.trim(), 48);
    r.branch = truncate_bytes(r.branch.trim(), 120);
    r.head_commit = truncate_bytes(r.head_commit.trim(), 48);
    r.diff_stat = truncate_bytes(r.diff_stat.trim(), 240);
    r.summary = truncate_bytes(r.summary.trim(), 600);
    r.files_changed = r
        .files_changed
        .into_iter()
        .map(|p| truncate_bytes(p.trim(), 180))
        .filter(|p| !p.is_empty())
        .take(50)
        .collect();
    r.gates = r
        .gates
        .into_iter()
        .take(20)
        .map(|mut g| {
            g.name = truncate_bytes(g.name.trim(), 48);
            let st = g.status.trim().to_ascii_lowercase();
            g.status = match st.as_str() {
                "pass" | "ok" => "pass".to_owned(),
                "skip" | "skipped" => "skip".to_owned(),
                _ => "fail".to_owned(),
            };
            g.secs = if g.secs.is_finite() && g.secs >= 0.0 {
                (g.secs * 100.0).round() / 100.0
            } else {
                0.0
            };
            g.error = truncate_bytes(g.error.trim(), 240);
            g
        })
        .filter(|g| !g.name.is_empty())
        .collect();
    Some(r)
}

pub fn serialize_receipt(receipt: &TaskReceipt) -> String {
    match serde_json::to_string(receipt) {
        Ok(s) if s.len() <= MAX_RECEIPT_JSON_BYTES => s,
        Ok(_) => {
            let mut slim = receipt.clone();
            slim.files_changed.truncate(12);
            slim.summary = truncate_bytes(&slim.summary, 240);
            serde_json::to_string(&slim).unwrap_or_default()
        }
        Err(_) => String::new(),
    }
}

pub fn parse_receipt_json(raw: &str) -> Option<TaskReceipt> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    serde_json::from_str(trimmed).ok()
}

pub fn failure_kind_label_zh(kind: &str) -> &'static str {
    match kind {
        "none" => "无",
        "env" => "环境/依赖故障",
        "auth" => "认证/登录失效",
        "sandbox" => "沙箱/权限受阻",
        "code_verify" => "代码门禁未通过",
        "merge_conflict" => "基线冲突未合入",
        "timeout" => "执行超时",
        "stuck" => "活跃死循环中止",
        _ => "执行异常",
    }
}

/// Renders an authoritative, non-truncatable structured fact header for Brain callbacks
/// so the Brain can NEVER hallucinate failure reasons or branch disposition.
pub fn format_receipt_for_brain(r: &TaskReceipt) -> String {
    let mut lines = vec!["【系统结构化回执（不可篡改事实，汇报必须以此为准）】".to_owned()];
    lines.push(format!(
        "- 客观结果：outcome={} | failure_kind={}（{}）",
        r.outcome,
        r.failure_kind,
        failure_kind_label_zh(&r.failure_kind)
    ));
    if !r.repo.is_empty() {
        let mut repo_line = format!("- 仓库：{}", r.repo);
        if !r.base_branch.is_empty() {
            repo_line.push_str(&format!("（基线 {}）", r.base_branch));
        }
        lines.push(repo_line);
    }
    if !r.branch.is_empty() {
        let branch_state = if r.merged {
            format!("已合入 {}@{}", r.base_branch, r.head_commit)
        } else if r.branch_kept {
            format!(
                "已保留本地分支 `{}`（commit {}，主分支零污染，成果未丢失）",
                r.branch,
                if r.head_commit.is_empty() {
                    "wip"
                } else {
                    r.head_commit.as_str()
                }
            )
        } else {
            "临时分支已清理（无待保留改动）".to_owned()
        };
        lines.push(format!("- 分支与产物：{branch_state}"));
    }
    if !r.files_changed.is_empty() || !r.diff_stat.is_empty() {
        let stat = if !r.diff_stat.is_empty() {
            r.diff_stat.clone()
        } else {
            format!("{} 个文件变更", r.files_changed.len())
        };
        lines.push(format!("- 变更范围：{stat}"));
    }
    if !r.gates.is_empty() {
        let gate_str = r
            .gates
            .iter()
            .map(|g| {
                let mark = match g.status.as_str() {
                    "pass" => "✓",
                    "skip" => "⏭",
                    _ => "✕",
                };
                if g.status == "fail" && !g.error.is_empty() {
                    format!("{mark}{}({:.1}s: {})", g.name, g.secs, g.error)
                } else {
                    format!("{mark}{}({:.1}s)", g.name, g.secs)
                }
            })
            .collect::<Vec<_>>()
            .join(" / ");
        lines.push(format!("- 客观门禁：{gate_str}"));
    }
    if r.verify_repair_attempts > 0 {
        lines.push(format!("- 同工作区自修次数：{}", r.verify_repair_attempts));
    }
    if !r.summary.is_empty() {
        lines.push(format!("- 宿主机结论：{}", r.summary));
    }
    lines.join("\n")
}

/// Compact deterministic fact footer appended straight to user-facing messages
/// so ground truth is ALWAYS visible regardless of LLM phrasing.
pub fn format_receipt_footer_for_user(r: &TaskReceipt) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if r.outcome != "ok" && !r.failure_kind.is_empty() && r.failure_kind != "none" {
        parts.push(format!(
            "故障分类：{}",
            failure_kind_label_zh(&r.failure_kind)
        ));
    }
    if r.merged && !r.head_commit.is_empty() {
        parts.push(format!("已合入 `{}@{}`", r.base_branch, r.head_commit));
    } else if r.branch_kept && !r.branch.is_empty() {
        parts.push(format!("已保留分支 `{}`（主分支未动）", r.branch));
    }
    if !r.gates.is_empty() {
        let passed = r.gates.iter().filter(|g| g.status == "pass").count();
        let failed: Vec<&str> = r
            .gates
            .iter()
            .filter(|g| g.status == "fail")
            .map(|g| g.name.as_str())
            .collect();
        let skipped = r.gates.iter().filter(|g| g.status == "skip").count();
        if failed.is_empty() {
            let skip_note = if skipped > 0 {
                format!("，跳过 {skipped}")
            } else {
                String::new()
            };
            parts.push(format!("门禁通过 {passed}{skip_note}"));
        } else {
            parts.push(format!("门禁失败：{}", failed.join(", ")));
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(format!("> 客观回执：{}", parts.join(" · ")))
    }
}
