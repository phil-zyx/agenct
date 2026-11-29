// SOUL.md / MEMORY.md editor, context budget meter, and 12-week activity heatmap tab.
import { AVATAR_CATALOG, api, esc, fmtTime, renderMarkdown, showToast } from './api.js';
import { renderBuddySvg } from './avatar.js';
import { playTap } from './sound.js';
import { fmtBytes } from './ui.js';
import { AUDIT_ACTION_LABEL, stripMdHeading } from './drawer-helpers.js';

export function createSoulTab({ state, bodyEl, onRefresh }) {
  function contextMeterCardHtml(p) {
    const s = state.context_stats || {};
    const soulBytes = Number.isFinite(s.soul_bytes) ? s.soul_bytes : (p.soul_md || '').length;
    const soulBudget = Number.isFinite(s.soul_budget_bytes) ? s.soul_budget_bytes : 1500;
    const memBytes = Number.isFinite(s.memory_bytes) ? s.memory_bytes : (p.memory_md || '').length;
    const memBudget = Number.isFinite(s.memory_budget_bytes) ? s.memory_budget_bytes : 4800;
    const summaryBytes = Number.isFinite(s.summary_bytes) ? s.summary_bytes : 0;
    const summaryBudget = Number.isFinite(s.summary_budget_bytes) ? s.summary_budget_bytes : 2000;
    const hasSummary = Boolean(s.has_rolling_summary);
    const uncompactedMsgs = Number.isFinite(s.uncompacted_messages)
      ? s.uncompacted_messages
      : (state.messages || []).length;
    const uncompactedBytes = Number.isFinite(s.uncompacted_bytes)
      ? s.uncompacted_bytes
      : (state.messages || []).reduce((acc, m) => acc + String(m.content || '').length, 0);
    const triggerMsgs = Number.isFinite(s.compact_trigger_messages) ? s.compact_trigger_messages : 18;
    const totalMsgs = Number.isFinite(s.total_messages) ? s.total_messages : (state.messages || []).length;

    const soulEffective = Math.min(soulBytes, soulBudget);
    const memEffective = Math.min(memBytes, memBudget);
    const summaryEffective = Math.min(summaryBytes, summaryBudget);
    const activeTotal = soulEffective + memEffective + summaryEffective + uncompactedBytes;
    const denom = Math.max(1, activeTotal);
    const pct = (v) => (v <= 0 ? 0 : Math.max(3, Math.round((v / denom) * 100)));
    const compactPct = Math.min(100, Math.round((uncompactedMsgs / Math.max(1, triggerMsgs)) * 100));

    const segments = [
      { key: 'soul', label: 'SOUL 人设', value: fmtBytes(soulBytes), cap: fmtBytes(soulBudget), width: pct(soulEffective) },
      { key: 'memory', label: 'MEMORY 记忆', value: fmtBytes(memBytes), cap: fmtBytes(memBudget), width: pct(memEffective) },
      { key: 'summary', label: '滚动摘要', value: hasSummary ? fmtBytes(summaryBytes) : '未触发', cap: fmtBytes(summaryBudget), width: pct(summaryEffective) },
      { key: 'recent', label: '未压缩对话', value: `${uncompactedMsgs} 条 · ${fmtBytes(uncompactedBytes)}`, cap: `满 ${triggerMsgs} 条触发压缩`, width: pct(uncompactedBytes) },
    ];

    return `
      <section class="panel-card context-meter-card" id="context-meter-card">
        <h3><span>上下文与记忆水位</span><span class="badge">${esc(fmtBytes(activeTotal))}</span></h3>
        <div class="ctx-meter-track" aria-label="上下文分段占比">
          ${segments
            .filter((seg) => seg.width > 0)
            .map((seg) => `<span class="ctx-seg ctx-seg-${seg.key}" data-seg-pct="${seg.width}" title="${esc(seg.label)}：${esc(seg.value)}"></span>`)
            .join('')}
        </div>
        <div class="ctx-legend">
          ${segments
            .map((seg) => `<span class="ctx-legend-item"><i class="ctx-dot ctx-dot-${seg.key}" aria-hidden="true"></i><span>${esc(seg.label)}</span></span>`)
            .join('')}
        </div>
        <div class="ctx-compact-row">
          <div class="ctx-compact-head">
            <span>近期原话（满 ${triggerMsgs} 条自动浓缩归档）</span>
            <span>当前 ${uncompactedMsgs} 条</span>
          </div>
          <div class="ctx-compact-track">
            <span class="ctx-compact-fill" data-seg-pct="${compactPct}"></span>
          </div>
        </div>
        <details class="node-repos mt-6">
          <summary>查看分层占用明细（累计 ${totalMsgs} 条对话 · ${(state.threads || []).length} 个活跃线程）</summary>
          <div class="ctx-breakdown mt-6">
            ${segments
              .map(
                (seg) => `
              <div class="ctx-breakdown-row">
                <span class="ctx-breakdown-name"><i class="ctx-dot ctx-dot-${seg.key}" aria-hidden="true"></i>${esc(seg.label)}</span>
                <span class="ctx-breakdown-val">${esc(seg.value)} <small class="muted">/ ${esc(seg.cap)}</small></span>
              </div>`,
              )
              .join('')}
          </div>
        </details>
      </section>`;
  }

  function activityHeatCardHtml() {
    const hm = state.activity_heatmap || {};
    const days = Array.isArray(hm.days) && hm.days.length === 84
      ? hm.days
      : Array.from({ length: 84 }, () => [0, 0, 0]);
    const todayDay = Number.isFinite(hm.today_day)
      ? hm.today_day
      : Math.floor((Date.now() / 1000 + 8 * 3600) / 86400);
    const startDay = Number.isFinite(hm.start_day) ? hm.start_day : todayDay - 83;
    const streak = Number(hm.streak_days || 0);
    const activeDays = Number(hm.active_days || 0);
    const totalChats = Number(hm.total_chats || 0);
    const totalTasks = Number(hm.total_tasks || 0);
    const totalCrons = Number(hm.total_crons || 0);

    const heatLevel = (sum) => {
      if (sum <= 0) return 0;
      if (sum <= 2) return 1;
      if (sum <= 5) return 2;
      if (sum <= 10) return 3;
      return 4;
    };

    const cellsHtml = days
      .map((counts, idx) => {
        const c = Array.isArray(counts) ? counts[0] || 0 : 0;
        const t = Array.isArray(counts) ? counts[1] || 0 : 0;
        const cr = Array.isArray(counts) ? counts[2] || 0 : 0;
        const sum = c + t + cr;
        const d = new Date((startDay + idx) * 86400 * 1000);
        const dateLabel = `${d.getUTCMonth() + 1}月${d.getUTCDate()}日`;
        const tip = sum > 0
          ? `${dateLabel}：${c} 轮对话 · ${t} 次节点 · ${cr} 次定时`
          : `${dateLabel}：无记录`;
        return `<button type="button" class="heat-cell" data-heat-level="${heatLevel(sum)}" data-heat-tip="${esc(tip)}" aria-label="${esc(tip)}" title="${esc(tip)}"></button>`;
      })
      .join('');

    return `
      <section class="panel-card activity-heat-card" id="activity-heat-card">
        <h3><span>7×24h 协作热力</span><span class="badge ${streak > 0 ? 'ok' : ''}">${streak > 0 ? `连续 ${streak} 天活跃` : `${activeDays} 天有记录`}</span></h3>
        <div class="heat-kpis">
          <span class="heat-kpi"><strong>${totalChats}</strong><small>对话轮数</small></span>
          <span class="heat-kpi"><strong>${totalTasks}</strong><small>节点完成</small></span>
          <span class="heat-kpi"><strong>${totalCrons}</strong><small>定时巡检</small></span>
        </div>
        <div class="heat-grid" role="group" aria-label="近 12 周每日活跃热力">${cellsHtml}</div>
        <div class="heat-foot">
          <span id="heat-readout" class="note">悬停方格查看每日明细</span>
          <span class="heat-legend" aria-hidden="true"><span>少</span><i data-heat-level="0"></i><i data-heat-level="1"></i><i data-heat-level="2"></i><i data-heat-level="3"></i><i data-heat-level="4"></i><span>多</span></span>
        </div>
      </section>`;
  }

  function renderSoulTab() {
    const p = state.profile || { name: 'Agenct', soul_md: '', memory_md: '', avatar_id: 'agenct', updated_at: 0 };
    const currentAvatar = p.avatar_id || 'agenct';
    const audits = state.audit_logs || [];
    const soulText = stripMdHeading(p.soul_md);
    const memText = stripMdHeading(p.memory_md);
    const updatedHint = p.updated_at ? `更新于 ${fmtTime(p.updated_at)}` : '系统自动维护';

    const avatarChoicesHtml = AVATAR_CATALOG.map((av) => {
      const selected = av.id === currentAvatar;
      const previewHtml = av.liveSvg
        ? `<span class="avatar-choice-buddy" data-agent-state="idle">${renderBuddySvg()}</span>`
        : `<img class="avatar-choice-img ${av.animated ? 'is-portrait' : ''}" src="${esc(av.src)}" alt="${esc(av.name)}" width="54" height="54" loading="lazy">`;
      const tagHtml = av.liveSvg
        ? '<span class="avatar-choice-tag">状态联动</span>'
        : av.animated
          ? '<span class="avatar-choice-tag">动态</span>'
          : '<span class="avatar-choice-tag muted">静态</span>';
      return `
        <button type="button" class="avatar-choice ${selected ? 'on' : ''}" data-pick-avatar="${esc(av.id)}" aria-pressed="${selected ? 'true' : 'false'}">
          <span class="avatar-choice-ring">${previewHtml}</span>
          <span class="avatar-choice-name">${esc(av.name)}</span>
          ${tagHtml}
        </button>`;
    }).join('');

    bodyEl.innerHTML = `
      <section class="panel-card">
        <h3><span>形象与动态头像</span><span class="note">点选即刻生效</span></h3>
        <div class="avatar-grid">${avatarChoicesHtml}</div>
      </section>

      ${contextMeterCardHtml(p)}

      <section class="panel-card">
        <h3><span>行事风格</span><span class="note">${esc(updatedHint)}</span></h3>
        <div class="memory-prose">${renderMarkdown(soulText || '默认干练直接风格')}</div>
      </section>

      <section class="panel-card">
        <h3>长期记忆</h3>
        <div class="memory-prose">${renderMarkdown(memText || '暂无长期记忆，聊天中告诉我即可自动记住。')}</div>
        <p class="note mt-10">无需手填：在对话中直接说「以后叫你…」「记住…」即可由系统自动更新。</p>
        <div class="row">
          <button type="button" id="chat-tune-memory" class="sm primary">去对话调整</button>
        </div>
        <details class="node-repos mt-10">
          <summary>手动修正（高级）</summary>
          <form id="brain-form" class="mt-6">
            <label class="field-label">管家命名</label>
            <input type="text" name="name" value="${esc(p.name)}" maxlength="48" required>
            <label class="field-label">SOUL</label>
            <textarea name="soul_md" rows="4">${esc(p.soul_md)}</textarea>
            <label class="field-label">MEMORY</label>
            <textarea name="memory_md" rows="5">${esc(p.memory_md)}</textarea>
            <div class="row"><button type="submit" class="primary sm">保存修正</button></div>
          </form>
        </details>
      </section>

      ${activityHeatCardHtml()}

      <section class="panel-card">
        <h3>最近动态</h3>
        ${
          audits.length
            ? audits
                .slice(0, 10)
                .map((a) => {
                  const act = AUDIT_ACTION_LABEL[a.action] || a.action;
                  return `
              <div class="item">
                <div class="item-head"><span>${esc(a.title)}</span><span class="note">${esc(fmtTime(a.created_at))}</span></div>
                <div class="item-sub">${esc(act)}${a.detail ? ` · ${esc(a.detail.slice(0, 60))}` : ''}</div>
              </div>`;
                })
                .join('')
            : '<p class="note">暂无记录</p>'
        }
      </section>`;

    bodyEl.querySelectorAll('[data-seg-pct]').forEach((el) => {
      el.style.width = `${el.dataset.segPct || 0}%`;
    });
    const heatReadout = document.getElementById('heat-readout');
    if (heatReadout) {
      bodyEl.querySelectorAll('.heat-cell').forEach((cell) => {
        const show = () => {
          heatReadout.textContent = cell.dataset.heatTip || '';
        };
        cell.addEventListener('pointerenter', show);
        cell.addEventListener('focus', show);
      });
    }

    bodyEl.querySelectorAll('[data-pick-avatar]').forEach((btn) => {
      btn.onclick = async () => {
        const id = btn.dataset.pickAvatar;
        if (!id || id === currentAvatar) return;
        playTap();
        try {
          await api('/api/brain', { method: 'PUT', body: { avatar_id: id } });
          const picked = AVATAR_CATALOG.find((a) => a.id === id);
          showToast(`已切换头像：${picked?.name || id}`);
          await onRefresh();
        } catch (err) {
          showToast(err.message);
        }
      };
    });

    document.getElementById('chat-tune-memory').onclick = () => {
      if (onPromptChat) onPromptChat('记住：');
    };

    document.getElementById('brain-form').onsubmit = async (ev) => {
      ev.preventDefault();
      const fd = new FormData(ev.target);
      await api('/api/brain', {
        method: 'PUT',
        body: { name: fd.get('name'), soul_md: fd.get('soul_md'), memory_md: fd.get('memory_md') },
      });
      showToast('已修正人设与记忆');
      await onRefresh();
    };
  }


  return { renderSoulTab };
}
