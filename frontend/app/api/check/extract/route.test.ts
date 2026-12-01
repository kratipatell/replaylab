import { afterEach, describe, expect, it, vi } from "vitest";

const { generateJson } = vi.hoisted(() => ({
  generateJson: vi.fn(),
}));

vi.mock("@/lib/llm", () => ({
  LlmError: class LlmError extends Error {
    readonly httpStatus = 500;
  },
  generateJson,
  llmLogLine: () => "Gemini failure",
}));

import { POST } from "./route";

function request(ip: string): Request {
  return new Request("http://localhost/api/check/extract", {
    method: "POST",
    headers: {
      "content-type": "application/json",
      "x-forwarded-for": ip,
    },
    body: JSON.stringify({
      mode: "video",
      text: "Enter when close crosses above the 20-period SMA; exit on a cross below.",
    }),
  });
}

function foundOutput(parameters: unknown[]): string {
  return JSON.stringify({
    status: "found",
    strategy: {
      asset: "BTCUSDT",
      timeframe: "1h",
      side: "long",
      entry: {
        all: [{ left: { ind: "close" }, op: ">", right: 100 }],
      },
      stop_loss_pct: 2,
    },
    parameters,
    claim: { win_rate_pct: null, quote: null },
    context: {
      asset: { value: "BTCUSDT", source: "assumed", reason: "transcript omitted it" },
      timeframe: { value: "1h", source: "assumed", reason: "transcript omitted it" },
      side: { value: "long", source: "assumed", reason: "transcript omitted it" },
    },
  });
}

afterEach(() => {
  vi.unstubAllEnvs();
  vi.clearAllMocks();
});

describe("Check third-party inference route", () => {
  it("is disabled in demo mode unless explicitly enabled", async () => {
    vi.stubEnv("DEMO_MODE", "true");
    vi.stubEnv("CHECK_API_ENABLED", "false");

    const response = await POST(request("203.0.113.20"));

    expect(response.status).toBe(503);
    expect(await response.json()).toMatchObject({
      status: "error",
      message: expect.stringContaining("Check is disabled"),
    });
    expect(generateJson).not.toHaveBeenCalled();
  });

  it("allows explicit opt-in and enforces the per-IP daily limit", async () => {
    vi.stubEnv("DEMO_MODE", "true");
    vi.stubEnv("CHECK_API_ENABLED", "true");
    vi.stubEnv("CHECK_DAILY_LIMIT", "1");
    generateJson.mockResolvedValue(
      JSON.stringify({
        status: "no_rule_found",
        reason: "No actionable trading rule found.",
      }),
    );

    const first = await POST(request("203.0.113.21"));
    const second = await POST(request("203.0.113.21"));

    expect(first.status).toBe(200);
    expect(second.status).toBe(429);
    expect(generateJson).toHaveBeenCalledTimes(1);
  });

  it("rejects malformed JSON and unknown model-output keys", async () => {
    vi.stubEnv("CHECK_API_ENABLED", "true");
    generateJson
      .mockResolvedValueOnce("not JSON")
      .mockResolvedValueOnce(
        JSON.stringify({
          status: "no_rule_found",
          reason: "No actionable rule.",
          unexpected: true,
        }),
      );

    const malformed = await POST(request("203.0.113.31"));
    const unknownKey = await POST(request("203.0.113.32"));

    expect(malformed.status).toBe(502);
    expect(unknownKey.status).toBe(502);
    expect(generateJson).toHaveBeenCalledTimes(2);
  });

  it("rejects an invented numeric value at a valid strategy path", async () => {
    vi.stubEnv("CHECK_API_ENABLED", "true");
    generateJson.mockResolvedValue(
      foundOutput([
        {
          name: "Entry threshold",
          path: "entry.all.0.right",
          value: 101,
          source: "assumed",
          reason: "reader guessed the value",
        },
        {
          name: "Stop loss",
          path: "stop_loss_pct",
          value: 2,
          source: "assumed",
          reason: "transcript omitted it",
        },
      ]),
    );

    const response = await POST(request("203.0.113.33"));

    expect(response.status).toBe(502);
    expect(await response.json()).toMatchObject({
      status: "error",
      message: expect.stringContaining("unexpected"),
    });
  });

  it("rejects a strategy numeric path missing from parameters", async () => {
    vi.stubEnv("CHECK_API_ENABLED", "true");
    generateJson.mockResolvedValue(
      foundOutput([
        {
          name: "Entry threshold",
          path: "entry.all.0.right",
          value: 100,
          source: "assumed",
          reason: "transcript omitted it",
        },
      ]),
    );

    const response = await POST(request("203.0.113.34"));

    expect(response.status).toBe(502);
    expect(await response.json()).toMatchObject({
      status: "error",
      message: expect.stringContaining("unexpected"),
    });
  });
});
