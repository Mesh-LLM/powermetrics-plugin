// The console's "My node" page: what this node served, the energy it used
// and what that electricity cost, over the last day, week and month and since
// the totals began, from the running totals this plugin publishes under
// `plugins.powermetrics-plugin` in `/api/status`. With pay-lightning's
// `earnings` command it adds what the node earned and the net; without it,
// those stay out of the page.
//
// The kWh price and the bitcoin price can be set here. They are kept in this
// browser only and change the page, not the plugin's own figures.

const PLUGIN = "powermetrics-plugin";
const POLL_MS = 5000;
// Earnings change at most once per paid request: read every 30 seconds.
const EARNINGS_MS = 30000;
const CONTROL_URL = "/api/plugins/pay-lightning/tools/control";
const STORAGE_KEY = "powermetrics-plugin.node.tariff";
// The page is served by a running node, so a lasting silence has another cause.
const NOTHING_YET =
  `${PLUGIN} has published nothing yet. If this lasts, its [[plugin]] entry may lack ` +
  "allow_inference_observation = true (set it, then restart the node), or it found no GPU power sensor here.";
// The plugin's own prices, as it publishes them.
const PLUGIN_PRICES = ["electricity_price_per_kwh", "currency", "btc_price"];
const SVG_NS = "http://www.w3.org/2000/svg";
const MSAT_PER_BTC = 1e11;
// Long-tailed ease-out: the motion lands softly, never in steps.
const EASE = "cubic-bezier(0.16, 1, 0.3, 1)";
const MOTION_MS = 700;

// Each with its length in hours, where it has one.
export const WINDOWS = [
  ["last_24h", "24 hours", 24],
  ["last_7d", "7 days", 7 * 24],
  ["last_30d", "30 days", 30 * 24],
  ["all_time", "All time", null],
];

const moduleRegistration = {
  async registerMeshPluginUi() {
    return { pages: { node: mountNodePage } };
  },
};
export const registerMeshPluginUi = moduleRegistration.registerMeshPluginUi;

// ---- Figures (no DOM: tested under scripts/) -------------------------------

function finite(value) {
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

// The answer to pay-lightning's `earnings` command, one entry per window:
// `{ "last_24h": { "msat": n, "requests": n }, ... }`. The command is
// proposed in ln-payments-plugin#52, so the amount is also read under
// `earned_msat` or `amount_msat`, and the count under `request_count`. The
// host may hand it back as is or as an MCP tool result. Anything else, an
// error included, means no earnings.
export function readEarnings(body) {
  let value = body?.structuredContent ?? body;
  if (Array.isArray(body?.content) && !body.structuredContent) {
    if (body.isError) return null;
    const text = body.content.find((part) => typeof part?.text === "string")?.text;
    try {
      value = text ? JSON.parse(text) : null;
    } catch {
      return null;
    }
  }
  if (!value || typeof value !== "object" || Array.isArray(value) || value.error) return null;
  const earnings = {};
  for (const [key] of WINDOWS) {
    const entry = value[key];
    if (!entry || typeof entry !== "object") continue;
    const msat = finite(entry.msat) ?? finite(entry.earned_msat) ?? finite(entry.amount_msat);
    if (msat === null || msat < 0) continue;
    const requests = finite(entry.requests) ?? finite(entry.request_count);
    earnings[key] = { msat, requests: requests !== null && requests >= 0 ? requests : null };
  }
  return Object.keys(earnings).length > 0 ? earnings : null;
}

// The tariff the page uses: what was set here, else the plugin's own flags.
// A price set here never needs the plugin to restart. Electricity can be free,
// but a bitcoin at 0 would show everything earned as worth nothing.
export function effectiveTariff(data, saved) {
  const pick = (own, plugin, valid) => {
    const value = finite(own);
    if (value !== null && valid(value)) return { value, local: true };
    const fallback = finite(plugin);
    return { value: fallback !== null && valid(fallback) ? fallback : null, local: false };
  };
  const kwh = pick(saved?.pricePerKwh, data?.electricity_price_per_kwh, (price) => price >= 0);
  const btc = pick(saved?.btcPrice, data?.btc_price, (price) => price > 0);
  const own = typeof saved?.currency === "string" ? saved.currency.trim().toUpperCase() : "";
  return {
    pricePerKwh: kwh.value,
    btcPrice: btc.value,
    currency: own || (typeof data?.currency === "string" ? data.currency : ""),
    local: kwh.local || btc.local || own !== "",
  };
}

// What this browser keeps once the owner changed the field `name` to `text`.
// The other fields may only be showing the plugin's prices: kept too, those
// would stay on the page after the plugin's own ones change.
export function typed(saved, name, text) {
  const value = text.trim();
  const kept = name === "currency" ? value.toUpperCase() : Number(value);
  return { ...saved, [name]: value === "" ? undefined : kept };
}

// Whether the totals and the earnings of a window are about the same time.
// Totals that began inside it miss part of its electricity, and nothing says
// when the earnings of all time began.
function covered(totals, key, nowMs) {
  const hours = WINDOWS.find(([name]) => name === key)?.[2] ?? null;
  const since = finite(totals.since_unix);
  return hours !== null && since !== null && since * 1000 <= nowMs - hours * 3600 * 1000;
}

// Below this, what other programs drew is not worth a line on the page.
const OTHERS_SHOWN_WH = 1;

// One window as the page shows it. Electricity covers every measured hour of
// the node, serving and idle, as the plugin's own `cost` does; what games and
// other programs drew on the same GPU is `otherWh`, never priced. The net needs the
// earnings, a bitcoin price to put them in the electricity's currency, and
// totals as old as the window.
export function ledger(totals, earnings, tariff, key, nowMs = Date.now()) {
  const window = totals?.[key];
  if (!window) return null;
  const energyWh = Math.max(0, finite(window.energy_wh) ?? 0);
  const servingWh = Math.max(0, finite(window.serving_wh) ?? 0);
  const aboveIdle = finite(window.serving_above_idle_wh);
  const cost = tariff?.pricePerKwh != null ? (energyWh / 1000) * tariff.pricePerKwh : null;
  const earned = earnings?.[key] ?? null;
  const earnedValue =
    earned && tariff?.btcPrice != null ? (earned.msat / MSAT_PER_BTC) * tariff.btcPrice : null;
  return {
    tokens: Math.max(0, finite(window.output_tokens) ?? 0),
    energyWh,
    servingWh,
    // Of all the energy, what serving added on top of the idle draw; null
    // until the plugin has measured enough idle time to know that draw.
    aboveIdleWh: aboveIdle !== null ? Math.min(Math.max(0, aboveIdle), energyWh) : null,
    otherWh: Math.max(0, finite(window.other_programs_wh) ?? 0),
    cost,
    earnedMsat: earned ? earned.msat : null,
    requests: earned ? earned.requests : null,
    earned: earnedValue,
    priced: earnedValue !== null && cost !== null,
    net: earnedValue !== null && cost !== null && covered(totals, key, nowMs) ? earnedValue - cost : null,
  };
}

// Where a value sits on a bar of `top`, kept within 0..1.
export function share(value, top) {
  if (!(top > 0) || !(value > 0)) return 0;
  return Math.min(1, value / top);
}

export function easeOutExpo(t) {
  if (t >= 1) return 1;
  if (t <= 0) return 0;
  return 1 - 2 ** (-10 * t);
}

// ---- Formatting -------------------------------------------------------------

function significant(value, digits = 3) {
  if (value === 0) return "0";
  return Number(value.toPrecision(digits)).toLocaleString(undefined, { maximumFractionDigits: 6 });
}

// `digits` significant digits: 3 for amounts, more for a price the owner
// typed, so 0.2016 per kWh does not show as 0.202.
export function money(value, currency, digits = 3) {
  if (currency && /^[A-Z]{3}$/.test(currency)) {
    try {
      return new Intl.NumberFormat(undefined, {
        style: "currency",
        currency,
        maximumSignificantDigits: digits,
      }).format(value);
    } catch {
      // An ISO-shaped code the browser does not know: plain number below.
    }
  }
  return `${significant(value, digits)}${currency ? ` ${currency}` : ""}`;
}

// When the plugin's last power reading is older than this, the sensor went
// quiet: the snapshot may still be fresh, but the totals stopped growing.
export const QUIET_AFTER_MS = 15000;

export function sensorQuiet(data, nowMs) {
  const last = finite(data?.last_reading_unix_ns);
  return last !== null && nowMs - last / 1e6 > QUIET_AFTER_MS;
}

export function energy(wh) {
  if (wh >= 1000) return `${significant(wh / 1000)} kWh`;
  return `${significant(wh)} Wh`;
}

function sats(msat) {
  const value = msat / 1000;
  if (value >= 1e6) return `${significant(value / 1e6)}M sat`;
  if (value >= 1e3) return `${significant(value / 1e3)}k sat`;
  return `${significant(value)} sat`;
}

function tokenCount(value) {
  if (value >= 1e9) return `${significant(value / 1e9)}B`;
  if (value >= 1e6) return `${significant(value / 1e6)}M`;
  if (value >= 1e4) return `${significant(value / 1e3)}k`;
  return Math.round(value).toLocaleString();
}

// ---- Page -------------------------------------------------------------------

function el(tag, style, text) {
  const node = document.createElement(tag);
  Object.assign(node.style, style);
  if (text !== undefined) node.textContent = text;
  return node;
}

function svgEl(tag, attributes) {
  const node = document.createElementNS(SVG_NS, tag);
  for (const [name, value] of Object.entries(attributes)) node.setAttribute(name, String(value));
  return node;
}

function loadSaved() {
  try {
    const saved = JSON.parse(globalThis.localStorage?.getItem(STORAGE_KEY) ?? "null");
    return saved && typeof saved === "object" ? saved : {};
  } catch {
    return {};
  }
}

function store(saved) {
  try {
    globalThis.localStorage?.setItem(STORAGE_KEY, JSON.stringify(saved));
  } catch {
    // A browser that keeps nothing: the setting lasts until the page closes.
  }
}

const reducedMotion = () => globalThis.matchMedia?.("(prefers-reduced-motion: reduce)").matches === true;

function mountNodePage({ element, host }) {
  const { tokens } = host.appearance;
  const muted = { color: tokens.foreground, opacity: "0.7" };
  Object.assign(element.style, { display: "grid", gap: "28px", maxWidth: "860px", padding: "4px" });

  const status = el("p", { ...muted, fontSize: "0.8125rem", margin: "0" }, "Waiting for the first reading…");
  status.setAttribute("role", "status");

  // The window, chosen like a tab: text with a line under the one shown.
  const tabs = el("div", { borderBottom: `1px solid ${tokens.border}`, display: "flex", gap: "24px", position: "relative" });
  tabs.setAttribute("role", "tablist");
  tabs.setAttribute("aria-label", "Period");
  const marker = el("span", {
    background: tokens.accent,
    bottom: "-1px",
    height: "2px",
    left: "0",
    position: "absolute",
    transformOrigin: "0 0",
    transition: reducedMotion() ? "none" : `transform ${MOTION_MS}ms ${EASE}, width ${MOTION_MS}ms ${EASE}`,
    width: "0",
  });
  const tabButtons = {};
  for (const [key, label] of WINDOWS) {
    const button = el("button", {
      background: "none",
      border: "0",
      color: tokens.foreground,
      cursor: "pointer",
      font: "inherit",
      fontSize: "0.875rem",
      padding: "0 0 10px",
    }, label);
    button.type = "button";
    button.setAttribute("role", "tab");
    button.addEventListener("click", () => choose(key));
    tabButtons[key] = button;
    tabs.append(button);
  }
  tabs.append(marker);

  // The figures of the chosen window, as one line of large numbers.
  const figures = el("dl", {
    columnGap: "32px",
    display: "grid",
    gridTemplateColumns: "repeat(auto-fit, minmax(140px, 1fr))",
    margin: "0",
    rowGap: "20px",
  });
  const figure = {};
  function addFigure(key, label) {
    const wrap = el("div", { display: "grid", gap: "4px" });
    const value = el("dd", {
      color: tokens.foreground,
      fontSize: "1.75rem",
      fontVariantNumeric: "tabular-nums",
      fontWeight: "650",
      letterSpacing: "-0.01em",
      margin: "0",
    }, "–");
    const detail = el("span", { ...muted, fontSize: "0.75rem" }, "");
    wrap.append(el("dt", { ...muted, fontSize: "0.8125rem" }, label), value, detail);
    figure[key] = { wrap, value, detail, shown: null, unit: null };
    figures.append(wrap);
  }
  addFigure("tokens", "Tokens served");
  addFigure("energy", "Energy");
  addFigure("cost", "Electricity");
  addFigure("earned", "Earned");
  addFigure("net", "Net");

  // Bars on one scale: what the energy went to, and earned against spent.
  // Labels stay in HTML so the stretched SVG never distorts text.
  const transition = reducedMotion() ? "none" : `transform ${MOTION_MS}ms ${EASE}`;
  function track(height) {
    const svg = svgEl("svg", { viewBox: `0 0 600 ${height}`, preserveAspectRatio: "none", "aria-hidden": "true" });
    Object.assign(svg.style, { display: "block", height: `${height}px`, width: "100%" });
    return svg;
  }
  function bar(svg, y, color, opacity = 1) {
    const rect = svgEl("rect", { x: 0, y, width: 600, height: 14, rx: 2, fill: color, opacity });
    Object.assign(rect.style, { transform: "scaleX(0)", transformBox: "fill-box", transformOrigin: "0 0", transition });
    svg.append(rect);
    return rect;
  }
  const caption = () => el("p", { ...muted, fontSize: "0.75rem", margin: "0" }, "");
  const energyTrack = track(14);
  energyTrack.append(svgEl("rect", { x: 0, y: 0, width: 600, height: 14, rx: 2, fill: tokens.border, opacity: 0.5 }));
  const idleBar = bar(energyTrack, 0, tokens.foreground, 0.28);
  const servingBar = bar(energyTrack, 0, tokens.accent);
  const energyLabel = caption();
  const otherLabel = caption();
  const balanceTrack = track(34);
  const earnedBar = bar(balanceTrack, 0, tokens.good);
  const spentBar = bar(balanceTrack, 20, tokens.bad, 0.85);
  const balanceLabel = caption();

  const chartPanel = el("section", { display: "grid", gap: "8px" });
  chartPanel.setAttribute("role", "img");
  chartPanel.append(energyLabel, energyTrack, otherLabel, balanceLabel, balanceTrack);

  // Prices, kept in this browser.
  const settings = el("form", { alignItems: "end", display: "flex", flexWrap: "wrap", gap: "16px", margin: "0" });
  settings.addEventListener("submit", (event) => event.preventDefault());
  function field(name, text, attributes) {
    const wrap = el("label", { ...muted, display: "grid", fontSize: "0.75rem", gap: "4px" }, text);
    const input = el("input", {
      background: tokens.panelStrong,
      border: `1px solid ${tokens.border}`,
      borderRadius: tokens.radiusSmall ?? "6px",
      color: tokens.foreground,
      font: "inherit",
      fontSize: "0.875rem",
      padding: "6px 8px",
      width: attributes.width,
    });
    input.name = name;
    for (const [key, value] of Object.entries(attributes)) if (key !== "width") input.setAttribute(key, value);
    input.addEventListener("change", () => save(input));
    wrap.append(input);
    settings.append(wrap);
    return input;
  }
  const kwhInput = field("pricePerKwh", "Price per kWh", { type: "number", min: "0", step: "0.001", inputmode: "decimal", width: "9em" });
  const currencyInput = field("currency", "Currency", { maxlength: "3", autocomplete: "off", width: "4.5em" });
  const btcInput = field("btcPrice", "Bitcoin price", { type: "number", min: "0", step: "1", inputmode: "decimal", width: "9em" });
  const reset = el("button", {
    background: "none",
    border: "0",
    color: tokens.accent,
    cursor: "pointer",
    font: "inherit",
    fontSize: "0.8125rem",
    padding: "6px 0",
  }, "Use the plugin's prices");
  reset.type = "button";
  reset.addEventListener("click", () => {
    saved = {};
    store(saved);
    fillInputs();
    paint();
  });
  settings.append(reset);
  const note = el("p", { ...muted, fontSize: "0.75rem", lineHeight: "1.5", margin: "0" }, "");

  element.append(status, tabs, figures, chartPanel, settings, note);

  let saved = loadSaved();
  let chosen = WINDOWS.some(([key]) => key === saved.window) ? saved.window : "last_24h";
  let data = null;
  let earnings = null;
  let nextEarnings = 0;

  function fillInputs() {
    const tariff = effectiveTariff(data, saved);
    kwhInput.value = tariff.pricePerKwh ?? "";
    currencyInput.value = tariff.currency;
    btcInput.value = tariff.btcPrice ?? "";
    reset.style.visibility = tariff.local ? "visible" : "hidden";
  }

  function save(input) {
    saved = typed(saved, input.name, input.value);
    store(saved);
    fillInputs();
    paint();
  }

  function choose(key) {
    chosen = key;
    saved = { ...saved, window: key };
    store(saved);
    paint();
  }

  function placeMarker() {
    const button = tabButtons[chosen];
    for (const [key, node] of Object.entries(tabButtons)) {
      const on = key === chosen;
      node.setAttribute("aria-selected", String(on));
      node.style.fontWeight = on ? "600" : "400";
      node.style.opacity = on ? "1" : "0.7";
    }
    marker.style.width = `${button.offsetWidth}px`;
    marker.style.transform = `translateX(${button.offsetLeft}px)`;
  }

  // Numbers glide from the last value shown to the new one, within one unit:
  // from millisatoshis to euros they would pass through absurd amounts.
  function tween(entry, to, format, unit = null) {
    const from = entry.unit === unit ? entry.shown : null;
    entry.shown = to;
    entry.unit = unit;
    if (to === null) {
      entry.value.textContent = "–";
      return;
    }
    if (from === null || reducedMotion() || from === to) {
      entry.value.textContent = format(to);
      return;
    }
    const start = performance.now();
    const frame = (now) => {
      if (entry.shown !== to) return;
      const t = easeOutExpo((now - start) / MOTION_MS);
      entry.value.textContent = format(from + (to - from) * t);
      if (t < 1) requestAnimationFrame(frame);
    };
    requestAnimationFrame(frame);
  }

  function scale(rect, fraction) {
    rect.style.transform = `scaleX(${fraction})`;
  }

  function paint() {
    placeMarker();
    const totals = data?.totals;
    if (!totals) {
      status.textContent = data ? `${PLUGIN} publishes no totals yet: update the plugin.` : status.textContent;
      return;
    }
    const tariff = effectiveTariff(data, saved);
    const row = ledger(totals, earnings, tariff, chosen);
    if (!row) return;
    const currency = tariff.currency;

    tween(figure.tokens, row.tokens, tokenCount);
    figure.tokens.detail.textContent = row.requests != null ? `${row.requests.toLocaleString()} paid requests` : "Output tokens";
    tween(figure.energy, row.energyWh, energy);
    figure.energy.detail.textContent = row.aboveIdleWh != null ? `${energy(row.aboveIdleWh)} above idle` : "Idle draw still measuring";
    tween(figure.cost, row.cost, (value) => money(value, currency));
    figure.cost.detail.textContent = row.cost != null ? `At ${money(tariff.pricePerKwh, currency, 6)} per kWh` : "Set a price per kWh below";

    const earningsKnown = earnings !== null;
    figure.earned.wrap.style.display = earningsKnown ? "" : "none";
    figure.net.wrap.style.display = earningsKnown ? "" : "none";
    if (earningsKnown) {
      if (row.earned != null) tween(figure.earned, row.earned, (value) => money(value, currency), "money");
      else tween(figure.earned, row.earnedMsat, sats, "msat");
      figure.earned.detail.textContent =
        row.earnedMsat == null ? "Nothing sold" : row.earned != null ? sats(row.earnedMsat) : "Set a bitcoin price to compare";
      tween(figure.net, row.net, (value) => money(value, currency));
      figure.net.value.style.color = row.net == null ? tokens.foreground : row.net >= 0 ? tokens.good : tokens.bad;
      figure.net.detail.textContent =
        row.net != null ? "Earned minus electricity"
        : !row.priced ? "Needs both prices"
        : chosen === "all_time" ? "Earnings may be older than the totals"
        : "Totals are younger than this period";
    }

    // Energy bar: the share above idle in the accent colour, the rest muted.
    scale(idleBar, row.energyWh > 0 ? 1 : 0);
    const serving = row.aboveIdleWh != null ? share(row.aboveIdleWh, row.energyWh) : 0;
    scale(servingBar, serving);
    energyLabel.textContent = row.aboveIdleWh != null
      ? `${energy(row.aboveIdleWh)} went to serving above the idle draw (accent), ${energy(row.energyWh - row.aboveIdleWh)} to idle and baseline`
      : `${energy(row.energyWh)} in all; the split shows once the idle draw is known`;
    const others = row.otherWh >= OTHERS_SHOWN_WH;
    otherLabel.style.display = others ? "" : "none";
    otherLabel.textContent = others
      ? `Not counted here: ${energy(row.otherWh)} that games and other programs drew on the same GPU`
      : "";

    const balance = earningsKnown && row.net != null;
    for (const node of [balanceLabel, balanceTrack]) node.style.display = balance ? "" : "none";
    if (balance) {
      const top = Math.max(row.earned, row.cost);
      scale(earnedBar, share(row.earned, top));
      scale(spentBar, share(row.cost, top));
      balanceLabel.textContent = `Earned ${money(row.earned, currency)} (green) against ${money(row.cost, currency)} of electricity (red)`;
    }
    chartPanel.setAttribute(
      "aria-label",
      balance
        ? `Earned ${money(row.earned, currency)} against ${money(row.cost, currency)} of electricity`
        : [energyLabel.textContent, otherLabel.textContent].filter(Boolean).join(". "),
    );

    const since = new Date(totals.since_unix * 1000).toLocaleDateString();
    note.textContent = [
      `Totals since ${since}, kept across restarts.`,
      "Energy is the GPU sensor only, so the whole machine draws more.",
      "Electricity counts every hour the node had a model loaded, serving and idle.",
      earningsKnown ? "Earnings come from pay-lightning." : "Earnings show here once pay-lightning can report them.",
      tariff.local ? "Prices set on this page stay in this browser." : "",
    ].filter(Boolean).join(" ");
  }

  function render(entry) {
    if (!entry) {
      status.textContent = NOTHING_YET;
      status.style.color = tokens.foreground;
      return;
    }
    const before = data;
    data = entry.data ?? {};
    const quiet = entry.state === "ready" && sensorQuiet(data, Date.now());
    status.textContent = quiet
      ? `No power reading since ${new Date(data.last_reading_unix_ns / 1e6).toLocaleTimeString()}: the totals are paused`
      : entry.state === "ready" ? "Live" : `Plugin ${entry.state}`;
    status.style.color = entry.state === "ready" && !quiet ? tokens.foreground : tokens.warn;
    // Again only when the plugin's own prices changed: a poll must not undo
    // what is being typed.
    if (!before || PLUGIN_PRICES.some((key) => data[key] !== before[key])) fillInputs();
    paint();
  }

  let stopped = false;
  let timer = null;
  let inFlight = null;
  async function poll() {
    inFlight = new AbortController();
    const giveUp = setTimeout(() => inFlight.abort(), POLL_MS);
    try {
      const response = await fetch("/api/status", { headers: { accept: "application/json" }, signal: inFlight.signal });
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      const body = await response.json();
      if (!stopped) render(body?.plugins?.[PLUGIN]);
      if (!stopped && Date.now() >= nextEarnings) {
        nextEarnings = Date.now() + EARNINGS_MS;
        // Earnings are extra: without pay-lightning or its `earnings` command
        // the page keeps showing the energy figures and nothing else changes.
        try {
          const answer = await fetch(CONTROL_URL, {
            method: "POST",
            headers: { accept: "application/json", "content-type": "application/json" },
            body: JSON.stringify({ command: "earnings" }),
            signal: inFlight.signal,
          });
          earnings = answer.ok ? readEarnings(await answer.json()) : null;
          if (!stopped) paint();
        } catch {
          // Tried again in EARNINGS_MS.
        }
      }
    } catch (error) {
      if (!stopped) {
        status.textContent = `Status unavailable: ${error.name === "AbortError" ? "no answer" : error.message}`;
        status.style.color = tokens.bad;
      }
    } finally {
      clearTimeout(giveUp);
      inFlight = null;
      if (!stopped) timer = setTimeout(poll, POLL_MS);
    }
  }
  poll();
  requestAnimationFrame(placeMarker);

  return {
    unmount() {
      stopped = true;
      clearTimeout(timer);
      inFlight?.abort();
      element.replaceChildren();
    },
  };
}
