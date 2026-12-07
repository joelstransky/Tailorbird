function sendIpc(action, payload = {}) {
  try {
    if (window.ipc && typeof window.ipc.postMessage === 'function') {
      window.ipc.postMessage(JSON.stringify(Object.assign({ action }, payload || {})));
      return true;
    }
  } catch (err) {
    console.error('IPC send error:', err);
  }
  return false;
}

function escapeHtml(str) {
  if (!str) return '';
  return String(str)
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#039;');
}

function escapeAttr(str) {
  if (!str) return '';
  return String(str)
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#039;');
}

function isSafeUrl(url) {
  if (!url || typeof url !== 'string') return false;
  const trimmed = url.trim();
  if (trimmed.startsWith('local://')) return true;
  try {
    const parsed = new URL(trimmed);
    return parsed.protocol === 'http:' || parsed.protocol === 'https:';
  } catch (_) {
    return false;
  }
}

function fallbackExecCopy(text, onSuccess, onError) {
  try {
    const temp = document.createElement('textarea');
    temp.value = text;
    temp.style.position = 'fixed';
    temp.style.left = '-9999px';
    temp.style.top = '0';
    temp.style.opacity = '0';
    temp.setAttribute('readonly', '');
    document.body.appendChild(temp);
    temp.focus();
    temp.select();
    temp.setSelectionRange(0, text.length);
    const ok = document.execCommand('copy');
    document.body.removeChild(temp);
    if (ok) {
      if (onSuccess) onSuccess();
    } else if (onError) {
      onError();
    }
  } catch (err) {
    if (onError) onError(err);
  }
}

function copyToClipboard(text, onSuccess, onError) {
  if (!text) return;

  // 1. Native IPC copy via Rust backend (immune to browser sandbox & focus restrictions)
  sendIpc('COPY_TO_CLIPBOARD', { text });

  let feedbackGiven = false;
  const finish = () => {
    if (!feedbackGiven) {
      feedbackGiven = true;
      if (onSuccess) onSuccess();
    }
  };

  // 2. Also execute browser-side copy if available
  if (navigator.clipboard && typeof navigator.clipboard.writeText === 'function') {
    navigator.clipboard.writeText(text)
      .then(finish)
      .catch(() => {
        fallbackExecCopy(text, finish, onError);
      });
  } else {
    fallbackExecCopy(text, finish, onError);
  }

  // Guarantee UI feedback even if browser clipboard API is unresponsive
  setTimeout(finish, 40);
}

function safeGetStorage(key) {
  try {
    if (typeof window !== 'undefined' && window.localStorage) {
      return window.localStorage.getItem(key);
    }
  } catch (_) {}
  return null;
}

function safeSetStorage(key, val) {
  try {
    if (typeof window !== 'undefined' && window.localStorage) {
      window.localStorage.setItem(key, val);
    }
  } catch (_) {}
}

const MCP_REVERT_ICON_SVG =
  '<svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" style="pointer-events:none;"><path d="M3 7v6h6"></path><path d="M21 17a9 9 0 0 0-9-9 9 9 0 0 0-6 2.3L3 13"></path></svg>';

function truncateRevertPreview(val, maxLen = 120) {
  if (val === undefined || val === null) return '(empty)';
  const s = String(val).trim();
  if (!s) return '(empty)';
  if (s.length <= maxLen) return s;
  return s.slice(0, maxLen - 1) + '…';
}

function setupMcpRevertPopover(options) {
  const getDetails = options && typeof options.getDetails === 'function' ? options.getDetails : () => null;
  const onRevert = options && typeof options.onRevert === 'function' ? options.onRevert : () => {};

  const popover = document.createElement('div');
  popover.id = 'mcpRevertPopover';
  popover.className = 'mcp-revert-popover';
  popover.setAttribute('role', 'tooltip');
  popover.style.display = 'none';
  document.body.appendChild(popover);

  let activeTrigger = null;
  let activeScope = null;
  let activeKey = null;
  let hideTimer = null;

  function clearHideTimer() {
    if (hideTimer) {
      clearTimeout(hideTimer);
      hideTimer = null;
    }
  }

  function hide() {
    clearHideTimer();
    popover.style.display = 'none';
    activeTrigger = null;
    activeScope = null;
    activeKey = null;
  }

  function scheduleHide() {
    clearHideTimer();
    hideTimer = setTimeout(hide, 180);
  }

  function positionPopover(trigger) {
    const rect = trigger.getBoundingClientRect();
    popover.style.visibility = 'hidden';
    popover.style.display = 'block';
    const popW = popover.offsetWidth || 220;
    const popH = popover.offsetHeight || 72;
    const margin = 8;

    let top = rect.bottom + 6;
    if (top + popH > window.innerHeight - margin && rect.top - popH - 6 >= margin) {
      top = rect.top - popH - 6;
    } else if (top + popH > window.innerHeight - margin) {
      top = Math.max(margin, window.innerHeight - popH - margin);
    }

    let left = rect.right - popW;
    if (left < margin) {
      left = rect.left;
    }
    if (left + popW > window.innerWidth - margin) {
      left = Math.max(margin, window.innerWidth - popW - margin);
    }

    popover.style.top = `${Math.round(top)}px`;
    popover.style.left = `${Math.round(left)}px`;
    popover.style.visibility = 'visible';
  }

  function showForTrigger(trigger) {
    if (!trigger) return;
    const scope = trigger.dataset.revertScope;
    const key = trigger.dataset.revertKey;
    if (!scope || !key) return;

    const details = getDetails(scope, key);
    if (!details) {
      hide();
      return;
    }

    clearHideTimer();
    activeTrigger = trigger;
    activeScope = scope;
    activeKey = key;

    popover.textContent = '';

    const headingEl = document.createElement('div');
    headingEl.className = 'mcp-revert-popover-heading' +
      (details.kind === 'added' ? ' is-added' : details.kind === 'changed' ? ' is-changed' : '');
    headingEl.textContent = details.heading || 'Last edited by MCP';
    popover.appendChild(headingEl);

    if (Array.isArray(details.rows) && details.rows.length > 0) {
      const bodyEl = document.createElement('div');
      bodyEl.className = 'mcp-revert-popover-body';
      details.rows.forEach((row) => {
        const line = document.createElement('div');
        line.className = 'mcp-revert-popover-line';
        if (row.label) {
          const lbl = document.createElement('span');
          lbl.className = 'mcp-revert-popover-label';
          lbl.textContent = row.label + ': ';
          line.appendChild(lbl);
        }
        const val = document.createElement('span');
        val.className = 'mcp-revert-popover-val';
        val.textContent = row.value;
        line.appendChild(val);
        bodyEl.appendChild(line);
      });
      popover.appendChild(bodyEl);
    }

    const actionsEl = document.createElement('div');
    actionsEl.className = 'mcp-revert-popover-actions';
    const revertBtn = document.createElement('button');
    revertBtn.type = 'button';
    revertBtn.className = 'mcp-revert-popover-btn';
    revertBtn.textContent = details.buttonLabel || 'Revert';
    revertBtn.addEventListener('click', (ev) => {
      ev.preventDefault();
      ev.stopPropagation();
      const s = activeScope;
      const k = activeKey;
      hide();
      if (s && k) {
        onRevert(s, k);
      }
    });
    actionsEl.appendChild(revertBtn);
    popover.appendChild(actionsEl);

    positionPopover(trigger);
  }

  document.addEventListener('mouseover', (e) => {
    const trigger = e.target && e.target.closest ? e.target.closest('.mcp-revert-trigger') : null;
    if (trigger) {
      showForTrigger(trigger);
    }
  });

  document.addEventListener('mouseout', (e) => {
    const trigger = e.target && e.target.closest ? e.target.closest('.mcp-revert-trigger') : null;
    if (trigger && trigger === activeTrigger) {
      const toEl = e.relatedTarget;
      if (toEl && (trigger.contains(toEl) || popover.contains(toEl))) {
        return;
      }
      scheduleHide();
    }
  });

  document.addEventListener('click', (e) => {
    const trigger = e.target && e.target.closest ? e.target.closest('.mcp-revert-trigger') : null;
    if (trigger) {
      e.preventDefault();
      e.stopPropagation();
      showForTrigger(trigger);
      return;
    }
    if (popover.style.display !== 'none' && !popover.contains(e.target)) {
      hide();
    }
  });

  popover.addEventListener('mouseenter', clearHideTimer);
  popover.addEventListener('mouseleave', scheduleHide);

  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && popover.style.display !== 'none') {
      hide();
    }
  });

  window.addEventListener('scroll', hide, true);
  window.addEventListener('resize', hide);

  return {
    hide,
    hideIfMatch(scope, key) {
      if (activeScope === scope && activeKey === key) {
        hide();
      }
    },
  };
}
