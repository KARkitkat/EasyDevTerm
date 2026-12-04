// Session tabs + xterm.js lifecycle. One Terminal per session, created lazily
// and kept in a map keyed by session id.
import { invoke } from "./ipc.js";

const termArea = document.getElementById("term-area");
const tabbar = document.getElementById("tabbar");
const welcome = document.getElementById("welcome");

export const sessions = new Map(); // id -> {term, fit, wrap, info, ondata}

let activeId = null;

/// The AI badge: two four-pointed stars (big top-right, small bottom-left)
/// with blue-violet / teal-blue gradients. Shown on tabs an AI session is
/// attached to, and next to the settings button while MCP is running.
export const AI_BADGE_SVG = `<svg viewBox="0 0 16 16" width="14" height="14" class="ai-badge">
  <defs>
    <linearGradient class="aiG1" x1="0%" y1="100%" x2="100%" y2="0%">
      <stop offset="0%" stop-color="#4f9cf9"/><stop offset="100%" stop-color="#9d6bff"/>
    </linearGradient>
    <linearGradient class="aiG2" x1="0%" y1="100%" x2="100%" y2="0%">
      <stop offset="0%" stop-color="#5eead4"/><stop offset="100%" stop-color="#4f9cf9"/>
    </linearGradient>
  </defs>
  <path d="M10.5 2 L11.4 6.1 L15.5 7 L11.4 7.9 L10.5 12 L9.6 7.9 L5.5 7 L9.6 6.1 Z" class="fillG1"/>
  <path d="M4 8.5 L4.7 11.3 L7.5 12 L4.7 12.7 L4 15.5 L3.3 12.7 L0.5 12 L3.3 11.3 Z" class="fillG2"/>
</svg>`;

/// Set (on) or clear (off) the AI badge on a session's tab. Gradient ids must
/// be unique per SVG instance or browsers share the first definition - the
/// class-based CSS below sidesteps ids entirely (svg needs an xmlns-free
/// inline fill via CSS: fill uses the gradient by reference, so we build with
/// unique ids instead).
export function setAiBadge(id, on) {
  const s = sessions.get(id);
  if (!s || s.aiBadged === on) return;
  s.aiBadged = on;
  const existing = s.tab.querySelector(".ai-badge");
  if (!on) {
    existing?.remove();
    return;
  }
  if (existing) return;
  const uid = `aig${id}`;
  const svg = AI_BADGE_SVG
    .replace('class="ai-badge"', `class="ai-badge" title="此会话正被 AI 操作"`)
    .replaceAll('class="aiG1"', `id="${uid}g1"`)
    .replaceAll('class="aiG2"', `id="${uid}g2"`)
    .replaceAll('class="fillG1"', `fill="url(#${uid}g1)"`)
    .replaceAll('class="fillG2"', `fill="url(#${uid}g2)"`);
  s.tab.insertAdjacentHTML("afterbegin", svg);
}

/// Poll the backend mirror table and keep badges in sync. Called from
/// panels.js init alongside the settings-button badge poll.
export function pollAiBadges(invoke) {
  invoke("mcp_session_ids").then((ids) => {
    const set = new Set(ids);
    for (const [id, s] of sessions) {
      setAiBadge(id, set.has(id));
    }
    document.dispatchEvent(new CustomEvent("mcp-session-ids", { detail: ids }));
  }).catch(() => {});
}

export function getActiveSession() {
  return activeId != null ? sessions.get(activeId) : null;
}

export function sessionKind(id) {
  const s = sessions.get(id);
  return s ? s.kind : "serial";
}

export function onSessionData(cb) {
  sessions._dataCb = cb;
}

export function onSessionClose(cb) {
  sessions._closeCb = cb;
}

/// panels.js registers: (dead session record) => void. Fired on Enter.
export function onReconnect(cb) {
  sessions._reconnectCb = cb;
}

// Command assistant hooks: list serial sessions / write into one.
window.__devtermSerialSessions = () =>
  [...sessions.entries()]
    .filter(([, s]) => s.kind === "serial")
    .map(([id, s]) => ({ id, label: s.label }));
// All live sessions (any kind) for quick-command targeting.
window.__devtermAllSessions = () =>
  [...sessions.entries()].map(([id, s]) => ({ id, label: s.label, kind: s.kind }));
window.__devtermSendToSession = (id, text) => {
  const s = sessions.get(id);
  if (s) {
    // Send only over the transport: the device echoes the command back
    // naturally, so a local term.write here would duplicate it on screen
    // ("uname -a" appearing twice) and garble the prompt line.
    sessions._dataCb?.(id, text);
  }
};
/// Promise-flavored send for callers that need to know whether the write
/// went through. Resolves false when the session is gone/dead or errored.
window.__devtermSendToSessionPromise = async (id, text) => {
  const s = sessions.get(id);
  if (!s || s.dead) return false;
  try {
    await sessions._dataCb?.(id, text);
    return true;
  } catch (_) {
    return false;
  }
};
// Telnet session targets (label "telnet <ip>[:port]") for the browser.
window.__devtermTelnetIps = () =>
  [...sessions.values()]
    .filter((s) => s.kind === "telnet")
    .map((s) => s.label.replace(/^telnet\s+/, "").trim())
    .filter(Boolean);
// Info about the ACTIVE session (id + kind + ip + port) for panels.
// ip/port are stored on the session at creation (no label parsing).
window.__devtermActiveSession = () => {
  const s = getActiveSession();
  if (!s) return { id: null, kind: null, ip: null, port: null };
  const base = { id: activeId, kind: s.kind, ip: null, port: null };
  if (s.kind === "telnet") {
    let ip = s.ip;
    let port = s.port;
    if (!ip) {
      // legacy session created before meta existed: fall back to label
      const target = s.label.replace(/^telnet\s+/, "").trim();
      const [a, b] = target.split(":");
      ip = a;
      port = b ? parseInt(b, 10) : 23;
    }
    return { ...base, kind: "telnet", ip, port: port ?? 23 };
  }
  return base;
};

// Terminal appearance settings (applied to new terminals; live-updated on
// existing ones by applyTermAppearance). Kept in sync with config by panels.js.
export const termAppearance = { fontSize: 13, fg: "", bg: "" };

/// Apply UI font/zoom vars and terminal appearance everywhere. Called at
/// startup and whenever the settings panel saves appearance fields.
export function applyAppearance(ui) {
  const root = document.documentElement.style;
  // Zoom is native (WebView2 zoom factor via set_zoom), NOT CSS `zoom`:
  // xterm measures glyphs with offsetWidth (immune to CSS zoom) but maps
  // mouse/selection coords with getBoundingClientRect (scaled by it), so
  // CSS zoom made selection highlights drift off the text. The invoke is
  // fire-and-forget: settings_set already persisted the value.
  invoke("set_zoom", { zoom: ui.ui_zoom ?? 100 }).catch(() => {});
  root.setProperty("--ui-font-size", (ui.ui_font_size ? ui.ui_font_size : 13) + "px");
  root.setProperty("--ui-fg", ui.ui_fg || "");
  if (ui.ui_fg) root.setProperty("--fg", ui.ui_fg);

  termAppearance.fontSize = ui.term_font_size || 13;
  termAppearance.fg = ui.term_fg || "";
  termAppearance.bg = ui.term_bg || "";
  for (const s of sessions.values()) {
    applyTermAppearance(s.term);
  }
}

function applyTermAppearance(term) {
  const theme = { background: termAppearance.bg || "#1e1e1e", foreground: termAppearance.fg || "#d4d4d4" };
  term.options.fontSize = termAppearance.fontSize;
  term.options.theme = theme;
  // A fontSize change rebuilds the glyph grid: refit so cols/rows match the
  // new cell size, otherwise wide chars spill over the neighboring panel.
  const s = [...sessions.values()].find((x) => x.term === term);
  if (s) {
    requestAnimationFrame(() => {
      try { s.fit.fit(); } catch (_) {}
    });
  }
}

export function createSessionTab(id, label, kind = "serial", meta = {}) {
  let s = sessions.get(id);
  if (s) {
    activateSession(id);
    return s;
  }

  const wrap = document.createElement("div");
  wrap.className = "term-wrap";
  const termEl = document.createElement("div");
  termEl.className = "term-host";
  wrap.appendChild(termEl);

  const term = new Terminal({ // globalThis.Terminal from xterm.js UMD
    cursorBlink: true,
    fontSize: termAppearance.fontSize,
    fontFamily: "Consolas, 'Courier New', monospace",
    theme: {
      background: termAppearance.bg || "#1e1e1e",
      foreground: termAppearance.fg || "#d4d4d4",
    },
    scrollback: 10000,
  });
  const fit = new FitAddon.FitAddon();
  term.loadAddon(fit);
  term.open(termEl);
  term.onData((data) => {
    const cb = sessions._dataCb;
    const s = sessions.get(id);
    // A disconnected session's Enter opens a fresh connection in a new tab.
    if (s?.dead && data.includes("\r")) {
      sessions._reconnectCb?.(s);
      return;
    }
    if (cb && id === activeId) cb(id, data);
  });

  const tab = document.createElement("div");
  tab.className = "tab";
  tab.innerHTML = `<span class="tab-label"></span><span class="tab-close" title="关闭">✕</span>`;
  tab.querySelector(".tab-label").textContent = label;
  tab.addEventListener("click", () => activateSession(id));
  // Middle-click closes, like browser tabs. preventDefault on mousedown stops
  // Windows' autoscroll cursor (the circle) from ever appearing, which also
  // un-blocks the click; auxclick alone was unreliable in WebView2.
  tab.addEventListener("mousedown", (e) => {
    if (e.button === 1) e.preventDefault();
  });
  tab.addEventListener("auxclick", (e) => {
    if (e.button === 1) {
      e.stopPropagation();
      e.preventDefault();
      closeSession(id);
    }
  });
  tab.querySelector(".tab-close").addEventListener("click", (e) => {
    e.stopPropagation();
    closeSession(id);
  });

  termArea.insertBefore(wrap, welcome);
  tabbar.appendChild(tab);

  s = { term, fit, wrap, tab, label, kind, ip: meta.ip ?? null, port: meta.port ?? null, reconnectable: meta.reconnectable ?? null };
  sessions.set(id, s);
  activateSession(id);
  // AI-made connections carry the AI badge from birth so the user can tell
  // them apart from tabs they opened themselves.
  if (meta.viaMcp) setAiBadge(id, true);
  // Let the observer (and any layout) settle, then fit twice: once now and
  // once after fonts/layout settle - fixes the "half visible" first render.
  termArea.dispatchEvent(new CustomEvent("session-created", { detail: { wrap } }));
  requestAnimationFrame(() => {
    s.fit.fit();
    setTimeout(() => s.fit.fit(), 50);
  });
  return s;
}

export function activateSession(id) {
  const s = sessions.get(id);
  if (!s) return;
  activeId = id;
  for (const [sid, sess] of sessions) {
    sess.wrap.classList.toggle("active", sid === id);
    sess.tab.classList.toggle("active", sid === id);
  }
  welcome.style.display = "none";
  requestAnimationFrame(() => {
    s.fit.fit();
    s.term.focus();
  });
}

export function sessionWrite(id, bytes) {
  const s = sessions.get(id);
  if (s) s.term.write(bytes);
}

export function sessionState(id, state, reason) {
  const s = sessions.get(id);
  if (!s) return;
  if (state === "closed" || state === "error") {
    s.dead = true;
    s.tab.classList.add("disconnected");
    const hint = s.reconnectable ? " ── 按回车重新连接" : "";
    s.term.write(`\r\n\x1b[90m── 会话已断开${reason ? ": " + reason : ""}${hint} ──\x1b[0m\r\n`);
    if (activeId === id) s.term.focus();
  }
}

export async function closeSession(id) {
  const s = sessions.get(id);
  if (!s) return;
  const cb = sessions._closeCb;
  if (cb) await cb(id);
  s.term.dispose();
  s.wrap.remove();
  s.tab.remove();
  sessions.delete(id);
  if (activeId === id) {
    activeId = null;
    const rest = [...sessions.keys()];
    if (rest.length) activateSession(rest[rest.length - 1]);
    else welcome.style.display = "";
  }
}

// Refit whenever the terminal area itself resizes (panel open/close, window
// resize, tab bar wrapping). Observing the shared container is more reliable
// than observing individual wraps.
export function refitAll() {
  const s = getActiveSession();
  if (s) {
    try { s.fit.fit(); } catch (_) {}
  }
}
const ro = new ResizeObserver(refitAll);
ro.observe(termArea);
window.addEventListener("resize", refitAll);
// Vertical wheel over the tab bar scrolls it horizontally (deltaY -> left).
tabbar.addEventListener("wheel", (e) => {
  if (tabbar.scrollWidth <= tabbar.clientWidth) return;
  e.preventDefault();
  tabbar.scrollLeft += e.deltaY;
}, { passive: false });
