import { afterEach, describe, expect, it, vi } from "vitest";

const { generateContent } = vi.hoisted(() => ({
  generateContent: vi.fn(),
}));

vi.mock("@google/genai", () => ({
  GoogleGenAI: class {
    models = { generateContent };
  },
}));

import {
  LlmError,
  generateJson,
  llmLogLine,
  sanitizeLogMessage,
  toLlmError,
} from "./llm";

const SAVED = {
  GEMINI_API_KEY: process.env.GEMINI_API_KEY,
  GEMINI_MODEL: process.env.GEMINI_MODEL,
};

afterEach(() => {
  process.env.GEMINI_API_KEY = SAVED.GEMINI_API_KEY;
  process.env.GEMINI_MODEL = SAVED.GEMINI_MODEL;
  generateContent.mockReset();
});

function clearEnv(): void {
  delete process.env.GEMINI_API_KEY;
  delete process.env.GEMINI_MODEL;
}

describe("Gemini JSON client", () => {
  it("fails without a key", async () => {
    clearEnv();
    try {
      await generateJson("system", "user");
      expect.unreachable("Gemini without a key must fail");
    } catch (e) {
      expect(e).toBeInstanceOf(LlmError);
      expect((e as LlmError).kind).toBe("missing_key");
      expect((e as LlmError).message).toBe("AI is not configured.");
    }
  });

  it("fails without a model and leaks no key details", async () => {
    clearEnv();
    process.env.GEMINI_API_KEY = "secret-key-material";
    try {
      await generateJson("system", "user");
      expect.unreachable("gemini without a model must fail");
    } catch (e) {
      expect(e).toBeInstanceOf(LlmError);
      expect((e as LlmError).message).not.toContain("secret-key-material");
    }
  });

  it("treats an empty model id as not configured", async () => {
    clearEnv();
    process.env.GEMINI_API_KEY = "key";
    process.env.GEMINI_MODEL = "";
    try {
      await generateJson("system", "user");
      expect.unreachable("empty model must fail");
    } catch (e) {
      expect(e).toBeInstanceOf(LlmError);
      expect((e as LlmError).kind).toBe("missing_key");
      expect((e as LlmError).message).toBe("AI is not configured.");
    }
  });

  it("sends the prompt as JSON and trims the model response", async () => {
    process.env.GEMINI_API_KEY = "key";
    process.env.GEMINI_MODEL = "gemini-test-model";
    generateContent.mockResolvedValue({ text: '  {"ok":true}  ' });

    await expect(generateJson("system prompt", "user prompt")).resolves.toBe(
      '{"ok":true}',
    );
    expect(generateContent).toHaveBeenCalledWith({
      model: "gemini-test-model",
      contents: "user prompt",
      config: {
        systemInstruction: "system prompt",
        responseMimeType: "application/json",
        temperature: 0,
        maxOutputTokens: 2000,
      },
    });
  });

  it("maps an empty Gemini response to an unavailable error", async () => {
    process.env.GEMINI_API_KEY = "key";
    process.env.GEMINI_MODEL = "gemini-test-model";
    generateContent.mockResolvedValue({ text: "  " });
    await expect(generateJson("system", "user")).rejects.toMatchObject({
      kind: "unavailable",
      message: "The reader returned nothing.",
    });
  });
});

describe("provider error mapping", () => {
  it("maps a bad model name on 400", () => {
    const e = toLlmError({
      status: 400,
      message: "INVALID_ARGUMENT: model 'bogus' is not valid",
    });
    expect(e.message).toBe(
      "The AI model name is not valid. Check GEMINI_MODEL.",
    );
  });

  it("maps a missing model on 404", () => {
    const e = toLlmError({ status: 404, message: "models/x is not found" });
    expect(e.message).toBe(
      "The AI model was not found. Check GEMINI_MODEL.",
    );
  });

  it("maps a rejected key on 401 and 403", () => {
    for (const status of [401, 403]) {
      const e = toLlmError({ status, message: "API key not valid" });
      expect(e.message).toBe(
        "The AI key was rejected. Check GEMINI_API_KEY.",
      );
    }
  });

  it("maps 429 and quota wording to busy", () => {
    const limited = toLlmError({ status: 429, message: "Too many requests" });
    expect(limited.kind).toBe("rate_limited");
    expect(limited.message).toBe(
      "The free AI service is busy or out of quota; try again later.",
    );
    const quota = toLlmError({ message: "free quota exceeded for the day" });
    expect(quota.kind).toBe("rate_limited");
    expect(quota.message).toBe(
      "The free AI service is busy or out of quota; try again later.",
    );
  });

  it("keeps the status code for anything else", () => {
    expect(toLlmError({ status: 500, message: "boom" }).message).toBe(
      "The AI service failed (code 500).",
    );
    expect(toLlmError({}).message).toBe(
      "The AI service failed (code unknown).",
    );
  });
});

describe("Gemini log line", () => {
  it("logs status and message with keys stripped", () => {
    const line = llmLogLine(
      toLlmError({ status: 401, message: "key AIzaSyD-abc123XYZ789 rejected" }),
    );
    expect(line).toContain("status=401");
    expect(line).not.toContain("AIza");
    expect(line).toContain("[redacted]");
  });

  it("strips api key patterns", () => {
    const line = llmLogLine(
      toLlmError({ status: 500, message: "bad api_key=SECRETVALUE123 here" }),
    );
    expect(line).not.toContain("SECRETVALUE123");
    expect(line).toContain("[redacted]");
  });

  it("truncates long messages to 300 characters", () => {
    expect(sanitizeLogMessage("x".repeat(400)).length).toBe(300);
  });
});
