/**
 * Validation for the per-project environment variables a deploy may carry.
 *
 * Pure on purpose: the caller owns logging, and values must never be logged.
 * The same name/value rules are enforced by the CLI's `secrets` store, so a
 * failure here means a client that skipped its own checks, not a normal flow.
 */

const NAME = /^[A-Z_][A-Z0-9_]*$/;
const RESERVED = new Set(["PORT", "DATABASE_URL", "PATH", "HOME"]);
const MAX_KEYS = 64;
const MAX_NAME = 64;
const MAX_VALUE = 8192;

/// Returns `{ ok: true, env }` or `{ ok: false, error }`.
export function validateEnv(value) {
  if (value === undefined || value === null) {
    return { ok: true, env: {} };
  }
  if (typeof value !== "object" || Array.isArray(value)) {
    return { ok: false, error: "env must be an object of names to values" };
  }
  const entries = Object.entries(value);
  if (entries.length > MAX_KEYS) {
    return { ok: false, error: `at most ${MAX_KEYS} environment variables are allowed` };
  }
  const env = {};
  for (const [name, val] of entries) {
    if (!NAME.test(name) || name.length > MAX_NAME) {
      return { ok: false, error: `invalid environment variable name ${JSON.stringify(name)}` };
    }
    if (RESERVED.has(name) || name.startsWith("BOXCODE_")) {
      return { ok: false, error: `environment variable ${name} is reserved` };
    }
    if (typeof val !== "string") {
      return { ok: false, error: `environment variable ${name} must be a string` };
    }
    if (val.length > MAX_VALUE) {
      return { ok: false, error: `environment variable ${name} is too long` };
    }
    if (val.includes("\0")) {
      return { ok: false, error: `environment variable ${name} cannot contain a NUL byte` };
    }
    env[name] = val;
  }
  return { ok: true, env };
}
