// Magpie's agent-plugin API: https://github.com/yetone/magpie/blob/main/docs/reference.md#agent-plugins
// This module runs in Magpie's JavaScript sandbox: no Node APIs, imports or side effects.
export const agent = {
  id: "codeness",
  name: "CodeNess",
  bin: "codeness",
  config: "~/.codeness/magpie.json",
  format: "json",
  model: "model",
  ua: ["codeness"],
  effort: true,
  description: "CodeNess native Rust coding assistant, launched with isolated Magpie model settings.",
  descriptions: {
    zh: "Rust 原生 CodeNess 编程助手，通过独立配置使用 Magpie 的模型。",
  },
  notice: "Start a new session with magpie codeness run. An already-running CodeNess session keeps its model; the executable started directly does not load magpie.json.",
  launch: {
    env: { CODENESS_API_KEY: "{key}" },
    model: "--model",
    args: { "--settings": "{config}" },
  },
};

export function connect({ gateway, model } = {}) {
  if (!gateway || typeof gateway !== "object" || Array.isArray(gateway)) {
    throw new Error("Magpie did not supply a gateway.");
  }
  if (
    typeof gateway.url !== "string" ||
    !/^https?:\/\/[^\s/?#@]+(?::\d+)?(?:\/[^\s?#@]*)?$/.test(gateway.url) ||
    /[\u0000-\u001f\u007f]/.test(gateway.url)
  ) {
    throw new Error("Magpie must supply an HTTP(S) gateway address without embedded credentials, query or fragment.");
  }
  if (
    typeof gateway.key !== "string" ||
    !gateway.key.trim() ||
    gateway.key.length > 16384 ||
    /[\u0000-\u001f\u007f]/.test(gateway.key)
  ) {
    throw new Error("Magpie did not supply a valid gateway key.");
  }
  if (
    !model ||
    typeof model.id !== "string" ||
    !model.id ||
    model.id.length > 2048 ||
    /[\s\u0000-\u001f\u007f]/.test(model.id)
  ) {
    throw new Error("Select a Magpie model or routing group for CodeNess first.");
  }
  const address = gateway.url.replace(/\/+$/, "");
  return {
    api_format: "anthropic",
    provider: "anthropic",
    base_url: address,
    model: model.id,
    env: {
      CODENESS_API_KEY: gateway.key,
      CODENESS_PROVIDER: "anthropic",
      CODENESS_API_FORMAT: "anthropic",
      CODENESS_BASE_URL: address,
      CODENESS_MODEL: model.id,
      ANTHROPIC_MODEL: model.id,
      ANTHROPIC_BASE_URL: address,
      CLAUDE_CODE_MAX_OUTPUT_TOKENS: "128000",
      CLAUDE_CODE_USE_BEDROCK: "0",
      CLAUDE_CODE_USE_VERTEX: "0",
      CLAUDE_CODE_USE_FOUNDRY: "0",
      CLAUDE_CODE_COMPATIBLE_API_PROVIDER: "",
      CLAUDE_CODE_OAUTH_TOKEN: "",
      ANTHROPIC_AUTH_TOKEN: "",
      ANTHROPIC_CUSTOM_HEADERS: "",
    },
  };
}
