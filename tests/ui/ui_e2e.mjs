// End-to-end test of the real web UI, driven in the installed Google Chrome with playwright-core.
//
//   node tests/ui/ui_e2e.mjs [--bin target/release/ronin-mesh.exe] [--shots docs/screenshots]
//
// It starts three daemons on 127.0.0.1 (web UI 47220-47222, sync 47223-47225, discovery 47226-47228)
// with homes and folders under .scratch/ui/, builds a scenario through the HTTP API (pairing, shared
// folders, a conflict, a transfer under an upload limit), then uses alpha's page like a person:
// pairs charlie through the dialog (the code and the six digits are read from the page and typed
// into charlie's CLI), checks keyboard focus, labels and contrast, captures screenshots, resolves a
// conflict and sets a limit through the forms. Every process it started is stopped at the end; the
// devices' homes and folders stay in .scratch/ui/ for inspection until the next run.
//
// Exit code 0 when every check passed. Console errors on the page count as failures.

import { spawn, execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const project = path.resolve(here, "..", "..");
const toolsDir = process.env.RONIN_ROOT ? path.join(process.env.RONIN_ROOT, "tools") : path.resolve(project, "..", "..", "tools");
// playwright-core from this repository (npm install --no-save playwright-core) or the studio's tools/.
function loadPlaywright() {
  for (const base of [project, toolsDir]) {
    try {
      return createRequire(path.join(base, "package.json"))("playwright-core");
    } catch { /* try the next place */ }
  }
  throw new Error("playwright-core not found: run npm install --no-save playwright-core");
}
const { chromium } = loadPlaywright();

const args = Object.fromEntries(process.argv.slice(2).map((a, i, all) => a.startsWith("--") ? [a.slice(2), all[i + 1] && !all[i + 1].startsWith("--") ? all[i + 1] : true] : null).filter(Boolean));
const exe = process.platform === "win32" ? "ronin-mesh.exe" : "ronin-mesh";
const bin = path.resolve(project, args.bin || path.join("target", "debug", exe));
const shots = args.shots ? path.resolve(project, args.shots) : null;
const scratch = path.join(project, ".scratch", "ui");
const chromePath = process.env.CHROME_PATH || ["C:/Program Files/Google/Chrome/Application/chrome.exe", "C:/Program Files (x86)/Google/Chrome/Application/chrome.exe", "/usr/bin/google-chrome"].find((p) => fs.existsSync(p));

const results = [];
function check(name, ok, detail) {
  results.push({ name, ok: !!ok, detail: detail || "" });
  console.log((ok ? "ok    " : "FAIL  ") + name + (detail ? "  (" + detail + ")" : ""));
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
async function waitFor(what, fn, timeoutMs = 30000, every = 200) {
  const start = Date.now();
  for (;;) {
    let v;
    try { v = await fn(); } catch { v = null; }
    if (v) return v;
    if (Date.now() - start > timeoutMs) throw new Error("timed out waiting for: " + what);
    await sleep(every);
  }
}

// ---- devices -----------------------------------------------------------------------------------

class Device {
  constructor(i, name) {
    this.i = i;
    this.name = name;
    this.home = path.join(scratch, name + "-home");
    this.root = path.join(scratch, name);
    this.ui = 47220 + i;
    this.sync = "127.0.0.1:" + (47223 + i);
    this.proc = null;
  }
  cli(...a) {
    return execFileSync(bin, ["--home", this.home, ...a], { encoding: "utf8" });
  }
  init() {
    fs.mkdirSync(this.root, { recursive: true });
    this.cli("init", "--name", this.name, "--listen", this.sync, "--ui", "127.0.0.1:" + this.ui,
      "--discovery-port", String(47226 + this.i), "--discovery-ports", "47226,47227,47228");
    this.token = fs.readFileSync(path.join(this.home, "api.token"), "utf8").trim();
  }
  async start() {
    const log = fs.openSync(path.join(scratch, this.name + ".log"), "a");
    this.proc = spawn(bin, ["--home", this.home, "daemon"], { stdio: ["ignore", "pipe", log], env: { ...process.env, RONIN_MESH_LOG: "info" } });
    await new Promise((resolve, reject) => {
      const t = setTimeout(() => reject(new Error(this.name + " did not start")), 20000);
      this.proc.stdout.on("data", (d) => {
        if (String(d).includes("ready in")) { clearTimeout(t); resolve(); }
      });
      this.proc.on("exit", (c) => reject(new Error(this.name + " exited with " + c)));
    });
    this.proc.stdout.resume();
  }
  async api(p, body) {
    const opts = { headers: { Authorization: "Bearer " + this.token } };
    if (body !== undefined) { opts.method = "POST"; opts.headers["Content-Type"] = "application/json"; opts.body = JSON.stringify(body); }
    const res = await fetch("http://127.0.0.1:" + this.ui + p, opts);
    const data = await res.json().catch(() => null);
    if (!res.ok) throw new Error(p + ": " + ((data && data.error) || res.status));
    return data;
  }
  async stop() {
    if (!this.proc) return;
    const p = this.proc;
    this.proc = null;
    try { await this.api("/api/shutdown", {}); } catch { /* already gone */ }
    const done = p.exitCode !== null || await Promise.race([new Promise((r) => p.once("exit", () => r(true))), sleep(10000).then(() => false)]);
    if (!done) p.kill();
  }
  write(rel, data) {
    const f = path.join(this.root, rel);
    fs.mkdirSync(path.dirname(f), { recursive: true });
    fs.writeFileSync(f, data);
  }
  async share(folder, peers) {
    fs.mkdirSync(path.join(this.root, folder), { recursive: true });
    return this.api("/api/folders", { path: path.join(this.root, folder), id: folder, peers: peers || [] });
  }
  async id() { return (await this.api("/api/state")).device.id; }
}

function pseudoRandom(len, seed) {
  // xorshift32: fast, deterministic, incompressible enough for sync tests.
  const out = Buffer.alloc(len);
  let x = (Math.imul(seed, 2654435761) >>> 0) || 1;
  for (let i = 0; i + 4 <= len; i += 4) {
    x ^= x << 13; x >>>= 0;
    x ^= x >>> 17;
    x ^= x << 5; x >>>= 0;
    out.writeUInt32LE(x, i);
  }
  return out;
}

async function pairByApi(a, b) {
  const inv = await a.api("/api/pair/invite", {});
  const j = await b.api("/api/pair/join", { code: inv.code, address: a.sync });
  let sa;
  await waitFor("strings on " + a.name + " and " + b.name, async () => {
    const pa = await a.api("/api/pair");
    const pb = await b.api("/api/pair");
    sa = pa.sessions.find((x) => x.phase === "awaiting-decision" && x.local_decision === null);
    const sb = pb.sessions.find((x) => x.id === j.session && x.phase === "awaiting-decision");
    return sa && sb && sa.sas === sb.sas;
  });
  await a.api("/api/pair/" + sa.id + "/decision", { accept: true });
  await b.api("/api/pair/" + j.session + "/decision", { accept: true });
  await waitFor(a.name + " and " + b.name + " connected", async () => {
    const st = await a.api("/api/state");
    return st.peers.some((p) => p.name === b.name && p.connected);
  });
}

// ---- contrast ----------------------------------------------------------------------------------

function luminance([r, g, b]) {
  const f = (c) => { c /= 255; return c <= 0.03928 ? c / 12.92 : Math.pow((c + 0.055) / 1.055, 2.4); };
  return 0.2126 * f(r) + 0.7152 * f(g) + 0.0722 * f(b);
}
function contrast(a, b) {
  const [x, y] = [luminance(a), luminance(b)].sort((p, q) => q - p);
  return (x + 0.05) / (y + 0.05);
}
const rgb = (s) => (s.match(/\d+(\.\d+)?/g) || []).slice(0, 3).map(Number);

// ---- main --------------------------------------------------------------------------------------

const devices = [new Device(0, "alpha"), new Device(1, "bravo"), new Device(2, "charlie")];
const [alpha, bravo, charlie] = devices;
let browser;
const errors = [];
// Set while the test sends deliberately invalid input: the browser logs the API's 400 answers then.
let expectRefusals = false;

async function main() {
  if (!fs.existsSync(bin)) throw new Error("build first: " + bin);
  if (!chromePath) throw new Error("Google Chrome not found; set CHROME_PATH");
  fs.rmSync(scratch, { recursive: true, force: true });
  fs.mkdirSync(scratch, { recursive: true });
  if (shots) fs.mkdirSync(shots, { recursive: true });

  // Test data, generated here.
  alpha.write("notes/plan.md", "# Plan\n\n- Pack the boxes\n- Book the van\n");
  alpha.write("notes/ideas.md", "# Ideas\n\nA garden on the roof.\n");
  alpha.write("notes/recipes/bread.md", "500 g flour, 350 g water, 10 g salt, 3 g yeast.\n");
  alpha.write("photos/2026-11-harbour/IMG_0412.raw", pseudoRandom(3 * 1024 * 1024, 1));
  alpha.write("photos/2026-11-harbour/IMG_0413.raw", pseudoRandom(3 * 1024 * 1024, 2));
  alpha.write("projects/atlas/README.md", "# Atlas\n\nSurvey notes.\n");
  alpha.write("projects/atlas/survey.csv", "site,lat,lon\nA,51.5,-0.12\nB,48.85,2.35\n");
  for (const d of devices) d.init();
  for (const d of devices) await d.start();
  check("three daemons start", true);

  await pairByApi(alpha, bravo);
  await pairByApi(bravo, charlie);
  check("pairing through the API (alpha-bravo, bravo-charlie)", true);
  // Alpha holds its uploads to bravo at 1 MiB/s from the start.
  await alpha.api("/api/limit", { bytes_per_sec: 1024 * 1024, peer: await bravo.id() });

  await alpha.share("notes");
  await alpha.share("photos", [await bravo.id()]);
  await alpha.share("projects");
  await bravo.share("notes");
  await bravo.share("photos");
  await charlie.share("notes");
  await charlie.share("projects");
  await waitFor("notes and photos reach bravo", () => fs.existsSync(path.join(bravo.root, "notes/recipes/bread.md")) && fs.existsSync(path.join(bravo.root, "photos/2026-11-harbour/IMG_0413.raw")), 60000);
  await waitFor("notes reach charlie through bravo", () => fs.existsSync(path.join(charlie.root, "notes/plan.md")), 60000);
  check("folders sync between three devices", true);

  // A conflict: bravo edits plan.md while it is off; alpha edits it too.
  await bravo.stop();
  alpha.write("notes/plan.md", "# Plan\n\n- Pack the boxes\n- Book the van for Saturday\n- Label the kitchen boxes\n");
  await sleep(2500);
  bravo.write("notes/plan.md", "# Plan\n\n- Pack the boxes\n- Ask Sam about the van\n");
  await bravo.start();
  await waitFor("alpha lists the conflict", async () => (await alpha.api("/api/conflicts")).length > 0, 60000);
  check("a conflict appears on alpha", true);

  // A transfer held to the upload limit: alpha sends a large photo to bravo at 1 MiB/s.
  alpha.write("photos/2026-11-harbour/panorama.tif", pseudoRandom(64 * 1024 * 1024, 3));
  await waitFor("bravo starts receiving the panorama", async () => (await bravo.api("/api/state")).transfers.length > 0, 30000);
  const transferStart = Date.now();

  // ---- the page ----
  browser = await chromium.launch({ executablePath: chromePath, headless: true });
  const ctx = await browser.newContext({ viewport: { width: 1440, height: 900 }, deviceScaleFactor: 1 });
  const page = await ctx.newPage();
  page.on("console", (m) => {
    if (m.type() !== "error") return;
    if (expectRefusals && /status of 400/.test(m.text())) return;
    errors.push(m.text());
  });
  page.on("pageerror", (e) => errors.push(String(e)));

  // Without the token the page says what to do.
  await page.goto("http://127.0.0.1:47220/");
  await page.waitForSelector("#notice:not([hidden])");
  check("without its token the page explains how to open it", (await page.textContent("#notice")).includes("ronin-mesh ui-url"));

  await page.goto("http://127.0.0.1:47220/#token=" + alpha.token);
  await page.waitForFunction(() => document.getElementById("me-name").textContent === "alpha");
  check("the token leaves the address bar", !(await page.evaluate(() => location.href)).includes("token"));
  await page.waitForSelector("#map circle");
  await page.waitForSelector("#conflict-list .conflict");

  const shot = async (name, selector, settleMs = 600) => {
    if (selector) await page.evaluate((sel) => document.querySelector(sel).scrollIntoView({ block: "start" }), selector);
    await sleep(settleMs);
    if (shots) await page.screenshot({ path: path.join(shots, name) });
  };


  // Pair charlie through the dialog.
  await page.click("#invite-btn");
  await page.waitForSelector("#pair-body .big-code");
  const code = (await page.textContent("#pair-body .big-code")).trim();
  check("the invitation shows an eight-digit code", /^\d{4}-\d{4}$/.test(code), code);
  charlie.cli("pair", "join", code, "--addr", alpha.sync, "--no-wait");
  await page.waitForSelector("#pair-body .sas", { timeout: 20000 });
  const digits = (await page.textContent("#pair-body .sas")).trim();
  const charlieView = JSON.parse(charlie.cli("pair", "show", "--json"));
  const theirs = charlieView.sessions.find((x) => x.phase === "awaiting-decision");
  check("both devices show the same six digits", theirs && theirs.sas === digits, digits);
  check("the accept button has keyboard focus", await page.evaluate(() => document.activeElement && document.activeElement.textContent.includes("Same digits")));
  await shot("01-pairing-sas.png", null, 400);
  await page.click("text=Same digits: pair");
  const confirmOut = charlie.cli("pair", "confirm", digits);
  check("charlie confirms with the digits typed from alpha's screen", confirmOut.includes("Paired with alpha"));
  await page.waitForSelector("text=Paired with charlie.", { timeout: 20000 });
  await page.click("#pair-body button");
  await waitFor("projects reach charlie", () => fs.existsSync(path.join(charlie.root, "projects/atlas/survey.csv")), 60000);
  check("a folder shared after pairing through the page syncs", true);

  // Network with the transfer moving along the photos line (upload markers towards bravo).
  await page.waitForFunction(() => document.querySelectorAll("#map animateMotion").length > 0, null, { timeout: 15000 });
  check("transfer markers move along the line", true);
  await shot("02-network-syncing.png", "#network", 1500);

  // Conflicts.
  await shot("03-conflict.png", "#conflicts", 600);
  // History.
  await shot("04-history.png", "#history", 600);

  // Bandwidth under the limit: wait until the chart holds about 30 seconds of the transfer.
  const waitMore = 32000 - (Date.now() - transferStart);
  if (waitMore > 0) await sleep(waitMore);
  const st = await alpha.api("/api/state");
  const b = st.peers.find((p) => p.name === "bravo");
  fs.writeFileSync(path.join(scratch, "bravo-samples.json"), JSON.stringify(b.samples));
  const busy = b.samples.filter((x) => x[1] > 64 * 1024).map((x) => x[1]);
  const mean = busy.reduce((p, q) => p + q, 0) / Math.max(1, busy.length);
  check("upload to bravo stays near its 1 MiB/s limit", mean < 1.1 * 1048576 && mean > 0.7 * 1048576, (mean / 1048576).toFixed(3) + " MiB/s mean over " + busy.length + " samples");
  await shot("05-bandwidth-limit.png", "#bandwidth", 1200);

  // Bravo's view of the same transfer.
  const bp = await ctx.newPage();
  bp.on("console", (m) => { if (m.type() === "error") errors.push("bravo page: " + m.text()); });
  await bp.goto("http://127.0.0.1:47221/#token=" + bravo.token);
  await bp.waitForSelector("#transfer-list .progress");
  await bp.evaluate(() => document.getElementById("folders").scrollIntoView({ block: "start" }));
  await sleep(1200);
  if (shots) await bp.screenshot({ path: path.join(shots, "06-folder-receiving.png") });
  check("bravo's page shows the transfer in progress", (await bp.textContent("#transfer-list")).includes("panorama.tif"));
  await bp.close();

  // Keyboard: Tab from the top reaches the controls in order, each with a visible focus outline.
  await page.reload();
  await page.waitForFunction(() => document.getElementById("me-name").textContent === "alpha");
  const visited = [];
  let invisible = 0;
  for (let k = 0; k < 40; k++) {
    await page.keyboard.press("Tab");
    const info = await page.evaluate(() => {
      const el = document.activeElement;
      if (!el || el === document.body) return null;
      const cs = getComputedStyle(el);
      return { tag: el.tagName, text: (el.textContent || el.getAttribute("aria-label") || el.id || "").trim().slice(0, 30), outline: cs.outlineStyle !== "none" && parseFloat(cs.outlineWidth) >= 2 };
    });
    if (!info) continue;
    visited.push(info.tag + ":" + info.text);
    if (!info.outline) invisible++;
  }
  check("Tab reaches the skip link, the sections and the pairing buttons", visited[0] && visited[0].includes("Skip") && visited.some((v) => v.includes("Invite a device")) && visited.some((v) => v.includes("Join a device")), visited.slice(0, 8).join(" | "));
  check("every focused control shows a focus outline of 2 px or more", invisible === 0, invisible + " without");

  // Every control has a name.
  const unnamed = await page.evaluate(() => {
    const bad = [];
    for (const el of document.querySelectorAll("button, input, select, a[href]")) {
      if (el.closest("[hidden]") || el.type === "hidden") continue;
      const label = el.id && document.querySelector('label[for="' + el.id + '"]');
      const wrapped = el.closest("label");
      const name = (el.getAttribute("aria-label") || (label && label.textContent) || (wrapped && wrapped.textContent) || el.textContent || "").trim();
      if (!name) bad.push(el.outerHTML.slice(0, 80));
    }
    return bad;
  });
  check("every button, link and field has an accessible name", unnamed.length === 0, unnamed.join(" ; "));

  // Contrast of the text colours actually used.
  const samples = await page.evaluate(() => {
    const out = [];
    for (const sel of [".sub", ".hint", ".dev-meta", ".folder-path", ".t-time", ".t-detail", ".conflict-folder", ".signal", "nav a", ".me .mono", ".axis", "button.primary"]) {
      const el = document.querySelector(sel);
      if (!el) continue;
      const cs = getComputedStyle(el);
      const color = el instanceof SVGElement ? cs.fill : cs.color;
      let bg = "rgb(255, 255, 255)";
      for (let n = el; n && n.nodeType === 1; n = n.parentElement) {
        const b = getComputedStyle(n).backgroundColor;
        if (b && !b.startsWith("rgba(0, 0, 0, 0)") && b !== "transparent") { bg = b; break; }
      }
      out.push({ sel, color, bg });
    }
    return out;
  });
  let worst = 99;
  let worstSel = "";
  for (const smp of samples) {
    const c = contrast(rgb(smp.color), rgb(smp.bg));
    if (c < worst) { worst = c; worstSel = smp.sel; }
  }
  check("text contrast is at least 4.5:1", worst >= 4.5, "lowest " + worst.toFixed(2) + ":1 at " + worstSel + " over " + samples.length + " samples");

  // Resolve the conflict through the page: keep both.
  await page.evaluate(() => document.getElementById("conflicts").scrollIntoView({ block: "start" }));
  await page.click("#conflict-list .conflict button:has-text('Keep both files')");
  await page.waitForFunction(() => !document.querySelector("#conflict-list .conflict:not(.resolved)"), null, { timeout: 15000 });
  const after = await alpha.api("/api/conflicts");
  check("resolving through the page closes the conflict", after.length === 0);

  // Set a limit through the form, with a bad value first.
  await page.evaluate(() => document.getElementById("bandwidth").scrollIntoView({ block: "start" }));
  await page.selectOption("#lim-peer", { label: "bravo" });
  expectRefusals = true;
  await page.fill("#lim-rate", "fast please");
  await page.click("#limit-form button[type=submit]");
  check("a bad rate is explained, not sent", (await page.textContent("#lim-msg")).includes("512KiB"));
  await page.fill("#lim-rate", "4MiB");
  await page.click("#limit-form button[type=submit]");
  await waitFor("the new limit applies", async () => {
    const s2 = await alpha.api("/api/state");
    return s2.peers.find((p) => p.name === "bravo").effective_limit_bps === 4 * 1024 * 1024;
  }, 10000);
  check("the limit form changes the upload limit", true);

  // Share a folder through the form, with an invalid id first.
  fs.mkdirSync(path.join(alpha.root, "music"), { recursive: true });
  await page.evaluate(() => document.getElementById("folders").scrollIntoView({ block: "start" }));
  await page.fill("#af-path", path.join(alpha.root, "music"));
  await page.fill("#af-id", "My Music!");
  await page.click("#add-folder button[type=submit]");
  await waitFor("an error message", async () => (await page.textContent("#af-msg")).length > 0, 5000);
  check("an invalid folder id is refused with a reason", (await page.textContent("#af-msg")).includes("folder id"));
  await page.fill("#af-id", "music");
  await page.click("#add-folder button[type=submit]");
  await waitFor("music is listed", async () => (await page.textContent("#folder-list")).includes("music"), 10000);
  expectRefusals = false;
  check("the share form adds a folder", true);

  check("no errors in the page console", errors.length === 0, errors.slice(0, 3).join(" | "));
}

let failed = false;
try {
  await main();
} catch (e) {
  failed = true;
  console.error("FAIL  " + (e && e.stack || e));
  if (errors.length) console.error("page errors:\n  " + errors.join("\n  "));
} finally {
  if (browser) await browser.close();
  for (const d of devices) await d.stop();
}
const bad = results.filter((r) => !r.ok).length;
console.log("\nui_e2e: " + (results.length - bad) + " passed, " + bad + " failed" + (failed ? ", aborted" : ""));
process.exit(bad || failed ? 1 : 0);
