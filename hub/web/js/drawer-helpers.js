// Pure label maps, capability/stage formatters, and shared role/node card helpers for the drawer.
import { api, esc, showToast } from './api.js';
import { stripNoise, cleanPreviewLine } from './triage.js';
import { COPY_BTN_HTML, bindHoldAction } from './ui.js';

export const TASK_STATUS_LABEL = {
  pending: '待处理',
  running: '执行中',
  done: '已完成',
  failed: '失败',
  canceled: '已取消',
};
export const TARGET_LABEL = { cloud: '云端', 'cloud-node': '云端节点', auto: '自动节点' };
export const AUDIT_ACTION_LABEL = {
  node_create: '接入节点',
  node_update: '更新节点',
  node_submit: '节点完成',
  dispatch_node: '派发节点',
  task_elevate: '单次放行',
  task_callback: '自动跟进',
  task_digest: '提炼结论',
  cron_run: '定时执行',
  update_memory: '更新记忆',
  update_ledger: '更新事项',
  manage_role: '军团角色',
  context_compact: '压缩上下文',
  permissions: '修改授权',
  delegate: '发起协作',
  task_deliver: '交付结果',
  gitlab_config: 'GitLab 配置',
  gitlab_mention: 'GitLab 提及',
  im_config: 'IM 配置',
  im_bind: 'IM 绑定',
  member_status: '成员状态',
};

export function formatStage(stage) {
  const s = String(stage || '').trim();
  if (!s || s === 'done' || s === 'failed') return '';
  if (s === 'Claimed by node') return '节点已接单';
  if (s === 'Starting execution') return '准备执行';
  if (s.startsWith('Running ')) return `${s.slice(8)} 执行中`;
  return s;
}

export function compactTextHtml(text, limit = 60, moreLabel = '查看详情') {
  const clean = stripNoise(text);
  if (!clean) return '';
  const preview = cleanPreviewLine(clean, limit);
  if (clean.length <= limit && !clean.includes('\n')) {
    return `<div class="item-sub">${esc(preview || clean)}</div>`;
  }
  return `
    ${preview ? `<div class="item-sub">${esc(preview)}</div>` : ''}
    <details class="node-repos"><summary>${esc(moreLabel)}</summary><div class="item-sub detail-body">${esc(clean)}</div></details>`;
}

export const NODE_ENGINES = ['claude', 'codex', 'agy', 'opencode'];

export function engineSelectOptions(selected = '') {
  return [
    `<option value=""${selected === '' ? ' selected' : ''}>默认：跟随节点</option>`,
    ...NODE_ENGINES.map(
      (ag) => `<option value="${ag}"${selected === ag ? ' selected' : ''}>${ag}</option>`,
    ),
  ].join('');
}

export function engineCheckboxesHtml(selectedList = [], detectedList = []) {
  return NODE_ENGINES.map((ag) => {
    const checked = selectedList.includes(ag) ? ' checked' : '';
    const installed = detectedList.includes(ag) ? ' <span class="engine-installed">已装</span>' : '';
    return `<label class="engine-check"><input type="checkbox" name="engines" value="${ag}"${checked}><span>${ag}${installed}</span></label>`;
  }).join('');
}

export function parseCapabilities(raw) {
  const info = {};
  for (const part of String(raw || '').split('|')) {
    const idx = part.indexOf(':');
    if (idx <= 0) continue;
    const k = part.slice(0, idx).trim().toLowerCase();
    const v = part.slice(idx + 1).trim();
    if (k && v) info[k] = v;
  }
  const osMap = { linux: 'Linux', darwin: 'macOS', windows: 'Windows' };
  const summary = [];
  if (info.os) summary.push(osMap[info.os] || info.os);
  const repos = info.repos ? info.repos.split(',').map((s) => s.trim()).filter(Boolean) : [];
  if (repos.length) summary.push(`${repos.length} 个仓库`);
  const sb = (info.sandbox || '').toLowerCase();
  return {
    summary: summary.join(' · ') || (raw && !raw.includes(':') ? raw : ''),
    repos,
    sandbox: sb,
    isolation: (info.isolation || '').toLowerCase(),
    elevated: info.elevated === '1',
    codexNet: info.codex_net === '1',
  };
}

export const ROLE_PRESETS = {
  planner: {
    name: 'planner',
    description: '只读调研与方案规划，不修改代码',
    agent: 'claude',
    model: '',
    effort: 'high',
    sandbox: 'readonly',
    node_id: '',
    prompt: '只读分析架构与实现方案，给出清晰步骤与风险点，不要修改任何文件。',
  },
  executor: {
    name: 'executor',
    description: '按确认方案改码、补测试并运行验证',
    agent: 'codex',
    model: '',
    effort: 'medium',
    sandbox: 'workspace-write',
    node_id: '',
    prompt: '严格按方案修改代码并运行相关测试，输出修改摘要与验证命令结果。',
  },
  reviewer: {
    name: 'reviewer',
    description: '独立只读代码审查，聚焦安全与回归风险',
    agent: 'claude',
    model: '',
    effort: 'high',
    sandbox: 'readonly',
    node_id: '',
    prompt: '以资深评审视角逐行核查 diff 中的正确性、边界条件与安全隐患，只读不改文件。',
  },
};

export function rolesCardHtml(roles, nodes, { foldable = false, open = false, openEditor = false } = {}) {
  const SANDBOX_LABEL = { readonly: '只读', 'workspace-write': '可写' };
  const rolesHtml = roles.length
    ? roles
        .map((r) => {
          const sbLabel = SANDBOX_LABEL[r.sandbox] || '默认沙箱';
          const sbCls = r.sandbox === 'readonly' ? 'ok' : '';
          const tags = [];
          tags.push(`<span class="engine-tag">${esc(r.agent || '节点默认')}</span>`);
          if (r.model) tags.push(`<span class="engine-tag is-default">${esc(r.model)}</span>`);
          if (r.effort) tags.push(`<span class="engine-tag">推理:${esc(r.effort)}</span>`);
          if (r.node_id) tags.push(`<span class="engine-tag">节点:${esc(r.node_id)}</span>`);
          const promptHtml = r.prompt
            ? `<details class="node-repos"><summary>查看角色规范</summary><div class="item-sub detail-body">${esc(r.prompt)}</div></details>`
            : '';
          return `
        <div class="item" data-role-name="${esc(r.name)}">
          <div class="item-head">
            <span>${esc(r.name)}</span>
            <span class="badge ${sbCls}">${esc(sbLabel)}</span>
          </div>
          ${r.description ? `<div class="item-sub">${esc(r.description)}</div>` : ''}
          <div class="engine-tags">${tags.join('')}</div>
          ${promptHtml}
          <div class="row">
            <button type="button" class="sm" data-use-role="${esc(r.name)}">派发</button>
            <button type="button" class="sm" data-edit-role="${esc(r.name)}">编辑</button>
            <button type="button" class="sm danger" data-del-role="${esc(r.name)}">删除</button>
          </div>
        </div>`;
        })
        .join('')
    : '<p class="note">尚未配置军团角色，可用下方可视化编辑器一键创建，或在对话中直接说明。</p>';

  const nodeOptionsHtml = [
    '<option value="">自动匹配在线节点</option>',
    ...(nodes || []).map((n) => `<option value="${esc(n.id)}">${esc(n.name)} (${esc(n.id)})</option>`),
  ].join('');

  const effortOptions = [
    { value: '', label: '跟随' },
    { value: 'low', label: '低' },
    { value: 'medium', label: '中' },
    { value: 'high', label: '高' },
    { value: 'max', label: '极高' },
  ];

  const sandboxCards = [
    { value: 'readonly', title: '只读规划', desc: '禁止写文件与修改工作区' },
    { value: 'workspace-write', title: '可写执行', desc: '允许工作区内改码与测试' },
    { value: '', title: '跟随节点', desc: '沿用节点自身默认沙箱' },
  ];

  const editorHtml = `
    <details class="node-repos mt-10" id="role-editor-fold" data-drawer-fold="role-editor"${openEditor ? ' open' : ''}>
      <summary>+ 可视化新建 / 编辑角色</summary>
      <form id="role-editor-form" class="role-editor-form mt-6">
        <div class="role-preset-bar">
          <span class="note">模板：</span>
          <button type="button" class="sm" data-role-preset="planner">planner</button>
          <button type="button" class="sm" data-role-preset="executor">executor</button>
          <button type="button" class="sm" data-role-preset="reviewer">reviewer</button>
        </div>
        <label class="field-label">角色标识（1..32 位字母、数字、下划线或连字符）</label>
        <input type="text" name="name" placeholder="如 planner / executor / reviewer" maxlength="32" required>
        <label class="field-label">分工说明（可选）</label>
        <input type="text" name="description" placeholder="一句话分工，如：只读架构审查" maxlength="200">
        <div class="row engine-row">
          <select name="agent" class="flex-1" aria-label="执行引擎">${engineSelectOptions('')}</select>
          <input type="text" name="model" class="flex-1" placeholder="模型名（可选）" maxlength="128" aria-label="模型名">
        </div>
        <label class="field-label">推理强度</label>
        <div class="role-effort-group" role="radiogroup" aria-label="推理强度">
          ${effortOptions
            .map(
              (o, idx) => `
            <label class="role-pill-opt">
              <input type="radio" name="effort" value="${esc(o.value)}"${idx === 0 ? ' checked' : ''}>
              <span>${esc(o.label)}</span>
            </label>`,
            )
            .join('')}
        </div>
        <label class="field-label">沙箱级别</label>
        <div class="role-sandbox-grid" role="radiogroup" aria-label="沙箱级别">
          ${sandboxCards
            .map(
              (s) => `
            <label class="role-sandbox-card">
              <input type="radio" name="sandbox" value="${esc(s.value)}"${s.value === '' ? ' checked' : ''}>
              <span class="role-sandbox-title">${esc(s.title)}</span>
              <span class="role-sandbox-desc">${esc(s.desc)}</span>
            </label>`,
            )
            .join('')}
        </div>
        <label class="field-label">首选执行节点（可选）</label>
        <select name="node_id">${nodeOptionsHtml}</select>
        <label class="field-label">角色专属纪律（可选）</label>
        <textarea name="prompt" rows="2" placeholder="每次该角色执行时自动附加的系统提示…"></textarea>
        <div class="row">
          <button type="submit" class="primary sm">保存角色</button>
          <button type="button" id="role-editor-reset" class="sm">重置</button>
          <button type="button" id="chat-tune-roles" class="sm">去对话调整</button>
        </div>
      </form>
    </details>`;

  const body = `
      ${rolesHtml}
      ${editorHtml}`;

  if (foldable) {
    return `
    <details class="panel-card drawer-fold" id="roles-card" data-drawer-fold="roles"${open ? ' open' : ''}>
      <summary><span>我的军团 (${roles.length})</span><span class="drawer-fold-meta">可视化 / 对话配置</span></summary>
      ${body}
    </details>`;
  }

  return `
    <section class="panel-card" id="roles-card">
      <h3><span>我的军团 (${roles.length})</span><span class="note">可视化 / 对话配置</span></h3>
      ${body}
    </section>`;
}

export function nodesCardHtml(nodes, { foldable = false, open = false, lastInstallCmd = '' } = {}) {
  const onlineCount = nodes.filter((n) => n.online).length;
  const nodesHtml = nodes.length
    ? nodes
        .map((n) => {
          const kindLabel = n.kind === 'cloud' ? '云端' : '本机';
          const parsed = parseCapabilities(n.capabilities);
          const engines =
            (n.effective_agents && n.effective_agents.length ? n.effective_agents : n.detected_agents) || [];
          const defEngine = n.effective_default_agent || n.default_agent || '';
          const enginesHtml = engines.length
            ? `<div class="engine-tags">${engines
                .map(
                  (ag) =>
                    `<span class="engine-tag${ag === defEngine ? ' is-default' : ''}">${esc(ag)}${ag === defEngine ? ' · 默认' : ''}</span>`,
                )
                .join('')}</div>`
            : '';
          const iso = parsed.isolation;
          const sbTag =
            parsed.sandbox === 'unsafe-full' || iso === 'direct'
              ? '<span class="engine-tag is-warn">全宿主机权限</span>'
              : iso === 'bwrap' || iso === 'seatbelt'
                ? `<span class="engine-tag">${parsed.sandbox === 'readonly' ? 'OS只读隔离' : 'OS工作区隔离'} (${esc(iso)})</span>`
                : parsed.sandbox === 'readonly'
                  ? '<span class="engine-tag">仅只读</span>'
                  : parsed.sandbox
                    ? '<span class="engine-tag">CLI内置限制</span>'
                    : '';
          const elevTag = parsed.elevated ? '<span class="engine-tag">支持单次放行</span>' : '';
          const sandboxTagsHtml = sbTag || elevTag ? `<div class="engine-tags">${sbTag}${elevTag}</div>` : '';
          const reposHtml = parsed.repos.length
            ? `<details class="node-repos"><summary>已发现仓库 (${parsed.repos.length})</summary><div class="repo-tags">${parsed.repos.map((r) => `<span class="repo-tag">${esc(r)}</span>`).join('')}</div></details>`
            : '';
          return `
        <div class="item">
          <div class="item-head">
            <span class="node-title">${esc(n.name)} <span class="badge">${kindLabel}</span></span>
            <span class="badge ${n.online ? 'ok' : ''}">${n.online ? '在线' : '离线'}</span>
          </div>
          ${parsed.summary ? `<div class="item-sub">${esc(parsed.summary)}</div>` : ''}
          ${enginesHtml}
          ${sandboxTagsHtml}
          ${reposHtml}
          <details class="node-repos">
            <summary>配置引擎</summary>
            <form class="edit-node-form mt-6" data-node-id="${esc(n.id)}">
              <div class="engine-checks">${engineCheckboxesHtml(n.allowed_agents || [], n.detected_agents || [])}</div>
              <div class="note mt-6">不勾选则自动开放该节点上报的全部引擎</div>
              <div class="row engine-row">
                <select name="default_agent" class="flex-1">${engineSelectOptions(n.default_agent || '')}</select>
                <button type="submit" class="primary sm">保存配置</button>
              </div>
            </form>
          </details>
          <div class="row">
            <button type="button" class="sm" data-rotate="${esc(n.id)}">重置令牌</button>
            <button type="button" class="sm danger" data-rm-node="${esc(n.id)}">移除</button>
          </div>
        </div>`;
        })
        .join('')
    : '<p class="note">尚未接入执行节点</p>';

  const body = `
      ${nodesHtml}
      <details class="node-repos mt-10" ${nodes.length === 0 ? 'open' : ''}>
        <summary>+ 添加新节点</summary>
        <form class="add-node-form mt-6">
          <div class="row">
            <input type="text" name="name" placeholder="输入节点名称" required class="flex-1">
            <select name="kind" class="w-kind">
              <option value="pc">本机</option>
              <option value="cloud">云端</option>
            </select>
            <button type="submit" class="primary sm">添加</button>
          </div>
          <div class="engine-checks mt-6">${engineCheckboxesHtml([], [])}</div>
          <div class="row engine-row">
            <select name="default_agent" class="flex-1">${engineSelectOptions('')}</select>
          </div>
        </form>
      </details>
      ${lastInstallCmd ? `<div class="install-box">${COPY_BTN_HTML}<strong>一次性接入命令：</strong><br><code>${esc(lastInstallCmd)}</code></div>` : ''}`;

  if (foldable) {
    return `
    <details class="panel-card drawer-fold" data-drawer-fold="nodes"${open ? ' open' : ''}>
      <summary><span>我的节点 (${nodes.length})</span><span class="drawer-fold-meta">${onlineCount} 在线</span></summary>
      ${body}
    </details>`;
  }

  return `
    <section class="panel-card">
      <h3>我的节点 (${nodes.length})</h3>
      ${body}
    </section>`;
}

export function bindNodeHandlers(root, { onRefresh, setLastInstallCmd }) {
  root.querySelectorAll('[data-rotate]').forEach((b) => {
    bindHoldAction(
      b,
      async () => {
        try {
          const r = await api(`/api/nodes/${b.dataset.rotate}/token`, { method: 'POST' });
          setLastInstallCmd(`AGENCT_NODE_TOKEN=${r.token}`);
          showToast('节点令牌已重置');
          renderAll();
        } catch (err) {
          showToast(err.message);
        }
      },
      { shortHint: '请长按「重置令牌」确认操作' },
    );
  });
  root.querySelectorAll('[data-rm-node]').forEach((b) => {
    bindHoldAction(
      b,
      async () => {
        try {
          await api(`/api/nodes/${b.dataset.rmNode}`, { method: 'DELETE' });
          showToast('已移除节点');
          await onRefresh();
        } catch (err) {
          showToast(err.message);
        }
      },
      { shortHint: '请长按「移除」确认删除节点' },
    );
  });
  root.querySelectorAll('.edit-node-form').forEach((form) => {
    form.onsubmit = async (ev) => {
      ev.preventDefault();
      const fd = new FormData(form);
      const nodeId = form.dataset.nodeId;
      const allowed = fd.getAll('engines').map(String).filter(Boolean);
      const def = String(fd.get('default_agent') || '').trim();
      try {
        await api(`/api/nodes/${nodeId}`, {
          method: 'PUT',
          body: { allowed_agents: allowed, default_agent: def },
        });
        showToast('节点引擎配置已更新');
        await onRefresh();
      } catch (err) {
        showToast(err.message);
      }
    };
  });
  root.querySelectorAll('.add-node-form').forEach((form) => {
    form.onsubmit = async (ev) => {
      ev.preventDefault();
      const fd = new FormData(form);
      const allowed = fd.getAll('engines').map(String).filter(Boolean);
      const def = String(fd.get('default_agent') || '').trim();
      try {
        const r = await api('/api/nodes', {
          method: 'POST',
          body: {
            name: fd.get('name'),
            kind: fd.get('kind'),
            allowed_agents: allowed,
            default_agent: def,
          },
        });
        setLastInstallCmd(r.install_unix);
        showToast('节点已创建，请复制下方接入命令');
        await onRefresh();
      } catch (err) {
        showToast(err.message);
      }
    };
  });
}


export function stripMdHeading(raw) {
  return String(raw || '')
    .replace(/^#\s*(SOUL\.md|MEMORY\.md)[^\n]*\n?/i, '')
    .trim();
}

