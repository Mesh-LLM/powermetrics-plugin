// The "My node" page's figures, without a browser: `node --test scripts/`.
import assert from "node:assert/strict";
import test from "node:test";
import {
  easeOutExpo,
  effectiveTariff,
  ledger,
  money,
  QUIET_AFTER_MS,
  readEarnings,
  sensorQuiet,
  share,
  WINDOWS,
} from "../bundle/node.js";

const window = (tokens, energyWh, aboveIdleWh = null) => ({
  output_tokens: tokens,
  serving_wh: energyWh / 2,
  energy_wh: energyWh,
  serving_above_idle_wh: aboveIdleWh,
});
const totals = {
  since_unix: 1_800_000_000,
  last_24h: window(1000, 500, 100),
  last_7d: window(7000, 3500, 700),
  last_30d: window(30000, 15000, 3000),
  all_time: window(90000, 45000, 9000),
};

test("the four windows are the plugin's, in order", () => {
  assert.deepEqual(WINDOWS.map(([key]) => key), ["last_24h", "last_7d", "last_30d", "all_time"]);
});

test("electricity is the window's whole energy at the price per kWh", () => {
  const tariff = effectiveTariff({ electricity_price_per_kwh: 0.2, currency: "EUR" }, {});
  const row = ledger(totals, null, tariff, "last_7d");
  assert.equal(row.tokens, 7000);
  assert.equal(row.energyWh, 3500);
  assert.equal(row.aboveIdleWh, 700);
  assert.ok(Math.abs(row.cost - 0.7) < 1e-12);
  assert.equal(row.earned, null);
  assert.equal(row.net, null);
});

test("what other programs drew is shown apart and never priced", () => {
  const tariff = effectiveTariff({ electricity_price_per_kwh: 0.2 }, {});
  const gaming = { ...totals, last_24h: { ...window(1000, 500, 100), other_programs_wh: 1000 } };
  const row = ledger(gaming, null, tariff, "last_24h");
  assert.equal(row.otherWh, 1000);
  assert.equal(row.energyWh, 500);
  assert.ok(Math.abs(row.cost - 0.1) < 1e-12);
  // Plugins up to 0.3.0 don't send it.
  assert.equal(ledger(totals, null, tariff, "last_24h").otherWh, 0);
});

test("each window reads its own totals", () => {
  const tariff = effectiveTariff({ electricity_price_per_kwh: 0.1 }, {});
  const costs = WINDOWS.map(([key]) => ledger(totals, null, tariff, key).cost);
  assert.deepEqual(costs.map((cost) => Number(cost.toFixed(6))), [0.05, 0.35, 1.5, 4.5]);
});

test("no price leaves the cost unknown, not zero", () => {
  const row = ledger(totals, null, effectiveTariff({}, {}), "last_24h");
  assert.equal(row.cost, null);
});

test("a price set on the page wins over the plugin's and can be reset", () => {
  const data = { electricity_price_per_kwh: 0.2, btc_price: 90000, currency: "EUR" };
  const own = effectiveTariff(data, { pricePerKwh: 0.31, currency: "usd" });
  assert.deepEqual(own, { pricePerKwh: 0.31, btcPrice: 90000, currency: "USD", local: true });
  assert.deepEqual(effectiveTariff(data, {}), { pricePerKwh: 0.2, btcPrice: 90000, currency: "EUR", local: false });
  // A cleared or nonsense field falls back to the plugin's flag.
  assert.equal(effectiveTariff(data, { pricePerKwh: -1 }).pricePerKwh, 0.2);
  assert.equal(effectiveTariff(data, { pricePerKwh: Number.NaN }).pricePerKwh, 0.2);
  assert.equal(effectiveTariff(data, { pricePerKwh: 0 }).pricePerKwh, 0);
});

test("earnings and the net need a bitcoin price", () => {
  const earnings = readEarnings({ last_24h: { msat: 50_000_000, requests: 12 } });
  const withBtc = ledger(totals, earnings, effectiveTariff({ electricity_price_per_kwh: 0.2, btc_price: 100000 }, {}), "last_24h");
  // 50,000 sat at 100,000 per BTC is 50; electricity 0.5 kWh at 0.2 is 0.1.
  assert.ok(Math.abs(withBtc.earned - 50) < 1e-9);
  assert.ok(Math.abs(withBtc.net - 49.9) < 1e-9);
  assert.equal(withBtc.requests, 12);
  const withoutBtc = ledger(totals, earnings, effectiveTariff({ electricity_price_per_kwh: 0.2 }, {}), "last_24h");
  assert.equal(withoutBtc.earnedMsat, 50_000_000);
  assert.equal(withoutBtc.earned, null);
  assert.equal(withoutBtc.net, null);
  // A window the earnings do not cover has nothing earned, not zero.
  assert.equal(ledger(totals, earnings, effectiveTariff({ btc_price: 1 }, {}), "last_7d").earnedMsat, null);
});

test("earnings are read in every shape the host may return, and nothing else", () => {
  const plain = { last_24h: { msat: 1000, requests: 1 }, all_time: { earned_msat: 5000, request_count: 3 } };
  assert.deepEqual(readEarnings(plain), {
    last_24h: { msat: 1000, requests: 1 },
    all_time: { msat: 5000, requests: 3 },
  });
  assert.deepEqual(readEarnings({ structuredContent: plain }), readEarnings(plain));
  assert.deepEqual(readEarnings({ content: [{ type: "text", text: JSON.stringify(plain) }] }), readEarnings(plain));
  assert.equal(readEarnings({ isError: true, content: [{ type: "text", text: "unknown command: earnings" }] }), null);
  assert.equal(readEarnings({ content: [{ type: "text", text: "not json" }] }), null);
  assert.equal(readEarnings({ error: "unknown command" }), null);
  assert.equal(readEarnings({ last_24h: { msat: -5 } }), null);
  assert.equal(readEarnings({ last_24h: { msat: "5" } }), null);
  assert.equal(readEarnings(null), null);
  assert.equal(readEarnings([]), null);
});

test("an above-idle figure larger than the energy is held to it", () => {
  const row = ledger({ last_24h: window(1, 10, 25) }, null, effectiveTariff({}, {}), "last_24h");
  assert.equal(row.aboveIdleWh, 10);
  assert.equal(ledger({}, null, effectiveTariff({}, {}), "last_24h"), null);
});

test("bar shares stay within the bar", () => {
  assert.equal(share(5, 10), 0.5);
  assert.equal(share(20, 10), 1);
  assert.equal(share(-1, 10), 0);
  assert.equal(share(3, 0), 0);
  assert.equal(share(Number.NaN, 10), 0);
});

test("the easing starts at 0, ends at 1 and only rises", () => {
  assert.equal(easeOutExpo(0), 0);
  assert.equal(easeOutExpo(1), 1);
  assert.equal(easeOutExpo(2), 1);
  let previous = 0;
  for (let i = 1; i <= 100; i += 1) {
    const value = easeOutExpo(i / 100);
    assert.ok(value >= previous);
    previous = value;
  }
});

test("a sensor is quiet once its last reading is older than the limit", () => {
  const now = 1_800_000_000_000;
  const at = (ms) => ({ last_reading_unix_ns: ms * 1e6 });
  assert.equal(sensorQuiet(at(now - 1000), now), false);
  assert.equal(sensorQuiet(at(now - QUIET_AFTER_MS - 1), now), true);
  assert.equal(sensorQuiet({}, now), false);
});

test("a typed price keeps its digits, amounts keep three", () => {
  assert.match(money(0.2016, "", 6), /^0[.,]2016$/);
  assert.match(money(0.2016, ""), /^0[.,]202$/);
});
