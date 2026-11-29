// Slash (`/`) and `@` mention autocomplete controller for the chat composer.
import { esc } from './api.js';
import { playTap } from './sound.js';
import { buildSuggestCandidates } from './chat-helpers.js';

export function createSuggestController({ state, inputEl, suggestEl, syncComposerState }) {
  let isComposingInput = false;
  let suggestOpen = false;
  let suggestItems = [];
  let suggestIdx = 0;
  let suggestRange = null;

  function closeSuggest() {
    if (!suggestOpen && suggestEl?.classList.contains('hide')) return;
    suggestOpen = false;
    suggestItems = [];
    suggestRange = null;
    suggestEl?.classList.add('hide');
    if (suggestEl) suggestEl.innerHTML = '';
  }

  function syncSuggestSelection() {
    if (!suggestEl) return;
    const opts = Array.from(suggestEl.querySelectorAll('.suggest-item'));
    if (!opts.length) return;
    if (suggestIdx < 0 || suggestIdx >= opts.length) suggestIdx = 0;
    opts.forEach((el, i) => {
      const on = i === suggestIdx;
      el.classList.toggle('is-selected', on);
      el.setAttribute('aria-selected', String(on));
      if (on) el.scrollIntoView({ block: 'nearest' });
    });
  }

  function applySuggest(idx) {
    const item = suggestItems[idx];
    if (!item || !suggestRange) return;
    const val = inputEl.value;
    const next = val.slice(0, suggestRange.start) + item.insert + val.slice(suggestRange.end);
    const nextCaret = suggestRange.start + item.insert.length;
    inputEl.value = next;
    closeSuggest();
    syncComposerState();
    inputEl.focus();
    inputEl.setSelectionRange(nextCaret, nextCaret);
    playTap();
  }


  function updateSuggest() {
    if (!suggestEl || isComposingInput) return;
    const caret = inputEl.selectionStart ?? inputEl.value.length;
    if ((inputEl.selectionEnd ?? caret) !== caret) {
      closeSuggest();
      return;
    }
    const before = inputEl.value.slice(0, caret);
    let kind = '';
    let query = '';
    let start = 0;

    const slashMatch = before.match(/^\/([a-zA-Z0-9_-]*)$/);
    if (slashMatch) {
      kind = '/';
      query = slashMatch[1];
      start = 0;
    } else {
      const atMatch = before.match(/(?:^|[\s(（])@([^\s@]*)$/);
      if (atMatch) {
        kind = '@';
        query = atMatch[1];
        start = before.length - query.length - 1;
      }
    }

    if (!kind) {
      closeSuggest();
      return;
    }
    const groups = buildSuggestCandidates(state, kind, query);
    const flat = [];
    const htmlParts = [];
    for (const g of groups) {
      if (!g.items.length) continue;
      htmlParts.push(`<div class="suggest-group-title">${esc(g.label)}</div>`);
      for (const item of g.items) {
        const idx = flat.length;
        flat.push(item);
        htmlParts.push(`
          <button type="button" class="suggest-item${idx === 0 ? ' is-selected' : ''}" data-suggest-idx="${idx}" role="option" aria-selected="${idx === 0 ? 'true' : 'false'}">
            <span class="suggest-item-ic"><svg class="ic" viewBox="0 0 24 24" aria-hidden="true"><use href="${esc(item.icon)}"/></svg></span>
            <span class="suggest-item-body">
              <span class="suggest-item-title">${esc(item.title)}</span>
              ${item.sub ? `<span class="suggest-item-sub">${esc(item.sub)}</span>` : ''}
            </span>
            ${item.badge ? `<span class="badge">${esc(item.badge)}</span>` : ''}
          </button>`);
      }
    }
    if (!flat.length) {
      closeSuggest();
      return;
    }
    suggestOpen = true;
    suggestItems = flat;
    suggestIdx = 0;
    suggestRange = { start, end: caret };
    suggestEl.innerHTML = htmlParts.join('');
    suggestEl.classList.remove('hide');
  }

  suggestEl?.addEventListener('mousedown', (ev) => {
    ev.preventDefault();
  });
  suggestEl?.addEventListener('click', (ev) => {
    const btn = ev.target?.closest?.('.suggest-item');
    if (!btn) return;
    applySuggest(Number(btn.dataset.suggestIdx));
  });
  suggestEl?.addEventListener('pointermove', (ev) => {
    const btn = ev.target?.closest?.('.suggest-item');
    if (!btn) return;
    const idx = Number(btn.dataset.suggestIdx);
    if (Number.isFinite(idx) && idx !== suggestIdx) {
      suggestIdx = idx;
      syncSuggestSelection();
    }
  });

  inputEl.addEventListener('compositionstart', () => {
    isComposingInput = true;
  });
  inputEl.addEventListener('compositionend', () => {
    isComposingInput = false;
    updateSuggest();
  });
  inputEl.addEventListener('input', () => {
    syncComposerState();
    updateSuggest();
  });
  inputEl.addEventListener('click', updateSuggest);


  function handleKeydown(ev) {
    if (!suggestOpen) return false;
    if (ev.key === 'ArrowDown') {
      ev.preventDefault();
      suggestIdx = (suggestIdx + 1) % suggestItems.length;
      syncSuggestSelection();
      return true;
    }
    if (ev.key === 'ArrowUp') {
      ev.preventDefault();
      suggestIdx = (suggestIdx - 1 + suggestItems.length) % suggestItems.length;
      syncSuggestSelection();
      return true;
    }
    if ((ev.key === 'Tab' || (ev.key === 'Enter' && !ev.shiftKey)) && !ev.isComposing) {
      ev.preventDefault();
      applySuggest(suggestIdx);
      return true;
    }
    if (ev.key === 'Escape') {
      ev.preventDefault();
      ev.stopPropagation();
      closeSuggest();
      return true;
    }
    return false;
  }

  return { closeSuggest, updateSuggest, handleKeydown };
}
