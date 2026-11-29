// Pending attachment strip, file picker, clipboard image paste, and drag-and-drop uploads.
import { api, esc, showToast } from './api.js';
import { fmtBytes } from './ui.js';
import { attachmentBadgeLabel, randomId } from './chat-helpers.js';

export function createAttachmentsController({ pillEl, inputEl, fileEl, attsEl, syncComposerState }) {
  let pendingAtts = [];

  function revokeAttachmentPreview(att) {
    if (att?.previewUrl) {
      try {
        URL.revokeObjectURL(att.previewUrl);
      } catch {
        // ignore
      }
    }
  }

  function renderPendingAtts() {
    if (!pendingAtts.length) {
      attsEl.classList.add('hide');
      attsEl.innerHTML = '';
      syncComposerState();
      return;
    }
    attsEl.classList.remove('hide');
    const ringCirc = 2 * Math.PI * 15;
    attsEl.innerHTML = pendingAtts
      .map((a, i) => {
        const badge = attachmentBadgeLabel(a);
        const visualHtml = a.previewUrl
          ? `<img class="att-thumb" src="${esc(a.previewUrl)}" alt=""><span class="att-badge">${esc(badge)}</span>`
          : `<span class="att-badge">${esc(badge)}</span>`;
        const pct = Math.max(0, Math.min(100, Number(a.progress) || 0));
        const metaText = a.uploading ? '上传中…' : fmtBytes(a.size_bytes);
        return `
          <div class="att-tile${a.uploading ? ' is-uploading' : ''}${a.previewUrl ? ' has-thumb' : ''}" data-att-idx="${i}">
            <span class="att-visual">
              ${visualHtml}
              <svg class="att-ring" viewBox="0 0 36 36" aria-hidden="true">
                <circle class="att-ring-track" cx="18" cy="18" r="15"/>
                <circle class="att-ring-fill" cx="18" cy="18" r="15" data-att-pct="${pct}"/>
              </svg>
            </span>
            <span class="att-info">
              <span class="att-name">${esc(a.name)}</span>
              <span class="att-meta">${esc(metaText)}</span>
            </span>
            <button type="button" class="att-rm-btn" data-rm="${i}" aria-label="移除附件">×</button>
          </div>`;
      })
      .join('');
    attsEl.querySelectorAll('.att-ring-fill').forEach((circle) => {
      const pct = Number(circle.dataset.attPct || 100);
      circle.style.setProperty('--att-circ', String(ringCirc));
      circle.style.setProperty('--att-dashoffset', String(ringCirc * (1 - pct / 100)));
    });
    attsEl.querySelectorAll('.att-thumb').forEach((img) => {
      img.addEventListener('error', () => {
        img.closest('.att-tile')?.classList.add('is-thumb-fallback');
      });
    });
    attsEl.querySelectorAll('[data-rm]').forEach((btn) => {
      btn.onclick = () => {
        const idx = Number(btn.dataset.rm);
        const [removed] = pendingAtts.splice(idx, 1);
        revokeAttachmentPreview(removed);
        renderPendingAtts();
      };
    });
    syncComposerState();
  }

  async function uploadFile(file, name = file.name) {
    if (file.size > 5 * 1024 * 1024) {
      showToast('附件不能超过 5 MiB');
      return;
    }
    const localId = randomId();
    const mime = file.type || 'text/plain';
    const previewUrl = mime.startsWith('image/') && typeof URL?.createObjectURL === 'function'
      ? URL.createObjectURL(file)
      : '';
    const entry = {
      localId,
      id: '',
      name,
      mime_type: mime,
      size_bytes: file.size || 0,
      previewUrl,
      uploading: true,
      progress: 28,
    };
    pendingAtts.push(entry);
    renderPendingAtts();

    try {
      const buf = await file.arrayBuffer();
      const stillQueued = pendingAtts.find((a) => a.localId === localId);
      if (!stillQueued) {
        revokeAttachmentPreview(entry);
        return;
      }
      stillQueued.progress = 68;
      renderPendingAtts();
      let binary = '';
      const bytes = new Uint8Array(buf);
      for (let i = 0; i < bytes.length; i += 8192) {
        binary += String.fromCharCode(...bytes.subarray(i, i + 8192));
      }
      const meta = await api('/api/attachments', {
        method: 'POST',
        body: {
          name,
          mime_type: mime,
          data_base64: btoa(binary),
        },
      });
      const target = pendingAtts.find((a) => a.localId === localId);
      if (!target) {
        revokeAttachmentPreview(entry);
        return;
      }
      target.id = meta.id;
      target.name = meta.name || name;
      target.mime_type = meta.mime_type || mime;
      target.size_bytes = meta.size_bytes || file.size || 0;
      target.progress = 100;
      target.uploading = false;
      renderPendingAtts();
      showToast(`已上传：${target.name}`);
    } catch (err) {
      const idx = pendingAtts.findIndex((a) => a.localId === localId);
      if (idx >= 0) {
        const [removed] = pendingAtts.splice(idx, 1);
        revokeAttachmentPreview(removed);
        renderPendingAtts();
      } else {
        revokeAttachmentPreview(entry);
      }
      showToast(`上传失败：${err.message}`);
    }
  }

  fileEl.onchange = async () => {
    const file = fileEl.files?.[0];
    fileEl.value = '';
    if (file) await uploadFile(file);
  };

  // Paste screenshots / copied images straight into the composer. Plain-text paste is untouched.
  const PASTE_IMAGE_TYPES = { 'image/png': 'png', 'image/jpeg': 'jpg', 'image/gif': 'gif', 'image/webp': 'webp' };
  inputEl.addEventListener('paste', async (ev) => {
    const images = Array.from(ev.clipboardData?.items || [])
      .filter((it) => it.kind === 'file' && PASTE_IMAGE_TYPES[it.type])
      .map((it) => it.getAsFile())
      .filter(Boolean);
    if (!images.length) return;
    ev.preventDefault();
    const stamp = new Date().toISOString().replace(/[-:T]/g, '').slice(0, 14);
    for (const [i, file] of images.entries()) {
      const suffix = images.length > 1 ? `-${i + 1}` : '';
      await uploadFile(file, `paste-${stamp}${suffix}.${PASTE_IMAGE_TYPES[file.type]}`);
    }
  });


  if (pillEl) {
    pillEl.addEventListener('dragover', (ev) => {
      if (ev.dataTransfer?.types?.includes('Files')) {
        ev.preventDefault();
        pillEl.classList.add('is-dragover');
      }
    });
    pillEl.addEventListener('dragleave', (ev) => {
      if (!pillEl.contains(ev.relatedTarget)) pillEl.classList.remove('is-dragover');
    });
    pillEl.addEventListener('drop', async (ev) => {
      pillEl.classList.remove('is-dragover');
      const files = Array.from(ev.dataTransfer?.files || []);
      if (!files.length) return;
      ev.preventDefault();
      for (const file of files.slice(0, 4)) await uploadFile(file);
    });
  }


  function hasPending() {
    return pendingAtts.length > 0;
  }

  function hasUploading() {
    return pendingAtts.some((a) => a.uploading);
  }

  function consumeMarkdownRefs() {
    if (!pendingAtts.length) return '';
    const refs = pendingAtts
      .map((a) =>
        a.mime_type.startsWith('image/')
          ? `![${a.name}](/api/attachments/${a.id})`
          : `[${a.name}](/api/attachments/${a.id})`,
      )
      .join('\n');
    pendingAtts.forEach(revokeAttachmentPreview);
    pendingAtts = [];
    renderPendingAtts();
    return refs;
  }

  return { hasPending, hasUploading, consumeMarkdownRefs, renderPendingAtts, uploadFile };
}
