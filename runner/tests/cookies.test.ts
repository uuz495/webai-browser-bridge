import assert from "node:assert/strict";
import test from "node:test";
import { mkdtemp, readFile, readdir } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  planCookieTrim,
  cookieHeaderBytes,
  trimChatgptCookies,
  type CookieLike,
  type TrimCdp,
} from "../src/cookies.ts";

function conv(i: number): CookieLike {
  // ~94 bytes each, like the live conv_key_* cookies
  return { name: `conv_key_${i}`, value: "x".repeat(80), domain: "chatgpt.com", path: "/" };
}

const AUTH: CookieLike[] = [
  { name: "__Secure-next-auth.session-token.0", value: "s".repeat(3900), domain: "chatgpt.com", path: "/" },
  { name: "__Secure-next-auth.session-token.1", value: "s".repeat(300), domain: "chatgpt.com", path: "/" },
  { name: "cf_clearance", value: "c".repeat(500), domain: ".chatgpt.com", path: "/" },
  { name: "__Host-xyz", value: "h".repeat(150), domain: "chatgpt.com", path: "/" },
  { name: "oai-sc", value: "o".repeat(240), domain: "chatgpt.com", path: "/" },
];

test("cookieHeaderBytes matches name=value; join size", () => {
  assert.equal(cookieHeaderBytes([]), 0);
  assert.equal(cookieHeaderBytes([{ name: "a", value: "b" }]), 3); // "a=b"
  assert.equal(cookieHeaderBytes([{ name: "a", value: "b" }, { name: "c", value: "d" }]), 8); // "a=b; c=d"
});

test("planCookieTrim: under threshold -> no trim", () => {
  const plan = planCookieTrim(AUTH, 100_000);
  assert.equal(plan.shouldTrim, false);
  assert.equal(plan.reason, "under-threshold");
  assert.deepEqual(plan.deleteNames, []);
});

test("planCookieTrim: over threshold deletes ONLY conv_key_*, never auth", () => {
  const cookies = [...AUTH, ...Array.from({ length: 52 }, (_, i) => conv(i))];
  const plan = planCookieTrim(cookies, 8000);
  assert.equal(plan.shouldTrim, true);
  assert.equal(plan.reason, "trim");
  assert.equal(plan.deleteNames.length, 52);
  assert.ok(plan.deleteNames.every((n) => n.startsWith("conv_key_")));
  // none of the protected names are in the delete list
  for (const a of AUTH) assert.ok(!plan.deleteNames.includes(a.name), `must not delete ${a.name}`);
  assert.ok(plan.projectedBytes < plan.beforeBytes);
});

test("planCookieTrim: over threshold but no cruft -> refuse (never touch protected)", () => {
  // a single oversized auth cookie, no conv_key_*
  const cookies = [{ name: "__Secure-next-auth.session-token.0", value: "s".repeat(9000), domain: "chatgpt.com", path: "/" }];
  const plan = planCookieTrim(cookies, 8000);
  assert.equal(plan.shouldTrim, false);
  assert.equal(plan.reason, "no-cruft");
  assert.deepEqual(plan.deleteNames, []);
});

function fakeCdp(initial: CookieLike[]): TrimCdp & { deleted: string[]; jar: CookieLike[] } {
  const jar = [...initial];
  const deleted: string[] = [];
  return {
    jar,
    deleted,
    async getCookies() {
      return [...jar];
    },
    async deleteCookie(cookie) {
      const idx = jar.findIndex((c) => c.name === cookie.name);
      if (idx >= 0) {
        jar.splice(idx, 1);
        deleted.push(cookie.name);
      }
    },
  };
}

async function tmpOut(): Promise<string> {
  return mkdtemp(join(tmpdir(), "cookies-test-"));
}

test("trimChatgptCookies: deletes conv_key_*, keeps auth, writes a backup first", async () => {
  const out = await tmpOut();
  const cdp = fakeCdp([...AUTH, ...Array.from({ length: 52 }, (_, i) => conv(i))]);
  const result = await trimChatgptCookies(cdp, out, 8000);

  assert.equal(result.trimmed, true);
  assert.equal(result.reason, "trim");
  assert.equal(result.deletedCount, 52);
  assert.ok(result.afterBytes < result.beforeBytes);
  // every deleted name is conv_key_*; all auth survives in the jar
  assert.ok(cdp.deleted.every((n) => n.startsWith("conv_key_")));
  for (const a of AUTH) assert.ok(cdp.jar.some((c) => c.name === a.name), `${a.name} must survive`);

  // backup written and contains the FULL pre-trim jar (incl. conv_key_*)
  assert.ok(result.backupPath, "backup path returned");
  const backups = await readdir(join(out, "cookie-backups"));
  assert.ok(backups.includes("chatgpt-cookies-backup.json"));
  const saved = JSON.parse(await readFile(result.backupPath!, "utf8"));
  assert.equal(saved.count, AUTH.length + 52);
  assert.ok(saved.cookies.some((c: CookieLike) => c.name.startsWith("conv_key_")));
});

test("trimChatgptCookies: under threshold is a no-op (no backup, no delete)", async () => {
  const out = await tmpOut();
  const cdp = fakeCdp([...AUTH]);
  const result = await trimChatgptCookies(cdp, out, 100_000);
  assert.equal(result.trimmed, false);
  assert.equal(result.reason, "under-threshold");
  assert.equal(cdp.deleted.length, 0);
  assert.equal(result.backupPath, undefined);
});

test("trimChatgptCookies: getCookies failure is non-fatal (cdp-error, nothing deleted)", async () => {
  const out = await tmpOut();
  const cdp: TrimCdp = {
    async getCookies() {
      throw new Error("CDP boom");
    },
    async deleteCookie() {
      throw new Error("should not be called");
    },
  };
  const result = await trimChatgptCookies(cdp, out, 8000);
  assert.equal(result.trimmed, false);
  assert.equal(result.reason, "cdp-error");
  assert.equal(result.deletedCount, 0);
});
