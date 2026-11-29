// Composer primary node & default CLI engine switcher pill.
import { api, esc, showToast } from './api.js';
import { playToggle, playWarn } from './sound.js';
import { engineScopeLabel, nodeIsolationSummary, parseNodeCaps } from './chat-helpers.js';

export function createEngineController({ state, engineWrap, engineBtn, engineLabel, engineMenu, onRefresh }) {
  function closeEngineMenu() {
    if (!engineMenu || !engineBtn) return;
    engineMenu.classList.add('hide');
    engineBtn.setAttribute('aria-expanded', 'false');
  }

  function primaryNode() {
    const nodes = state.nodes || [];
    return (
      nodes.find((n) => n.online && n.kind === 'pc') ||
      nodes.find((n) => n.online) ||
      nodes[0] ||
      null
    );
  }

  async function switchEngine(node, ag) {
    if (!node || !ag || ag === node.default_agent) return;
    try {
      await api(`/api/nodes/${encodeURIComponent(node.id)}`, {
        method: 'PUT',
        body: { default_agent: ag },
      });
      playToggle(true);
      showToast(`已将 ${node.name} 默认引擎切换为 ${ag}`);
      await onRefresh();
    } catch (err) {
      playWarn();
      showToast(err.message);
    }
  }


  function renderEnginePill() {
    if (!engineWrap || !engineBtn || !engineLabel || !engineMenu) return;
    const node = primaryNode();
    if (!node) {
      engineWrap.classList.add('hide');
      closeEngineMenu();
      return;
    }
    engineWrap.classList.remove('hide');
    engineWrap.classList.toggle('is-online', Boolean(node.online));
    const caps = parseNodeCaps(node.capabilities);
    const curDefault = node.effective_default_agent || node.default_agent || 'auto';
    engineLabel.innerHTML = `<span class="engine-node-name">${esc(node.name)} · </span><span>${esc(curDefault)}</span>`;

    const candidates = Array.from(
      new Set([
        ...(node.effective_agents || []),
        ...(node.detected_agents || []),
        'agy',
        'opencode',
        'codex',
        'claude',
      ]),
    ).filter(Boolean);
    const isoSummary = nodeIsolationSummary(caps);

    engineMenu.innerHTML = `
      <div class="engine-menu-head">
        <span>${esc(node.name)}</span>
        <span class="badge ${node.online ? 'ok' : ''}">${node.online ? '在线' : '离线'}</span>
      </div>
      ${isoSummary ? `<div class="engine-menu-sub">${esc(isoSummary)}</div>` : ''}
      ${candidates
        .map((ag) => {
          const active = ag === (node.default_agent || curDefault);
          const scope = engineScopeLabel(ag, caps);
          const scopeHtml = scope ? `<span class="engine-menu-scope">${esc(scope)}</span>` : '';
          return `<button type="button" class="engine-menu-opt${active ? ' on' : ''}" role="menuitemradio" aria-checked="${active ? 'true' : 'false'}" data-pick-engine="${esc(ag)}"><span>${esc(ag)}</span><span class="engine-menu-opt-meta">${scopeHtml}<span class="engine-menu-check">${active ? '✓' : ''}</span></span></button>`;
        })
        .join('')}`;

    engineMenu.querySelectorAll('[data-pick-engine]').forEach((btn) => {
      btn.onclick = async (ev) => {
        ev.stopPropagation();
        const ag = btn.dataset.pickEngine;
        closeEngineMenu();
        await switchEngine(node, ag);
      };
    });
  }

  engineBtn?.addEventListener('click', (ev) => {
    ev.stopPropagation();
    if (!engineMenu) return;
    const open = engineMenu.classList.contains('hide');
    engineMenu.classList.toggle('hide', !open);
    engineBtn.setAttribute('aria-expanded', String(open));
    playToggle(open);
  });

  return { primaryNode, switchEngine, renderEnginePill, closeEngineMenu };
}
