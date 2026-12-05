# Replaylab

A strategy validation lab for crypto trading rules, built in Rust. Write a
rule-based strategy, backtest it on real Binance candles, and get a verdict on
whether the result is believable: **holds**, **fragile**, **fails**, or
**not enough data**. The same simulator then runs strategies forward as paper
agents with hard risk limits.

It is built to reject strategies, not to find them. Paper trading only, no live
orders.

<!-- Demo link, demo video and screenshots go here. -->

## Architecture

```
Browser (Next.js)
      |  JSON / HTTP
      v
+--------------------+        +--------------------------+
|  Engine (Axum)     | -----> |  Binance market data     |
|                    |        |  (cached on disk)        |
|  one shared        |        +--------------------------+
|  simulator used by |
|  - backtests       |        +--------------------------+
|  - walk-forward    | -----> |  SQLite                  |
|  - paper agents    |        |  runs, agents, decisions |
+--------------------+        |  and equity history      |
                              +--------------------------+
```

Two parts:

- **engine/**: Rust HTTP API and simulator. Backtests, walk-forward validation and
  paper agents all go through the same step function in `backtest.rs`.
- **frontend/**: Next.js app (Test Lab, Agents, Check).

## Features

- **Realistic fills.** A signal is decided on a closed bar and filled at the next
  bar's open. Fees and slippage are always on. Stop loss, take profit and trailing
  stops are supported.
- **Strategy rules.** Conditions over price, SMA, EMA and RSI with comparisons and
  crossovers. Six templates to start from.
- **Verdict.** In-sample vs out-of-sample split, minimum sample size and a
  multi-symbol check. It says "not enough data" instead of guessing.
- **Walk-forward validation.** Rolling or anchored windows. The optimizer only sees
  each window's in-sample candles. Reports a stitched out-of-sample equity curve,
  an efficiency ratio and how much the chosen parameters move between windows.
- **Analytics.** Underwater curve, drawdown duration and recovery, monthly returns.
- **Paper agents.** Advance on newly closed candles and resume exactly from a
  snapshot. Risk limits (position size, daily loss, drawdown) halt an agent and
  flatten its position. An admin kill switch halts all agents. Every decision and
  equity point is logged.
- **Check (optional).** An LLM turns a written strategy claim into rules. Its output
  is validated strictly before anything runs. Needs a Gemini key.

## Tech Stack

| Layer | Technology |
|---|---|
| Engine | Rust, Axum |
| Storage | SQLite, on-disk candle cache |
| Market data | Binance public API |
| Frontend | Next.js, React, TypeScript |
| Tests | cargo test, Vitest |
| Optional | Gemini (Check page), Docker |

## Getting Started

Prerequisites: Rust (stable), Node.js 20+, npm.

### 1. Run the engine

```sh
cp .env.example .env
set -a; . ./.env; set +a
cargo run -p engine
```

Listens on `http://127.0.0.1:8080`. Check `http://127.0.0.1:8080/health`.

### 2. Run the frontend

```sh
cd frontend
cp .env.example .env.local
npm ci
npm run dev
```

Open `http://localhost:3000`.

### 3. Run the tests

```sh
cargo test --workspace
cd frontend && npm test
```

## API

| Route | Description |
|---|---|
| `GET /health` | Version, demo mode, cache prewarm status |
| `GET /templates`, `GET /templates/{id}` | Strategy templates |
| `POST /backtest` | Backtest one strategy and get a verdict |
| `POST /walk-forward` | Walk-forward validation |
| `POST /agents` | Create a paper agent |
| `POST /agents/{id}/start`, `/stop`, `/advance` | Control an agent |
| `GET /agents/{id}/decisions` | Decision log (cursor paged) |
| `GET /agents/{id}/equity` | Equity history |
| `POST /kill-switch`, `/kill-switch/clear`, `/agents/{id}/reset` | Admin only |

Admin routes need an `x-admin-token` header and return 503 when `ADMIN_TOKEN` is
not set. Request shapes are in `engine/src/api.rs`. Real example responses are in
`frontend/lib/__fixtures__/`.

```
GET /health
{ "demo_mode": true, "prewarm_done": true, "status": "ok", "version": "0.1.0" }
```

## Environment Variables

The main settings. See `.env.example` for the rest.

| Variable | Default | Description |
|---|---|---|
| `HOST` | `127.0.0.1` | Listen address. Use `0.0.0.0` in a container. |
| `PORT` | `8080` | Engine listen port |
| `ALLOWED_ORIGINS` | `http://localhost:3000` | Browser origins allowed to call the engine. No wildcards. |
| `BINANCE_BASE_URL` | `https://api.binance.com` | Use `https://data-api.binance.vision` if the default is blocked |
| `DEMO_MODE` | `false` | Seeds three sample agents and makes agents read-only |
| `ADMIN_TOKEN` | unset | Enables admin routes |
| `PREWARM` | unset | Optional `SYMBOL:interval:years` cache warm-up. On shared hosts use a short range such as `BTCUSDT:1h:1`. |
| `CLIENT_IP_HEADER` | unset | Trusted proxy header used for rate limits. Unset uses the peer address. |
| `NEXT_PUBLIC_API_URL` | `http://127.0.0.1:8080` | Engine URL used by the browser (frontend, build time) |
| `CHECK_API_ENABLED` | `false` | Enables the Check page's Gemini calls (needs `GEMINI_API_KEY`) |

## Deploying

The `Dockerfile` builds the engine. Run one instance only, since it uses a local
SQLite file. Put `DB_PATH` and `CACHE_DIR` on a disk if data should survive
restarts. Deploy `frontend/` to any Node host.

## Limitations

- Binance candles only, crypto only. Candle data means intrabar fills are
  approximations.
- The strategy builder is small: no breakout strategies, no ATR, no arithmetic
  between indicators.
- Verdict thresholds are practical heuristics. There is no correction for
  searching many parameters.
- Paper agents move forward only when asked. There is no scheduler.
- No user accounts.
- A backtest is not a promise of future results.

## Results

<!-- Write this yourself: one template on BTC and ETH, what the verdict said, and why. -->
