// Pure chat formatting, attachment badge, node capability, and suggestion candidate helpers.

export function randomId() {
  if (typeof crypto.randomUUID === 'function') return crypto.randomUUID();
  const b = crypto.getRandomValues(new Uint8Array(16));
  return Array.from(b, (x) => x.toString(16).padStart(2, '0')).join('');
}


const stageLabels = new Map([
  ['connecting', '正在连接'],
  ['executing', '正在执行'],
  ['summarizing', '正在整理结果'],
  ['queued', '等待节点接单'],
  ['claimed by node', '节点已接单'],
  ['starting execution', '正在启动执行'],
]);

export function fmtDuration(secs) {
  const s = Math.max(0, Math.floor(secs));
  if (s < 60) return `${s} 秒`;
  if (s < 3600) return `${Math.floor(s / 60)} 分 ${s % 60} 秒`;
  return `${Math.floor(s / 3600)} 小时 ${Math.floor((s % 3600) / 60)} 分`;
}

export function fmtCompactDuration(secs) {
  const s = Math.max(0, Math.floor(secs));
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)}m${String(s % 60).padStart(2, '0')}s`;
  return `${Math.floor(s / 3600)}h${Math.floor((s % 3600) / 60)}m`;
}

export function humanizeStage(rawStage, status) {
  const st = String(rawStage || '').trim();
  const mapped = stageLabels.get(st.toLowerCase());
  if (mapped) return mapped;
  if (/^running\s+/i.test(st)) {
    const quiet = st.match(/（(已静默\s*[^）]+)）/);
    return quiet ? `正在执行 · ${quiet[1]}` : '正在执行';
  }
  return st || (status === 'queued' ? '等待节点接单' : '正在执行');
}


export function attachmentBadgeLabel(att) {
  const mime = String(att.mime_type || '').toLowerCase();
  const name = String(att.name || '').toLowerCase();
  if (mime.startsWith('image/')) return 'IMG';
  if (mime === 'application/pdf' || name.endsWith('.pdf')) return 'PDF';
  if (mime.includes('zip') || name.endsWith('.zip')) return 'ZIP';
  if (mime === 'application/json' || name.endsWith('.json')) return 'JSON';
  if (mime === 'text/markdown' || name.endsWith('.md')) return 'MD';
  if (mime === 'text/csv' || name.endsWith('.csv')) return 'CSV';
  if (mime.startsWith('text/') || name.endsWith('.txt')) return 'TXT';
  return 'FILE';
}


export function mergeById(older, newer) {
  if (!older.length) return newer;
  const seen = new Set(newer.map((m) => m.id));
  const head = older.filter((m) => m.id && !seen.has(m.id));
  return [...head, ...newer];
}


export function parseNodeCaps(raw) {
  const info = {};
  for (const part of String(raw || '').split('|')) {
    const idx = part.indexOf(':');
    if (idx <= 0) continue;
    info[part.slice(0, idx).trim().toLowerCase()] = part.slice(idx + 1).trim().toLowerCase();
  }
  return info;
}

export function nodeIsolationSummary(caps) {
  const sb = caps.sandbox || 'workspace-write';
  const iso = caps.isolation || '';
  if (sb === 'unsafe-full' || iso === 'direct') return '全宿主机权限';
  if (iso === 'bwrap' || iso === 'seatbelt') {
    return sb === 'readonly' ? `OS只读隔离 (${iso})` : `OS工作区隔离 (${iso})`;
  }
  if (sb === 'readonly') return '仅只读';
  return '';
}

export function engineScopeLabel(ag, caps) {
  if (nodeIsolationSummary(caps)) return '';
  if (ag === 'codex') return caps.codex_net === '1' ? 'OS沙箱·可联网' : 'OS沙箱·断网';
  if (ag === 'agy') return 'CLI终端沙箱';
  if (ag === 'claude') return 'CLI工具白名单';
  if (ag === 'opencode') return 'CLI目录限制';
  return '工作区沙箱';
}


export function buildSuggestCandidates(state, kind, query) {
  const q = query.toLowerCase();
  const groups = [];
  if (kind === '/') {
    const cmds = [];
    const myUid = state.user?.id;
    const hasElev = (state.tasks || []).some(
      (t) => (!myUid || t.owner_id === myUid) && t.status === 'pending' && t.sandbox === 'elevated',
    );
    if (hasElev) {
      cmds.push({
        title: '/approve',
        sub: '输入 6 位审批码单次放行挂起任务',
        badge: '待放行',
        icon: '#ic-shield',
        insert: '/approve ',
        search: 'approve 放行 审批',
      });
    }
    cmds.push({
      title: '/node',
      sub: '直接派发任务给在线执行节点',
      badge: '节点',
      icon: '#ic-bolt',
      insert: '/node ',
      search: 'node 节点 执行',
    });
    for (const r of state.roles || []) {
      cmds.push({
        title: `/node --role ${r.name}`,
        sub: r.description || `按 ${r.name} 角色规范派发（${r.agent || '默认'}）`,
        badge: r.sandbox === 'readonly' ? '只读角色' : '角色',
        icon: '#ic-spark',
        insert: `/node --role ${r.name} `,
        search: `node role ${r.name} ${r.description || ''}`,
      });
    }
    cmds.push(
      {
        title: '/role',
        sub: '通过对话新建或调整军团角色分工',
        badge: '军团',
        icon: '#ic-tuning',
        insert: '/role ',
        search: 'role 角色 军团',
      },
      {
        title: '/cron',
        sub: '插入每日定时汇报指令模板',
        badge: '定时',
        icon: '#ic-tasks',
        insert: '每天 18:30 帮我汇总今日进展并汇报：',
        search: 'cron 定时 汇报',
      },
      {
        title: '/memory',
        sub: '让管家整理并精简长期记忆',
        badge: '记忆',
        icon: '#ic-avatar',
        insert: '帮我整理并精简长期记忆，剔除已过时条目。',
        search: 'memory 记忆',
      },
    );
    const matched = q
      ? cmds.filter((c) => c.title.toLowerCase().includes(q) || c.search.toLowerCase().includes(q))
      : cmds;
    if (matched.length) groups.push({ label: '快捷指令', items: matched.slice(0, 7) });
    return groups;
  }

  const contacts = (state.contacts || [])
    .filter((c) => !q || `${c.username} ${c.display_name}`.toLowerCase().includes(q))
    .slice(0, 5)
    .map((c) => ({
      title: `@${c.username}`,
      sub: `${c.display_name} · 发起团队协作`,
      badge: '同事',
      icon: '#ic-contacts',
      insert: `@${c.username} `,
    }));
  if (contacts.length) groups.push({ label: '同事协作', items: contacts });

  const roles = (state.roles || [])
    .filter((r) => !q || `${r.name} ${r.description || ''}`.toLowerCase().includes(q))
    .slice(0, 5)
    .map((r) => ({
      title: r.name,
      sub: r.description || `${r.agent || '节点默认'}${r.sandbox === 'readonly' ? ' · 只读' : ''}`,
      badge: '角色',
      icon: '#ic-spark',
      insert: `请用 ${r.name} 角色处理：`,
    }));
  if (roles.length) groups.push({ label: '军团角色', items: roles });

  const nodes = (state.nodes || [])
    .filter((n) => !q || `${n.name} ${n.id}`.toLowerCase().includes(q))
    .slice(0, 4)
    .map((n) => ({
      title: n.name,
      sub: `${n.online ? '在线' : '离线'} · ${n.effective_default_agent || n.default_agent || 'auto'}`,
      badge: n.online ? '在线节点' : '离线节点',
      icon: '#ic-bolt',
      insert: `在节点 ${n.name} 上：`,
    }));
  if (nodes.length) groups.push({ label: '执行节点', items: nodes });
  return groups;
}

