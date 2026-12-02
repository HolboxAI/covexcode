import assert from "node:assert/strict";
import test from "node:test";
import { validateEnv } from "./env.mjs";

test("an absent env is an empty object", () => {
  assert.deepEqual(validateEnv(undefined), { ok: true, env: {} });
  assert.deepEqual(validateEnv(null), { ok: true, env: {} });
});

test("valid names and values pass", () => {
  assert.deepEqual(validateEnv({ API_KEY: "abc", DB_HOST_2: "" }), {
    ok: true,
    env: { API_KEY: "abc", DB_HOST_2: "" },
  });
});

test("platform-owned and BOXCODE_ names are refused", () => {
  for (const name of ["PORT", "DATABASE_URL", "PATH", "HOME", "BOXCODE_APP_ENV"]) {
    const verdict = validateEnv({ [name]: "x" });
    assert.equal(verdict.ok, false, name);
    assert.match(verdict.error, /reserved/, name);
  }
});

test("invalid names are refused", () => {
  for (const name of ["lower", "has-dash", "1LEADING", "has space", ""]) {
    const verdict = validateEnv({ [name]: "x" });
    assert.equal(verdict.ok, false, JSON.stringify(name));
    assert.match(verdict.error, /invalid environment variable name/);
  }
});

test("non-string values, NUL bytes and oversize values are refused", () => {
  assert.equal(validateEnv({ A: 1 }).ok, false);
  assert.equal(validateEnv({ A: "x\0y" }).ok, false);
  assert.equal(validateEnv({ A: "x".repeat(8193) }).ok, false);
  assert.equal(validateEnv({ A: "x".repeat(8192) }).ok, true);
});

test("a non-object env is refused", () => {
  assert.equal(validateEnv("A=1").ok, false);
  assert.equal(validateEnv([]).ok, false);
});

test("more than 64 keys are refused", () => {
  const env = {};
  for (let i = 0; i < 65; i += 1) env[`K${i}`] = "x";
  assert.equal(validateEnv(env).ok, false);
});
