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
