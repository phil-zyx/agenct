// Right Muse Drawer coordinator (Tasks/Nodes, SOUL/MEMORY, Settings Pane, Contacts).
import { api, esc } from './api.js';
import { playToggle } from './sound.js';
import { initDelegatedCopy } from './ui.js';
import { createSettingsPane } from './drawer-settings.js';
import { createSoulTab } from './drawer-soul.js';
import { createTasksTab } from './drawer-tasks.js';

export function initDrawer({ state, onRefresh, onMention, onPromptChat, onFilterThread, onClearThread }) {
  const bodyEl = document.getElementById('drawer-body');
  const settingsBody = document.getElementById('settings-body');
  const settingsTabsEl = document.getElementById('settings-tabs');
  const contactsList = document.getElementById('contacts-list');
  const tabBtns = Array.from(document.querySelectorAll('.muse-seg .tab'));
  initDelegatedCopy(bodyEl);
  initDelegatedCopy(settingsBody);

  let activeTab = 'tasks';
  const ctx = {
    integrationsLoaded: false,
    lastInstallCmd: '',
    lastImBindCode: '',
    integrations: { gitlab: null, im: null, models: null },
  };

  async function loadIntegrations() {
    try {
      const [gitlab, im, models] = await Promise.all([
        api('/api/integrations/gitlab'),
        api('/api/integrations/im'),
        api('/api/settings/models'),
      ]);
      ctx.integrations = { gitlab, im, models };
      ctx.integrationsLoaded = true;
    } catch {
      // ignore transient errors
    }
  }

  const { renderTasksTab, stopTaskElapsed } = createTasksTab({
    state,
    ctx,
    bodyEl,
    onRefresh,
    onPromptChat,
    onFilterThread,
    onClearThread,
  });
  const { renderSoulTab } = createSoulTab({ state, bodyEl, onRefresh });
  const { openSettings, renderSettingsPane } = createSettingsPane({
    state,
    ctx,
    settingsBody,
    settingsTabsEl,
    onRefresh,
    loadIntegrations,
  });

  tabBtns.forEach((btn, idx) => {
    btn.onclick = () => {
      if (activeTab === btn.dataset.tab) return;
      activeTab = btn.dataset.tab;
      if (btn.parentElement) btn.parentElement.dataset.activeIdx = String(idx);
      tabBtns.forEach((b) => {
        const on = b === btn;
        b.classList.toggle('on', on);
        b.setAttribute('aria-selected', String(on));
      });
      playToggle(true);
      renderDrawer();
    };
  });

  function renderContacts() {
    const contacts = state.contacts || [];
    contactsList.innerHTML = contacts.length
      ? contacts
          .map(
            (c) => `
          <button type="button" class="contact-item" data-peer="${esc(c.username)}">
            <strong>${esc(c.display_name)}</strong>
            <span class="note">@${esc(c.username)} · 点击发起协作</span>
          </button>`,
          )
          .join('')
      : '<p class="note">暂无其他同事登录</p>';

    contactsList.querySelectorAll('[data-peer]').forEach((btn) => {
      btn.onclick = () => onMention(btn.dataset.peer);
    });
  }

  function renderDrawer() {
    if (activeTab === 'tasks') renderTasksTab();
    else {
      stopTaskElapsed();
      renderSoulTab();
    }
  }

  function renderAll() {
    renderDrawer();
    renderSettingsPane();
    renderContacts();
  }

  function openTab(tabName) {
    const idx = tabBtns.findIndex((b) => b.dataset.tab === tabName);
    if (idx < 0) return;
    activeTab = tabName;
    const seg = tabBtns[idx].parentElement;
    if (seg) seg.dataset.activeIdx = String(idx);
    tabBtns.forEach((b, i) => {
      const on = i === idx;
      b.classList.toggle('on', on);
      b.setAttribute('aria-selected', String(on));
    });
    renderDrawer();
  }

  return { render: renderAll, loadIntegrations, renderSettingsPane, openSettings, openTab };
}
