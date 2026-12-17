import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { agent, connect } from "./codeness.agent.js";

const here = path.dirname(fileURLToPath(import.meta.url));
const input = {
  gateway: { url: "http://127.0.0.1:3425/", v1: "http://127.0.0.1:3425/v1", key: "synthetic-magpie-key" },
  model: { id: "example/model-one", efforts: ["low", "high", "max"] },
};

test("package declares the supported Magpie agent entry point", () => {
  const pkg = JSON.parse(fs.readFileSync(path.join(here, "package.json"), "utf8"));
  assert.equal(pkg.magpie.agent, "./codeness.agent.js");
  assert.equal(agent.id, "codeness");
  assert.equal(agent.bin, "codeness");
  assert.equal(agent.model, "model");
  assert.equal(agent.config, "~/.codeness/magpie.json");
  assert.equal(agent.effort, true);
  assert.equal(agent.launch.args["--settings"], "{config}");
  assert.equal(agent.launch.model, "--model");
  assert.deepEqual(agent.launch.env, { CODENESS_API_KEY: "{key}" });
  assert.equal(agent.base, undefined);
});

test("connect builds a complete separate route without changing its inputs", () => {
  const before = structuredClone(input);
  const route = connect(input);
  assert.deepEqual(input, before);
  assert.equal(route.provider, "anthropic");
  assert.equal(route.api_format, "anthropic");
  assert.equal(route.base_url, "http://127.0.0.1:3425");
  assert.equal(route.env.CLAUDE_CODE_MAX_OUTPUT_TOKENS, "128000");
  assert.equal(route.model, "example/model-one");
  assert.equal(route.env.CODENESS_API_KEY, input.gateway.key);
  assert.equal(route.env.CODENESS_BASE_URL, route.base_url);
  assert.equal(route.env.ANTHROPIC_BASE_URL, route.base_url);
  assert.equal(route.env.ANTHROPIC_MODEL, route.model);
  assert.equal(route.env.CODENESS_MODEL, route.model);
  for (const forbidden of ["providers", "current_provider_id", "max_tokens", "permissions", "hooks", "apiKeyHelper"]) {
    assert.equal(Object.hasOwn(route, forbidden), false);
  }
});

test("new model or group selections do not keep the old model", () => {
  const second = connect({ ...input, model: { id: "group/daily-coding" } });
  assert.equal(second.model, "group/daily-coding");
  assert.equal(second.env.ANTHROPIC_MODEL, "group/daily-coding");
  assert.equal(second.env.CODENESS_MODEL, "group/daily-coding");
  assert.equal(connect(input).model, "example/model-one");
});

test("an HTTPS gateway with a path is preserved rather than guessed", () => {
  const route = connect({ ...input, gateway: { ...input.gateway, url: "https://gateway.example.test/proxy/" } });
  assert.equal(route.base_url, "https://gateway.example.test/proxy");
});

test("inherited cloud selectors and extra bearer/header credentials are masked in this launch", () => {
  const { env } = connect(input);
  for (const name of ["CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX", "CLAUDE_CODE_USE_FOUNDRY"]) {
    assert.equal(env[name], "0");
  }
  for (const name of ["CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_CUSTOM_HEADERS", "CLAUDE_CODE_COMPATIBLE_API_PROVIDER"]) {
    assert.equal(env[name], "");
  }
});

test("invalid inputs fail without reflecting gateway secrets into error messages", () => {
  const secret = "must-not-appear-in-errors";
  for (const bad of [
    undefined,
    {},
    { ...input, gateway: null },
    { ...input, gateway: { ...input.gateway, key: "" } },
    { ...input, gateway: { ...input.gateway, key: `${secret}\n` } },
    { ...input, gateway: { ...input.gateway, url: `http://${secret}@localhost` } },
    { ...input, gateway: { ...input.gateway, url: `http://localhost?key=${secret}` } },
    { ...input, gateway: { ...input.gateway, url: "file:///tmp/gateway" } },
    { ...input, model: undefined },
    { ...input, model: { id: "" } },
    { ...input, model: { id: `${secret}\n--settings` } },
  ]) {
    assert.throws(() => connect(bad), error => !error.message.includes(secret));
  }
});

test("loading and connecting have no filesystem or runtime dependencies", () => {
  const source = fs.readFileSync(path.join(here, "codeness.agent.js"), "utf8");
  assert.doesNotMatch(source, /^\s*import\s/m);
  assert.doesNotMatch(source, /\b(?:process|fetch|require|Bun)\s*[.(]/);
  assert.deepEqual(Object.keys(connect(input)).sort(), ["api_format", "base_url", "env", "model", "provider"]);
});
