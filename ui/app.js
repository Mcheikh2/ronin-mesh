// Ronin Mesh web UI. Plain JavaScript, no build step. Every text that comes from a device (names,
// paths, details) is inserted with textContent, never as HTML.
"use strict";

const PALETTE = ["#00843d", "#0057b8", "#d86018", "#7a4e2d", "#007c80", "#9e7c0c"];
const SIGNAL = "#d50f25";
const TOKEN_KEY = "ronin-mesh-token";
const SVG_NS = "http://www.w3.org/2000/svg";

// ---- token -------------------------------------------------------------------------------------

function takeToken() {
  const m = location.hash.match(/token=([0-9a-fA-F]+)/);
  if (!m) return false;
  sessionStorage.setItem(TOKEN_KEY, m[1]);
  history.replaceState(null, "", location.pathname + location.search);
  return true;
}
takeToken();
// The address with the token pasted into a tab that already shows the page: start again with it.
window.addEventListener("hashchange", () => { if (takeToken()) location.reload(); });
const token = sessionStorage.getItem(TOKEN_KEY);

// ---- helpers -----------------------------------------------------------------------------------

const $ = (id) => document.getElementById(id);

function h(tag, attrs, ...children) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v === null || v === undefined || v === false) continue;
    if (k === "class") el.className = v;
    else if (k === "text") el.textContent = v;
    else if (k.startsWith("on")) el.addEventListener(k.slice(2), v);
    else el.setAttribute(k, v === true ? "" : v);
  }
  for (const c of children.flat()) {
    if (c === null || c === undefined || c === false) continue;
    el.append(c instanceof Node ? c : document.createTextNode(String(c)));
  }
  return el;
}

function s(tag, attrs, ...children) {
  const el = document.createElementNS(SVG_NS, tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v === null || v === undefined) continue;
    if (k === "text") el.textContent = v;
    else el.setAttribute(k, v);
  }
  for (const c of children.flat()) if (c) el.append(c);
  return el;
}

function fmtBytes(n) {
  if (n === null || n === undefined) return "-";
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let i = 0;
  let v = n;
  while (v >= 1024 && i < units.length - 1) { v /= 1024; i++; }
  return (i === 0 ? String(Math.round(v)) : v.toFixed(v >= 100 ? 0 : 1)) + " " + units[i];
}
const fmtRate = (bps) => fmtBytes(Math.max(0, bps || 0)) + "/s";
const pad = (n) => String(n).padStart(2, "0");
function fmtTime(ms) {
  const d = new Date(ms);
  return pad(d.getHours()) + ":" + pad(d.getMinutes()) + ":" + pad(d.getSeconds());
}
function fmtDay(ms) {
  return new Date(ms).toLocaleDateString(undefined, { weekday: "long", day: "numeric", month: "long", year: "numeric" });
}
function fmtWhen(ms) {
  const d = new Date(ms);
  const today = new Date();
  const same = d.toDateString() === today.toDateString();
  return (same ? "today" : d.toLocaleDateString(undefined, { day: "numeric", month: "short" })) + " at " + fmtTime(ms);
}
function groupId(id) {
  return id ? id.match(/.{1,6}/g).join("-") : "";
}
function plural(n, one, many) { return n + " " + (n === 1 ? one : many); }
/** A long local path shortened to its first and last parts; the full path goes in a tooltip. */
function shortPath(p) {
  const parts = String(p).split(/[\\/]/).filter(Boolean);
  if (parts.length <= 4) return String(p);
  const sep = String(p).includes("\\") ? "\\" : "/";
  return parts[0] + sep + "\u2026" + sep + parts.slice(-3).join(sep);
}

async function api(path, body) {
  const opts = { headers: { Authorization: "Bearer " + token } };
  if (body !== undefined) {
    opts.method = "POST";
    opts.headers["Content-Type"] = "application/json";
    opts.body = JSON.stringify(body);
  }
  const res = await fetch(path, opts);
  const text = await res.text();
  let data = null;
  try { data = text ? JSON.parse(text) : null; } catch { data = null; }
  if (!res.ok) {
    const err = new Error((data && data.error) || "HTTP " + res.status);
    err.status = res.status;
    throw err;
  }
  return data;
}

function notice(text) {
  const n = $("notice");
  n.hidden = !text;
  n.textContent = text || "";
}

/** Replaces the children of `el` only when `key` changed, and keeps keyboard focus on the element
 *  with the same data-key afterwards. */
const lastKeys = new Map();
function renderIfChanged(el, key, build) {
  if (lastKeys.get(el.id) === key) return;
  lastKeys.set(el.id, key);
  const active = document.activeElement;
  const focusKey = active && el.contains(active) ? active.getAttribute("data-key") : null;
  el.replaceChildren(...[].concat(build()));
  if (focusKey) {
    const again = el.querySelector('[data-key="' + CSS.escape(focusKey) + '"]');
    if (again) again.focus();
  }
}

// ---- state -------------------------------------------------------------------------------------

let state = null;
let conflicts = [];
let historyEvents = [];
const folderColor = new Map();

function colorOf(folderId) {
  if (!folderColor.has(folderId)) folderColor.set(folderId, PALETTE[folderColor.size % PALETTE.length]);
  return folderColor.get(folderId);
}

async function refreshState() {
  try {
    state = await api("/api/state");
    notice(null);
    for (const f of [...state.folders].sort((a, b) => a.id.localeCompare(b.id))) colorOf(f.id);
    renderAll();
  } catch (e) {
    if (e.status === 401) {
      notice("This page needs its access token. Open the address printed by: ronin-mesh ui-url");
    } else {
      notice("The device does not answer (" + e.message + "). It may have stopped; start it with: ronin-mesh daemon");
    }
  }
}

async function refreshSlow() {
  if (!state) return;
  try {
    const folder = $("history-folder").value;
    const q = "/api/history?limit=150" + (folder ? "&folder=" + encodeURIComponent(folder) : "");
    [historyEvents, conflicts] = await Promise.all([api(q), api("/api/conflicts?all=true")]);
    renderHistory();
    renderConflicts();
  } catch { /* shown by refreshState */ }
}

function renderAll() {
  const d = state.device;
  $("me-name").textContent = d.name;
  $("me-id").textContent = d.grouped_id;
  document.title = d.name + " - Ronin Mesh";
  const open = state.conflicts_open;
  const badge = $("nav-conflicts");
  badge.hidden = open === 0;
  badge.textContent = open;
  badge.setAttribute("aria-label", plural(open, "open conflict", "open conflicts"));
  renderMap();
  renderDevices();
  renderFolders();
  renderTransfers();
  renderCharts();
  renderLimitPeers();
  renderFolderPeers();
  updatePairDialog();
}

// ---- network map -------------------------------------------------------------------------------

/** Offsets a polyline by `d` (positive: to the left of the direction of travel). */
function offsetPolyline(pts, d) {
  if (d === 0) return pts.map((p) => [p[0], p[1]]);
  const segs = [];
  for (let i = 0; i < pts.length - 1; i++) {
    const [x1, y1] = pts[i];
    const [x2, y2] = pts[i + 1];
    const len = Math.hypot(x2 - x1, y2 - y1) || 1;
    const nx = -(y2 - y1) / len;
    const ny = (x2 - x1) / len;
    segs.push([[x1 + nx * d, y1 + ny * d], [x2 + nx * d, y2 + ny * d]]);
  }
  const out = [segs[0][0]];
  for (let i = 0; i < segs.length - 1; i++) {
    const [a, b] = segs[i];
    const [c, e] = segs[i + 1];
    const den = (a[0] - b[0]) * (c[1] - e[1]) - (a[1] - b[1]) * (c[0] - e[0]);
    if (Math.abs(den) < 1e-9) { out.push(b); continue; }
    const t = ((a[0] - c[0]) * (c[1] - e[1]) - (a[1] - c[1]) * (c[0] - e[0])) / den;
    out.push([a[0] + t * (b[0] - a[0]), a[1] + t * (b[1] - a[1])]);
  }
  out.push(segs[segs.length - 1][1]);
  return out;
}

const pathD = (pts) => "M" + pts.map((p) => p[0].toFixed(1) + " " + p[1].toFixed(1)).join(" L");

function mapKey() {
  return JSON.stringify({
    me: state.device.name,
    peers: state.peers.map((p) => [p.id, p.name, p.connected, p.syncing, p.offered, p.address, p.sending,
      p.rate_in_bps > 2048]),
    t: state.transfers.map((t) => [t.folder, t.peer_id]),
    c: state.conflicts_open,
    reduce: matchMedia("(prefers-reduced-motion: reduce)").matches,
  });
}

function renderMap() {
  const svg = $("map");
  const key = mapKey();
  if (svg.dataset.key === key) return;
  svg.dataset.key = key;
  const reduce = matchMedia("(prefers-reduced-motion: reduce)").matches;
  const W = 760, H = 360;
  const me = { x: 118, y: H / 2 };
  const peers = state.peers;
  const n = peers.length;
  const top = n <= 1 ? H / 2 : 60;
  const bottom = n <= 1 ? H / 2 : H - 60;
  const lines = s("g", {});
  const stations = s("g", {});
  const markers = s("g", {});
  const labels = s("g", {});
  const gap = 9;
  // Every folder keeps one lane across the whole map, as a transit line keeps its track, so lines
  // that share the trunk out of this device run side by side instead of on top of each other.
  const drawnOf = (p) => {
    const syncing = p.connected ? p.syncing : [];
    return syncing.length ? syncing : (p.offered.length ? p.offered : [null]);
  };
  const laneIds = [];
  for (const f of state.folders) {
    if (peers.some((p) => drawnOf(p).includes(f.id))) laneIds.push(f.id);
  }
  const laneOffset = (fid) => {
    const k = fid === null ? -1 : laneIds.indexOf(fid);
    return k < 0 ? 0 : (k - (laneIds.length - 1) / 2) * gap;
  };

  peers.forEach((p, i) => {
    const y = n <= 1 ? H / 2 : top + (i * (bottom - top)) / (n - 1);
    const x = 600;
    const dy = y - me.y;
    const bend = 250;
    const base = Math.abs(dy) < 1
      ? [[me.x, me.y], [x, y]]
      : [[me.x, me.y], [bend, me.y], [bend + Math.abs(dy), y], [x, y]];
    const syncing = p.connected ? p.syncing : [];
    const drawn = drawnOf(p);
    drawn.forEach((fid, k) => {
      const pts = offsetPolyline(base, laneOffset(fid));
      const id = "route-" + i + "-" + k;
      const live = fid !== null && syncing.includes(fid);
      const attrs = { id, d: pathD(pts), fill: "none", "stroke-linecap": "round", "stroke-linejoin": "round" };
      if (live) {
        lines.append(s("path", { ...attrs, stroke: colorOf(fid), "stroke-width": 7 }));
      } else if (fid !== null) {
        lines.append(s("path", { ...attrs, stroke: "#9a9a9a", "stroke-width": 3, "stroke-dasharray": "2 7" }));
      } else {
        lines.append(s("path", { ...attrs, stroke: "#c4c4c4", "stroke-width": 2 }));
      }
      if (!live) return;
      // Markers: downloads travel from the peer to this device, uploads the other way.
      const down = state.transfers.some((t) => t.peer_id === p.id && t.folder === fid);
      const up = p.sending.includes(fid);
      for (const [dir, active] of [["down", down], ["up", up]]) {
        if (!active) continue;
        const count = reduce ? 1 : 3;
        for (let m = 0; m < count; m++) {
          const dot = s("circle", { r: 5, fill: "#0a0a0a", stroke: "#fff", "stroke-width": 2 });
          if (reduce) {
            const mid = pts[Math.floor(pts.length / 2)];
            dot.setAttribute("cx", mid[0]);
            dot.setAttribute("cy", mid[1]);
          } else {
            const anim = s("animateMotion", {
              dur: "2.4s",
              repeatCount: "indefinite",
              // Negative offsets: every marker is already under way, none waits at the origin.
              begin: (-m * 0.8).toFixed(1) + "s",
              keyPoints: dir === "down" ? "1;0" : "0;1",
              keyTimes: "0;1",
              calcMode: "linear",
            });
            const mp = s("mpath", {});
            mp.setAttributeNS("http://www.w3.org/1999/xlink", "href", "#" + id);
            mp.setAttribute("href", "#" + id);
            anim.append(mp);
            dot.append(anim);
          }
          markers.append(dot);
        }
      }
    });
    // Station.
    stations.append(s("circle", {
      cx: x, cy: y, r: 11, fill: "#fff",
      stroke: p.connected ? "#0a0a0a" : "#9a9a9a", "stroke-width": 5,
      "stroke-dasharray": p.connected ? null : "4 3",
    }));
    labels.append(s("text", { x: x + 22, y: y - 2, class: "station-label", text: p.name }));
    const sub = p.connected
      ? "online" + (p.syncing.length ? " · " + plural(p.syncing.length, "folder", "folders") : " · no common folder")
      : "offline";
    labels.append(s("text", { x: x + 22, y: y + 15, class: "station-sub", text: sub }));
  });

  // This device: an interchange.
  const tall = Math.max(52, (Math.max(1, laneIds.length) - 1) * gap + 30);
  stations.append(s("rect", { x: me.x - 15, y: me.y - tall / 2, width: 30, height: tall, rx: 15, fill: "#fff", stroke: "#0a0a0a", "stroke-width": 6 }));
  labels.append(s("text", { x: me.x - 30, y: me.y + 5, "text-anchor": "end", class: "station-label", text: state.device.name }));
  labels.append(s("text", { x: me.x - 30, y: me.y + 22, "text-anchor": "end", class: "station-sub", text: "this device" }));
  if (state.conflicts_open > 0) {
    const cx = me.x, cy = me.y + tall / 2 + 24;
    labels.append(s("rect", { x: cx - 11, y: cy - 11, width: 22, height: 22, fill: SIGNAL, transform: "rotate(45 " + cx + " " + cy + ")" }));
    labels.append(s("text", { x: cx, y: cy + 4.5, "text-anchor": "middle", class: "signal-text", text: String(state.conflicts_open) }));
  }
  if (n === 0) {
    labels.append(s("text", { x: 300, y: H / 2 + 5, class: "station-sub", text: "No paired devices yet. Invite one to draw the first line." }));
  }
  svg.replaceChildren(lines, markers, stations, labels);

  // Text alternative and legend.
  const online = peers.filter((p) => p.connected).length;
  const moving = state.transfers.length;
  $("map-desc").textContent =
    state.device.name + " with " + plural(n, "paired device", "paired devices") + ", " + online + " online" +
    (moving ? "; " + plural(moving, "file", "files") + " arriving" : "") +
    (state.conflicts_open ? "; " + plural(state.conflicts_open, "open conflict", "open conflicts") : "") + ".";
  const legend = $("legend");
  const keys = state.folders.map((f) => {
    const sw = h("span", { class: "swatch", "aria-hidden": "true" });
    sw.style.background = colorOf(f.id);
    return h("li", {}, sw, f.id);
  });
  // The dashed key only when a dashed line is on the map.
  if (peers.some((p) => !(p.connected && p.syncing.length) && p.offered.length)) {
    keys.push(h("li", {}, h("span", { class: "swatch offered", "aria-hidden": "true" }), "offered, not added there"));
  }
  legend.replaceChildren(...keys);
}

// ---- devices -----------------------------------------------------------------------------------

function renderDevices() {
  const peers = state.peers;
  renderIfChanged($("device-list"), JSON.stringify([state.device.name, peers.map((p) => [p.id, p.name, p.connected, p.address, Math.round(p.rate_out_bps / 1024), Math.round(p.rate_in_bps / 1024), p.effective_limit_bps])]), () => {
    const me = h("li", {},
      h("span", { class: "station me", "aria-hidden": "true" }),
      h("span", { class: "dev-name" }, state.device.name),
      h("span", { class: "dev-state" }, "this device"),
      h("span", { class: "dev-meta" }, "sync " + state.device.listen + " · discovery " + state.device.discovery));
    if (!peers.length) return [me, h("li", { class: "empty" }, "No paired devices.")];
    return [me, ...peers.map((p) => h("li", {},
      h("span", { class: "station" + (p.connected ? "" : " offline"), "aria-hidden": "true" }),
      h("span", { class: "dev-name" }, p.name),
      h("span", { class: "dev-state" + (p.connected ? "" : " offline") }, p.connected ? "online" : "offline"),
      h("span", { class: "dev-meta" },
        (p.address || "address unknown") + " · up " + fmtRate(p.rate_out_bps) + " · down " + fmtRate(p.rate_in_bps) +
        " · " + (p.effective_limit_bps ? "limit " + fmtRate(p.effective_limit_bps) : "no limit"),
        h("br"), h("span", { class: "mono" }, groupId(p.id)), " · paired with digits " + p.sas)))];
  });
  const nearby = state.nearby;
  $("nearby-hint").textContent = state.device.discovery === "off"
    ? "Discovery is off on this device."
    : nearby.length ? "Seen through " + state.device.discovery + " discovery." : "No other device seen through " + state.device.discovery + " discovery.";
  renderIfChanged($("nearby-list"), JSON.stringify(nearby), () => nearby.map((n) => h("li", {},
    h("span", {}, h("strong", {}, n.name), " ", h("span", { class: "hint" }, n.address)),
    n.paired ? h("span", { class: "tag" }, "paired")
      : h("button", { type: "button", class: "small", "data-key": "join-" + n.id, onclick: () => openJoin(n.id) },
        n.pairing_open ? "Join (inviting)" : "Join"))));
}

// ---- folders and transfers ---------------------------------------------------------------------

function folderState(f) {
  const parts = [];
  if (f.need_files) parts.push("Receiving " + plural(f.need_files, "file", "files") + ", " + fmtBytes(f.need_bytes));
  if (f.blocked_files) parts.push(plural(f.blocked_files, "file", "files") + " waiting");
  return parts.length ? parts.join(" · ") : "In sync";
}

function renderFolders() {
  const list = $("folder-list");
  renderIfChanged(list, JSON.stringify(state.folders), () => {
    if (!state.folders.length) return h("li", { class: "empty" }, "No folder shared yet.");
    return state.folders.map((f) => {
      const chip = h("span", { class: "line-chip", "aria-hidden": "true" },
        h("span", { class: "bar" }), h("span", { class: "dot l" }), h("span", { class: "dot r" }));
      chip.firstChild.style.background = colorOf(f.id);
      const who = f.peers.length
        ? "shared with " + f.peers.map((id) => (state.peers.find((p) => p.id === id) || { name: id.slice(0, 7) }).name).join(", ")
        : "shared with every paired device";
      return h("li", {},
        chip,
        h("span", { class: "folder-id" }, f.id),
        h("span", { class: "folder-stats" }, plural(f.files, "file", "files") + " · " + fmtBytes(f.bytes)),
        h("span", { class: "folder-path", title: f.path }, shortPath(f.path) + " · " + who),
        h("span", { class: "folder-state" }, folderState(f)),
        ...(f.blocked || []).slice(0, 3).map((b) =>
          h("span", { class: "folder-problem" }, h("strong", {}, "Waiting: "), b.path + ": " + b.reason)),
        f.error ? h("span", { class: "folder-problem" }, h("strong", {}, "Problem: "), f.error) : null);
    });
  });
  // The history filter lists the folders.
  const sel = $("history-folder");
  const want = ["", ...state.folders.map((f) => f.id)];
  const have = [...sel.options].map((o) => o.value);
  if (JSON.stringify(want) !== JSON.stringify(have)) {
    const cur = sel.value;
    sel.replaceChildren(h("option", { value: "" }, "All"), ...state.folders.map((f) => h("option", { value: f.id }, f.id)));
    sel.value = want.includes(cur) ? cur : "";
  }
}

function renderTransfers() {
  renderIfChanged($("transfer-list"), JSON.stringify(state.transfers), () => {
    if (!state.transfers.length) return h("li", { class: "empty" }, "Nothing is being transferred.");
    return state.transfers.map((t) => {
      const pct = t.size ? Math.min(100, (t.done * 100) / t.size) : 100;
      const fill = h("span", { class: "fill" });
      fill.style.width = pct.toFixed(1) + "%";
      fill.style.background = colorOf(t.folder);
      const bar = h("div", { class: "progress", role: "progressbar", "aria-valuemin": "0", "aria-valuemax": "100", "aria-valuenow": pct.toFixed(0), "aria-label": t.path }, fill);
      return h("li", {},
        h("div", { class: "transfer-top" }, h("strong", {}, t.folder + "/" + t.path), h("span", {}, pct.toFixed(0) + "%")),
        bar,
        h("div", { class: "transfer-meta" },
          fmtBytes(t.done) + " of " + fmtBytes(t.size) + " · from " + (t.peer_name || "-") + " · transferred " + fmtBytes(t.fetched) +
          " · reused " + fmtBytes(t.reused) + (t.resumed ? " · resumed " + fmtBytes(t.resumed) : "")));
    });
  });
}

// ---- conflicts ---------------------------------------------------------------------------------

async function resolve(id, choice, btn) {
  btn.disabled = true;
  try {
    await api("/api/conflicts/" + id + "/resolve", { choice });
    await refreshSlow();
    await refreshState();
  } catch (e) {
    notice("Could not resolve the conflict: " + e.message);
    btn.disabled = false;
  }
}

function choiceButton(c, choice, label, primary) {
  const b = h("button", { type: "button", class: primary ? "primary" : null, "data-key": "c" + c.id + choice }, label);
  b.addEventListener("click", () => resolve(c.id, choice, b));
  return b;
}

const parentOf = (p) => (p.includes("/") ? p.slice(0, p.lastIndexOf("/")) : "");

// A peer offers a name this computer cannot hold next to one it has: they differ only in letter case.
function nameConflict(c) {
  const fileLevel = parentOf(c.path) === parentOf(c.copy_path);
  const here = h("div", { class: "version" },
    h("h4", {}, "On this device"),
    c.current_exists
      ? h("div", {}, h("span", { class: "who" }, c.kept_by), " changed it " + fmtWhen(c.kept_ms))
      : h("div", {}, "No file has this name now."),
    h("div", { class: "file" }, c.path));
  const theirs = h("div", { class: "version copy" },
    h("h4", {}, "Not received"),
    h("div", {}, h("span", { class: "who" }, c.copy_by), " changed it " + fmtWhen(c.copy_ms)),
    h("div", { class: "file" }, c.copy_path));
  const explain = h("p", { class: "conflict-note" },
    "This computer treats " + c.copy_path + " and " + c.path + " as the same name, so only one of them can be here. " +
    (fileLevel ? "" : "The difference is in a folder name: " + c.copy_path + " can only move into the folder as spelt here. "));
  const choices = c.choice
    ? h("p", { class: "conflict-note" }, h("strong", {}, "Chosen: "),
      (c.choice === "keep-both" ? "keep both" : "use " + c.copy_path) + ". Carried out when " + c.copy_path + " has arrived from " + c.copy_by + ".")
    : h("div", { class: "choices", role: "group", "aria-label": "Choose for " + c.copy_path },
      choiceButton(c, "keep-current", "Keep " + c.path + " (" + c.copy_path + " is deleted elsewhere)", true),
      fileLevel ? choiceButton(c, "keep-copy", "Use " + c.copy_path + " instead", false) : null,
      choiceButton(c, "keep-both", fileLevel ? "Keep both (" + c.copy_path + " gets another name)" : "Move it into " + parentOf(c.path), false));
  return h("article", { class: "conflict", "aria-label": "Name clash on " + c.copy_path },
    h("div", { class: "conflict-head" },
      h("span", { class: "signal" }, "Name clash"),
      h("span", { class: "conflict-path" }, c.copy_path),
      h("span", { class: "conflict-folder" }, "folder " + c.folder + " · found " + fmtWhen(c.detected_ms))),
    h("div", { class: "versions" }, here, theirs),
    explain,
    choices);
}

function renderConflicts() {
  const open = conflicts.filter((c) => !c.resolved_ms);
  const done = conflicts.filter((c) => c.resolved_ms).slice(0, 4);
  renderIfChanged($("conflict-list"), JSON.stringify(conflicts), () => {
    const items = [];
    if (!open.length) items.push(h("p", { class: "empty" }, "No open conflicts."));
    for (const c of open) {
      if (c.kind === "case") {
        items.push(nameConflict(c));
        continue;
      }
      const current = h("div", { class: "version" },
        h("h4", {}, "Current version, keeps the name"),
        c.current_exists
          ? h("div", {}, h("span", { class: "who" }, c.kept_by), " changed it " + fmtWhen(c.kept_ms))
          : h("div", {}, "No file has this name now."),
        h("div", { class: "file" }, c.path));
      const copy = h("div", { class: "version copy" },
        h("h4", {}, "Conflict copy"),
        h("div", {}, h("span", { class: "who" }, c.copy_by), " changed it " + fmtWhen(c.copy_ms)),
        h("div", { class: "file" }, c.copy_path));
      const btn = (choice, label, primary) => {
        const b = h("button", { type: "button", class: primary ? "primary" : null, "data-key": "c" + c.id + choice }, label);
        b.addEventListener("click", () => resolve(c.id, choice, b));
        return b;
      };
      items.push(h("article", { class: "conflict", "aria-label": "Conflict on " + c.path },
        h("div", { class: "conflict-head" },
          h("span", { class: "signal" }, "Conflict"),
          h("span", { class: "conflict-path" }, c.path),
          h("span", { class: "conflict-folder" }, "folder " + c.folder + " · found " + fmtWhen(c.detected_ms))),
        h("div", { class: "versions" }, current, copy),
        h("div", { class: "choices", role: "group", "aria-label": "Choose for " + c.path },
          btn("keep-current", "Keep the current version", true),
          btn("keep-copy", "Keep the copy instead", false),
          btn("keep-both", "Keep both files", false))));
    }
    if (done.length) {
      items.push(h("h3", {}, "Recently resolved"));
      for (const c of done) {
        items.push(h("article", { class: "conflict resolved" },
          h("div", { class: "conflict-head" }, h("span", { class: "conflict-path" }, c.path),
            h("span", { class: "conflict-folder" }, "folder " + c.folder)),
          h("p", { class: "resolution" }, (c.resolution || "resolved") + " · " + fmtWhen(c.resolved_ms))));
      }
    }
    return items;
  });
}

// ---- history -----------------------------------------------------------------------------------

const KINDS = {
  "remote-create": ["Received", "filled"],
  "remote-modify": ["Updated", "filled"],
  "remote-delete": ["Deleted", "filled"],
  "local-create": ["Added", ""],
  "local-modify": ["Edited", ""],
  "local-delete": ["Deleted", ""],
  "conflict": ["Conflict", "signal"],
  "case-conflict": ["Name clash", "signal"],
  "conflict-resolved": ["Resolved", ""],
  "transfer-resumed": ["Resumed", ""],
  "paired": ["Paired", "filled"],
  "peer-connected": ["Connected", "minor"],
  "peer-disconnected": ["Disconnected", "minor"],
  "folder-added": ["Folder shared", "filled"],
  "folder-indexed": ["Folder indexed", ""],
  "limit-changed": ["Upload limit changed", "minor"],
  "invitation-opened": ["Invitation opened", "minor"],
  "index-refused": ["Refused", ""],
  "pairing-failed": ["Pairing failed", "minor"],
};

function eventTitle(e) {
  const [word, cls] = KINDS[e.kind] || [e.kind, "minor"];
  const where = e.path ? (e.folder ? e.folder + "/" : "") + e.path : e.folder || "";
  const who = e.device_name || "";
  let rest;
  switch (e.kind) {
    case "remote-create": case "remote-modify": rest = where + (who ? " from " + who : ""); break;
    case "remote-delete": rest = where + (who ? ", deleted on " + who : ""); break;
    case "local-create": case "local-modify": case "local-delete": rest = where + (who ? " on " + who : ""); break;
    case "paired": rest = "with " + who; break;
    case "peer-connected": case "peer-disconnected": rest = who; break;
    case "index-refused": rest = "an index entry from " + who; break;
    case "limit-changed": case "invitation-opened": rest = ""; break;
    case "folder-added": rest = e.folder || ""; break;
    default: rest = where || who;
  }
  return [word, rest, cls];
}

function renderHistory() {
  const list = $("history-list");
  renderIfChanged(list, JSON.stringify(historyEvents.map((e) => e.id)), () => {
    if (!historyEvents.length) return h("li", { class: "empty" }, "Nothing yet.");
    const out = [];
    let day = null;
    for (const e of historyEvents) {
      const d = new Date(e.at_ms).toDateString();
      if (d !== day) {
        day = d;
        out.push(h("li", { class: "t-day", "aria-hidden": "true" }, fmtDay(e.at_ms)));
      }
      const [word, rest, cls] = eventTitle(e);
      const stop = h("i", { class: cls || null });
      if (cls === "filled" && e.folder && folderColor.has(e.folder)) {
        stop.style.background = colorOf(e.folder);
        stop.style.borderColor = colorOf(e.folder);
      }
      const bytes = [];
      if (e.bytes_fetched !== null && e.bytes_fetched !== undefined) bytes.push(h("span", {}, "transferred ", h("b", {}, fmtBytes(e.bytes_fetched))));
      if (e.bytes_reused) bytes.push(h("span", {}, "reused ", h("b", {}, fmtBytes(e.bytes_reused))));
      if (e.bytes_resumed) bytes.push(h("span", {}, "resumed ", h("b", {}, fmtBytes(e.bytes_resumed))));
      out.push(h("li", {},
        h("span", { class: "t-time" }, fmtTime(e.at_ms)),
        h("span", { class: "t-stop", "aria-hidden": "true" }, stop),
        h("div", {},
          h("div", { class: "t-title" }, h("span", { class: "k" + (cls === "signal" ? " signal-word" : "") }, word), " " + rest),
          e.detail && !["remote-create", "remote-modify"].includes(e.kind)
            ? h("div", { class: "t-detail", title: e.kind === "folder-added" ? e.detail : null }, e.kind === "folder-added" ? shortPath(e.detail) : e.detail)
            : null,
          bytes.length ? h("div", { class: "t-bytes" }, bytes) : null)));
    }
    return out;
  });
}

// ---- bandwidth ---------------------------------------------------------------------------------

function chart(p) {
  const W = 640, H = 170, L = 78, R = 12, T = 14, B = 24;
  const now = Date.now();
  const span = 120000;
  const pts = p.samples.filter((x) => x[0] >= now - span);
  const limit = p.effective_limit_bps;
  const peak = Math.max(limit || 0, ...pts.map((x) => Math.max(x[1], x[2])), 64 * 1024);
  const [top, unit, unitName] = niceTop(peak * 1.15);
  const X = (t) => L + ((t - (now - span)) / span) * (W - L - R);
  const Y = (v) => T + (1 - v / top) * (H - T - B);
  const svg = s("svg", { viewBox: "0 0 " + W + " " + H, role: "img", "aria-label": "Upload and download rate with " + p.name + " over the last two minutes" });
  for (let i = 0; i <= 4; i++) {
    const v = (top * i) / 4;
    svg.append(s("line", { x1: L, x2: W - R, y1: Y(v), y2: Y(v), stroke: i === 0 ? "#0a0a0a" : "#e3e3e3", "stroke-width": i === 0 ? 2 : 1 }));
    svg.append(s("text", { x: L - 8, y: Y(v) + 4, "text-anchor": "end", class: "axis", text: +(v / unit).toFixed(2) + " " + unitName }));
  }
  for (const sec of [120, 90, 60, 30, 0]) {
    svg.append(s("text", { x: X(now - sec * 1000), y: H - 6, "text-anchor": "middle", class: "axis", text: sec ? "-" + sec + " s" : "now" }));
  }
  if (limit) {
    svg.append(s("line", { x1: L, x2: W - R, y1: Y(limit), y2: Y(limit), stroke: "#0a0a0a", "stroke-width": 2, "stroke-dasharray": "6 5" }));
    svg.append(s("text", { x: W - R, y: Y(limit) - 6, "text-anchor": "end", class: "lim-label", text: "limit " + fmtRate(limit) }));
  }
  // Samples come every half second while the device is connected; a longer gap means it was
  // offline, so the line breaks there instead of drawing a slope nobody measured.
  const runs = [];
  for (const x of pts) {
    const run = runs[runs.length - 1];
    if (run && x[0] - run[run.length - 1][0] <= 1600) run.push(x);
    else runs.push([x]);
  }
  for (let i = 1; i < runs.length; i++) {
    const a = X(runs[i - 1][runs[i - 1].length - 1][0]);
    const b = X(runs[i][0][0]);
    if (b - a < 6) continue;
    const secs = Math.round((runs[i][0][0] - runs[i - 1][runs[i - 1].length - 1][0]) / 1000);
    const band = s("rect", { x: a, y: T, width: b - a, height: H - T - B, fill: "#f2f2f2" });
    band.append(s("title", { text: "offline for " + secs + " s" }));
    svg.append(band);
    if (b - a > 54) svg.append(s("text", { x: (a + b) / 2, y: T + 14, "text-anchor": "middle", class: "axis", text: "offline" }));
  }
  const line = (idx, color, width) => {
    const d = runs.filter((r) => r.length >= 2).map((r) => pathD(r.map((x) => [X(x[0]), Y(x[idx])]))).join(" ");
    if (!d) return null;
    return s("path", { d, fill: "none", stroke: color, "stroke-width": width, "stroke-linejoin": "round" });
  };
  svg.append(line(2, "#8c8c8c", 2.5) || s("g"));
  svg.append(line(1, "#0a0a0a", 3.5) || s("g"));
  return svg;
}

/** A round top for the axis, in one unit: [top in bytes/s, unit, unit name]. */
function niceTop(v) {
  const units = [[1024 * 1024 * 1024, "GiB/s"], [1024 * 1024, "MiB/s"], [1024, "KiB/s"], [1, "B/s"]];
  const [unit, name] = units.find(([u]) => v >= u) || units[3];
  const x = v / unit;
  const steps = [1, 2, 3, 4, 5, 6, 8, 10, 12, 16, 20, 25, 30, 40, 50, 60, 80, 100, 120, 160, 200, 250, 300, 400, 500, 600, 800, 1000, 1200];
  return [(steps.find((st) => st >= x) || 1200) * unit, unit, name];
}

function renderCharts() {
  const wrap = $("bw-charts");
  if (!state.peers.length) {
    renderIfChanged(wrap, "none", () => h("p", { class: "empty" }, "Pair a device to see its traffic."));
    return;
  }
  lastKeys.delete(wrap.id);
  wrap.replaceChildren(...state.peers.map((p) => {
    const legendUp = h("span", { class: "swatch", "aria-hidden": "true" });
    legendUp.style.background = "#0a0a0a";
    const legendDown = h("span", { class: "swatch", "aria-hidden": "true" });
    legendDown.style.background = "#8c8c8c";
    return h("div", { class: "bw-card" },
      h("h4", {}, p.name, h("span", { class: "lim" }, p.effective_limit_bps ? "upload limit " + fmtRate(p.effective_limit_bps) + (p.limit_bps === null ? " (default)" : "") : "no upload limit")),
      h("div", { class: "bw-now" },
        h("span", {}, legendUp, " upload", h("b", {}, fmtRate(p.rate_out_bps))),
        h("span", {}, legendDown, " download", h("b", {}, fmtRate(p.rate_in_bps))),
        h("span", {}, "sent in total", h("b", {}, fmtBytes(p.bytes_out))),
        h("span", {}, "received in total", h("b", {}, fmtBytes(p.bytes_in)))),
      chart(p));
  }));
}

function renderLimitPeers() {
  const sel = $("lim-peer");
  const want = ["", ...state.peers.map((p) => p.id)];
  if (JSON.stringify(want) === JSON.stringify([...sel.options].map((o) => o.value))) return;
  const cur = sel.value;
  sel.replaceChildren(h("option", { value: "" }, "Every device (default)"), ...state.peers.map((p) => h("option", { value: p.id }, p.name)));
  sel.value = want.includes(cur) ? cur : "";
}

function parseRate(text) {
  const m = String(text).trim().match(/^(\d+(?:\.\d+)?)\s*([kmg]?)(i?)b?(?:\/s)?$/i);
  if (!m) return null;
  const n = parseFloat(m[1]);
  const base = m[3] ? 1024 : (m[2] ? 1000 : 1);
  const exp = { "": 0, k: 1, m: 2, g: 3 }[m[2].toLowerCase()];
  return Math.round(n * Math.pow(base, exp));
}

$("limit-form").addEventListener("submit", async (ev) => {
  ev.preventDefault();
  const msg = $("lim-msg");
  const bps = parseRate($("lim-rate").value);
  if (bps === null) {
    msg.textContent = "Write a rate such as 512KiB or 2MiB, or 0 for no limit.";
    $("lim-rate").setAttribute("aria-invalid", "true");
    $("lim-rate").focus();
    return;
  }
  $("lim-rate").removeAttribute("aria-invalid");
  const peer = $("lim-peer").value || null;
  try {
    await api("/api/limit", { bytes_per_sec: bps, peer });
    msg.textContent = (peer ? "Limit set for " + $("lim-peer").selectedOptions[0].textContent : "Default limit set") + ": " + (bps ? fmtRate(bps) : "no limit") + ".";
    refreshState();
  } catch (e) {
    msg.textContent = e.message;
  }
});

$("lim-default").addEventListener("click", async () => {
  const peer = $("lim-peer").value;
  const msg = $("lim-msg");
  if (!peer) { msg.textContent = "Choose a device first."; return; }
  try {
    await api("/api/limit", { bytes_per_sec: 0, peer, use_default: true });
    msg.textContent = $("lim-peer").selectedOptions[0].textContent + " now uses the default limit.";
    refreshState();
  } catch (e) {
    msg.textContent = e.message;
  }
});

// ---- share a folder ----------------------------------------------------------------------------

function renderFolderPeers() {
  const fs = $("af-peers");
  renderIfChanged(fs, JSON.stringify(state.peers.map((p) => [p.id, p.name])), () => {
    const kids = [h("legend", {}, "Share with")];
    if (!state.peers.length) kids.push(h("p", { class: "help" }, "Every device you pair later (none paired yet)."));
    else kids.push(h("p", { class: "help" }, "Leave all unticked to share with every paired device."));
    for (const p of state.peers) {
      kids.push(h("label", { class: "check" }, h("input", { type: "checkbox", value: p.id, "data-key": "peer-" + p.id }), p.name));
    }
    return kids;
  });
}

$("add-folder").addEventListener("submit", async (ev) => {
  ev.preventDefault();
  const msg = $("af-msg");
  const path = $("af-path").value.trim();
  const id = $("af-id").value.trim();
  if (!path || !id) {
    msg.textContent = "Give the folder's path and an id.";
    (path ? $("af-id") : $("af-path")).focus();
    return;
  }
  const peers = [...$("af-peers").querySelectorAll("input:checked")].map((i) => i.value);
  try {
    const row = await api("/api/folders", { path, id, peers });
    msg.textContent = "Sharing " + shortPath(row.path) + " as " + row.folder_id + ".";
    $("af-path").value = "";
    $("af-id").value = "";
    refreshState();
  } catch (e) {
    msg.textContent = e.message;
  }
});

$("history-folder").addEventListener("change", () => refreshSlow());

// ---- pairing dialog ----------------------------------------------------------------------------

const dialog = $("pair-dialog");
let pairMode = null;        // "invite" | "join"
let pairSession = null;     // session id followed by the dialog
let knownSessions = new Set();
let joinPrefill = null;

function openDialog(mode) {
  pairMode = mode;
  pairSession = null;
  knownSessions = new Set(((state && state.pairing.sessions) || []).map((x) => x.id));
  lastKeys.delete("pair-body");
  if (!dialog.open) dialog.showModal();
  updatePairDialog(true);
}

async function openInvite() {
  try {
    await api("/api/pair/invite", {});
    await refreshState();
  } catch (e) {
    notice("Could not open an invitation: " + e.message);
    return;
  }
  openDialog("invite");
}

function openJoin(deviceId) {
  joinPrefill = deviceId || null;
  openDialog("join");
}

$("invite-btn").addEventListener("click", openInvite);
$("join-btn").addEventListener("click", () => openJoin(null));
$("pair-close").addEventListener("click", () => dialog.close());
dialog.addEventListener("close", async () => {
  if (pairMode === "invite" && !pairSession) {
    try { await api("/api/pair/invite/close", {}); } catch { /* ignore */ }
  }
  pairMode = null;
  pairSession = null;
  refreshState();
});

function currentSession() {
  if (!state) return null;
  const sessions = state.pairing.sessions;
  if (pairSession !== null) return sessions.find((x) => x.id === pairSession) || null;
  if (pairMode === "invite") {
    const fresh = sessions.find((x) => x.role === "inviter" && !knownSessions.has(x.id));
    if (fresh) pairSession = fresh.id;
    return fresh || null;
  }
  return null;
}

function updatePairDialog(force) {
  if (!dialog.open || !state) return;
  const body = $("pair-body");
  const sess = currentSession();
  const inv = state.pairing.invitation;
  const key = JSON.stringify([pairMode, sess, inv && [inv.code, inv.attempts_left], pairMode === "join" && !sess ? state.nearby : null]);
  if (force) lastKeys.delete("pair-body");
  else if (lastKeys.get("pair-body") === key) return;
  if (sess) {
    $("pair-title").textContent = "Compare the digits";
    renderIfChanged(body, key, () => sessionView(sess));
  } else if (pairMode === "invite") {
    $("pair-title").textContent = "Invite a device";
    renderIfChanged(body, key, () => inviteView(inv));
  } else {
    $("pair-title").textContent = "Join a device";
    renderIfChanged(body, key, () => joinView());
  }
}

function inviteView(inv) {
  if (!inv) {
    return [h("p", {}, "The invitation is closed (it expired or used its five attempts)."),
      h("button", { type: "button", class: "primary", "data-key": "reopen", onclick: openInvite }, "Open a new invitation")];
  }
  const until = new Date(inv.expires_ms);
  return [
    h("p", {}, "Give this code to the other device:"),
    h("div", { class: "big-code", "aria-label": "Pairing code " + inv.code.split("").join(" ") }, inv.formatted),
    h("p", { class: "hint" }, "Valid until " + pad(until.getHours()) + ":" + pad(until.getMinutes()) + " · " + plural(inv.attempts_left, "attempt", "attempts") + " left · this device: " + state.device.listen),
    h("ol", { class: "pair-steps" },
      h("li", {}, "On the other device choose Join a device, or run: ronin-mesh pair join " + inv.formatted + " --addr " + state.device.listen),
      h("li", {}, "Both devices then show six digits. Pair only if they are the same.")),
    h("p", { class: "status-line", role: "status" }, "Waiting for the other device..."),
  ];
}

function joinView() {
  const form = h("form", { novalidate: true });
  const codeIn = h("input", { id: "j-code", inputmode: "numeric", autocomplete: "off", "aria-describedby": "j-code-help", placeholder: "1234-5678" });
  const sel = h("select", { id: "j-device" },
    h("option", { value: "" }, "Type an address instead"),
    ...state.nearby.filter((n) => !n.paired).map((n) => h("option", { value: n.id }, n.name + (n.pairing_open ? " (inviting)" : "") + " · " + n.address)));
  if (joinPrefill) sel.value = joinPrefill;
  const addr = h("input", { id: "j-addr", autocomplete: "off", spellcheck: "false", placeholder: "192.168.1.20:47223" });
  const msg = h("p", { class: "form-msg", role: "status", "aria-live": "polite" });
  form.append(
    h("label", { for: "j-code" }, "Code shown on the other device"), codeIn,
    h("p", { class: "help", id: "j-code-help" }, "Eight digits; spaces and dashes are ignored."),
    h("label", { for: "j-device" }, "Device"), sel,
    h("label", { for: "j-addr" }, "Or its address"), addr,
    h("div", { class: "row" }, h("button", { type: "submit", class: "primary" }, "Join")),
    msg);
  form.addEventListener("submit", async (ev) => {
    ev.preventDefault();
    const code = codeIn.value.replace(/[\s-]/g, "");
    if (!/^\d{8}$/.test(code)) {
      msg.textContent = "The code has eight digits.";
      codeIn.setAttribute("aria-invalid", "true");
      codeIn.focus();
      return;
    }
    const body = { code };
    if (sel.value) body.device_id = sel.value;
    else if (addr.value.trim()) body.address = addr.value.trim();
    else { msg.textContent = "Choose a device or type its address."; addr.focus(); return; }
    try {
      const r = await api("/api/pair/join", body);
      pairSession = r.session;
      await refreshState();
      updatePairDialog(true);
    } catch (e) {
      msg.textContent = e.message;
    }
  });
  setTimeout(() => codeIn.focus(), 0);
  return form;
}

function sessionView(sess) {
  const who = sess.peer_name || "the other device";
  switch (sess.phase) {
    case "connecting":
    case "verifying":
      return [h("p", { class: "status-line", role: "status" }, "Checking the code with " + who + "...")];
    case "awaiting-decision": {
      const digits = sess.sas || "";
      const decided = sess.local_decision;
      const parts = [
        h("p", {}, "Look at " + who + ". It shows six digits too."),
        h("div", { class: "sas-box" },
          h("div", { class: "sas", "aria-label": "Digits " + digits.replace(/\s/g, "").split("").join(" ") }, digits),
          h("div", { class: "hint" }, who + " · device " + groupId(sess.peer_id || "") + (sess.address ? " · " + sess.address : ""))),
      ];
      if (decided === true) {
        parts.push(h("p", { class: "status-line", role: "status" }, "Accepted here. Waiting for " + who + " to accept..."));
      } else {
        const yes = h("button", { type: "button", class: "primary", "data-key": "sas-yes" }, "Same digits: pair");
        const no = h("button", { type: "button", "data-key": "sas-no" }, "Different: cancel");
        yes.addEventListener("click", () => decide(sess.id, true, yes));
        no.addEventListener("click", () => decide(sess.id, false, no));
        parts.push(h("p", { class: "hint" }, "Different digits mean someone may be in the middle: cancel and start again."));
        parts.push(h("div", { class: "row" }, yes, no));
        setTimeout(() => yes.focus(), 0);
      }
      return parts;
    }
    case "paired":
      return [h("p", { class: "status-line", role: "status" }, "Paired with " + who + "."),
        h("p", { class: "hint" }, "Share a folder with the same id on both devices to start syncing."),
        h("button", { type: "button", class: "primary", "data-key": "done", onclick: () => dialog.close() }, "Done")];
    case "rejected":
      return [h("p", { class: "status-line", role: "status" }, "Not paired: the digits were not confirmed on both devices."),
        h("button", { type: "button", "data-key": "done", onclick: () => dialog.close() }, "Close")];
    default:
      return [h("p", { class: "status-line", role: "status" }, "Pairing failed: " + (sess.error || "unknown error") + "."),
        h("button", { type: "button", "data-key": "done", onclick: () => dialog.close() }, "Close")];
  }
}

async function decide(id, accept, btn) {
  btn.disabled = true;
  try {
    await api("/api/pair/" + id + "/decision", { accept });
    await refreshState();
    updatePairDialog(true);
  } catch (e) {
    notice("Could not send the decision: " + e.message);
    btn.disabled = false;
  }
}

// ---- start -------------------------------------------------------------------------------------

if (!token) {
  notice("This page needs its access token. Open the address printed by: ronin-mesh ui-url");
} else {
  refreshState().then(refreshSlow);
  setInterval(refreshState, 1000);
  setInterval(refreshSlow, 2000);
}
