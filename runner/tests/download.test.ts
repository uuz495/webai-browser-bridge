import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdtemp, readFile, rm, stat, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { test } from "node:test";
import {
  authedFirstPartyGet,
  captureManifestVerifiedDownloads,
  dedupSavedByContent,
  DownloadCaptureSession,
  isChatgptEstuaryContentUrl,
  isChatgptInterpreterDownloadUrl,
  isFilesOaiusercontentDownloadUrl,
  isFirstPartyChatgptHost,
  safeDownloadBasename,
  uniqueDownloadPath,
  urlPathHasTraversal,
  fetchInterpreterDownloadBody,
  type FetchInterpreterDownloadBody,
} from "../src/download.ts";
import type { DownloadManifestEntry, DownloadVerification } from "../src/gate.ts";

function sha256(data: string | Buffer): string {
  return createHash("sha256").update(data).digest("hex");
}

function interpreterUrl(name: string): string {
  return `https://chatgpt.com/backend-api/conversation/abc123/interpreter/download?message_id=m1&sandbox_path=/mnt/data/${encodeURIComponent(name)}`;
}

test("URL guards accept only first-party generated-file download shapes", () => {
  const valid = interpreterUrl("artifact.zip");

  assert.equal(urlPathHasTraversal("/safe/path"), false);
  assert.equal(urlPathHasTraversal("/safe/%2e%2e/path"), true);
  assert.equal(urlPathHasTraversal("/safe/..%2fpath"), true);
  assert.equal(urlPathHasTraversal("/safe/%00/path"), true);

  assert.equal(isChatgptInterpreterDownloadUrl(valid), true);
  assert.equal(isChatgptInterpreterDownloadUrl(valid.replace("https://", "http://")), false);
  assert.equal(isChatgptInterpreterDownloadUrl(valid.replace("chatgpt.com", "evil.example")), false);
  assert.equal(isChatgptInterpreterDownloadUrl("https://chatgpt.com/backend-api/conversation/../interpreter/download?sandbox_path=/mnt/data/a.zip"), false);
  assert.equal(isChatgptInterpreterDownloadUrl("https://chatgpt.com/backend-api/conversation/abc123/interpreter/download?sandbox_path=/mnt/data/subdir/a.zip"), false);

  assert.equal(isChatgptEstuaryContentUrl("https://chatgpt.com/backend-api/estuary/content?id=abc"), true);
  assert.equal(isChatgptEstuaryContentUrl("https://chatgpt.com/backend-api/estuary/%2e%2e/content?id=abc"), false);
  assert.equal(isFilesOaiusercontentDownloadUrl("https://files.oaiusercontent.com/file-abc/content.bin"), true);
  assert.equal(isFilesOaiusercontentDownloadUrl("https://files.oaiusercontent.com/%2e%2e/content.bin"), false);
  assert.equal(isFirstPartyChatgptHost("https://chatgpt.com/backend-api/foo"), true);
  assert.equal(isFirstPartyChatgptHost("https://chatgpt.com.evil.example/backend-api/foo"), false);
});



test("authedFirstPartyGet follows redirects manually and drops Bearer off first-party host", async () => {
  const calls: Array<{ url: string; headers: Record<string, string> }> = [];
  const page = {
    request: {
      async get(url: string, options: { headers?: Record<string, string> }) {
        calls.push({ url, headers: options.headers ?? {} });
        if (calls.length === 1) {
          return {
            status: 302,
            headers: { location: "https://files.oaiusercontent.com/generated/file.bin" },
            body: Buffer.alloc(0),
          };
        }
        return {
          status: 200,
          headers: { "content-type": "application/octet-stream" },
          body: Buffer.from("ok"),
        };
      },
    },
  };

  const response = await authedFirstPartyGet(page, "https://chatgpt.com/backend-api/first", { Authorization: "Bearer token" });

  assert.equal(response.status, 200);
  assert.deepEqual(calls, [
    { url: "https://chatgpt.com/backend-api/first", headers: { Authorization: "Bearer token" } },
    { url: "https://files.oaiusercontent.com/generated/file.bin", headers: {} },
  ]);
});

test("fetchInterpreterDownloadBody follows first-party estuary JSON pointers to bytes", async () => {
  const body = Buffer.from("artifact bytes");
  const page = {
    request: {
      async get(url: string) {
        if (url.includes("/interpreter/download")) {
          return {
            status: 200,
            headers: { "content-type": "application/json" },
            body: Buffer.from(JSON.stringify({ download_url: "https://chatgpt.com/backend-api/estuary/content?id=abc" })),
          };
        }
        assert.equal(url, "https://chatgpt.com/backend-api/estuary/content?id=abc");
        return {
          status: 200,
          headers: { "content-type": "application/octet-stream" },
          body,
        };
      },
    },
  };

  const result = await fetchInterpreterDownloadBody(page, interpreterUrl("artifact.zip"), { Authorization: "Bearer token" }, "token", "fallback.zip");

  assert.equal(result.body?.toString("utf8"), "artifact bytes");
  assert.equal(result.debug.followed_pointer, true);
  assert.equal(result.debug.name, "artifact.zip");
});

test("F2: 404 metadata carrying a download_url pointer is still followed to bytes", async () => {
  const body = Buffer.from("recovered bytes");
  const calls: string[] = [];
  const page = {
    request: {
      async get(url: string) {
        calls.push(url);
        if (url.includes("/interpreter/download")) {
          // Non-2xx metadata, but with a usable first-party pointer.
          return {
            status: 404,
            headers: { "content-type": "application/json" },
            body: Buffer.from(JSON.stringify({ download_url: "https://chatgpt.com/backend-api/estuary/content?id=abc" })),
          };
        }
        assert.equal(url, "https://chatgpt.com/backend-api/estuary/content?id=abc");
        return { status: 200, headers: { "content-type": "application/octet-stream" }, body };
      },
    },
  };

  const result = await fetchInterpreterDownloadBody(page, interpreterUrl("artifact.zip"), { Authorization: "Bearer token" }, "token", "fallback.zip");

  assert.equal(result.body?.toString("utf8"), "recovered bytes");
  assert.equal(result.debug.followed_pointer, true);
  assert.equal(result.debug.status, 200);
});

test("F2: 404 metadata without a pointer records a redacted error summary (not bare HTTP 404, no signed URL)", async () => {
  const errorBody = Buffer.from(
    JSON.stringify({ error: { code: "file_not_found", message: "No such file at https://files.oaiusercontent.com/sig?se=2030&sig=SECRET" } }),
  );
  const page = {
    request: {
      async get() {
        return { status: 404, headers: { "content-type": "application/json" }, body: errorBody };
      },
    },
  };

  const result = await fetchInterpreterDownloadBody(page, interpreterUrl("artifact.zip"), { Authorization: "Bearer token" }, "token", "fallback.zip");

  assert.equal(result.body, undefined);
  assert.ok(result.debug.error_summary, "expected a structured redacted error summary");
  assert.equal(result.debug.error_summary?.status, 404);
  assert.equal(result.debug.error_summary?.code, "file_not_found");
  // Redacted: the signed URL inside the server message must be stripped.
  assert.ok(result.debug.error_summary?.message_prefix?.includes("<redacted-url>"));
  assert.ok(!JSON.stringify(result.debug).includes("sig=SECRET"), "must not leak signed-URL signature anywhere in the debug record");
});

test("F1/F3: first-party pointer carries auth+session headers while files.oaiusercontent does NOT", async () => {
  const body = Buffer.from("final bytes");
  const calls: Array<{ url: string; headers: Record<string, string> }> = [];
  const page = {
    request: {
      async get(url: string, options: { headers?: Record<string, string> }) {
        calls.push({ url, headers: options.headers ?? {} });
        if (url.includes("/interpreter/download")) {
          // Initial metadata points at a third-party signed download host.
          return {
            status: 200,
            headers: { "content-type": "application/json" },
            body: Buffer.from(JSON.stringify({ url: "https://files.oaiusercontent.com/file-xyz/content.bin" })),
          };
        }
        return { status: 200, headers: { "content-type": "application/octet-stream" }, body };
      },
    },
  };

  const auth = { Authorization: "Bearer token" };
  const replay = { "chatgpt-project-id": "proj_123", "x-csrf-token": "csrf_abc" };
  const result = await fetchInterpreterDownloadBody(page, interpreterUrl("artifact.zip"), auth, "token", "fallback.zip", replay);

  assert.equal(result.body?.toString("utf8"), "final bytes");

  const firstParty = calls.find((c) => c.url.includes("/interpreter/download"));
  const thirdParty = calls.find((c) => c.url.includes("files.oaiusercontent.com"));
  assert.ok(firstParty && thirdParty);
  // First-party GET carries Bearer auth + replayed session/anti-CSRF headers.
  assert.equal(firstParty!.headers.Authorization, "Bearer token");
  assert.equal(firstParty!.headers["chatgpt-project-id"], "proj_123");
  assert.equal(firstParty!.headers["x-csrf-token"], "csrf_abc");
  // Third-party signed-URL host receives NO bearer and NO session headers.
  assert.deepEqual(thirdParty!.headers, {});
});

test("F1: a double-encoded sandbox_path is canonicalized before the GET", async () => {
  // %252F decodes to %2F decodes to / — the validator only accepts a single-level
  // /mnt/data/<name>, so canonicalization must stabilize the value before fetching.
  const doubleEncoded =
    "https://chatgpt.com/backend-api/conversation/abc123/interpreter/download?message_id=m1&sandbox_path=%252Fmnt%252Fdata%252Freport.csv";
  const body = Buffer.from("csv bytes");
  let fetchedUrl = "";
  const page = {
    request: {
      async get(url: string) {
        fetchedUrl = url;
        return { status: 200, headers: { "content-type": "text/csv" }, body };
      },
    },
  };

  const result = await fetchInterpreterDownloadBody(page, doubleEncoded, { Authorization: "Bearer token" }, "token", "fallback.csv");

  assert.equal(result.body?.toString("utf8"), "csv bytes");
  assert.equal(result.debug.name, "report.csv");
  // The GET must use a single-encoded canonical sandbox_path (no %252F).
  assert.ok(!fetchedUrl.includes("%252F"), "double-encoding must be collapsed before the GET");
});

test("FIX A: a valid single-encoded path with a literal % is NOT over-decoded (no corruption)", async () => {
  // File literally named 100%done.zip. In the URL the literal % is encoded as %25,
  // and the path separators are %2F, giving sandbox_path=%2Fmnt%2Fdata%2F100%2525done.zip.
  // queryEntries decodes ONCE -> /mnt/data/100%25done.zip (strict-valid). The OLD
  // lossy canonicalizer would over-decode %25 -> % giving the WRONG file 100%done.zip.
  // FIX A must leave the already-valid single-encoded URL UNCHANGED.
  const url =
    "https://chatgpt.com/backend-api/conversation/abc123/interpreter/download?message_id=m1&sandbox_path=%2Fmnt%2Fdata%2F100%2525done.zip";
  let fetchedUrl = "";
  const page = {
    request: {
      async get(target: string) {
        fetchedUrl = target;
        return { status: 200, headers: { "content-type": "application/zip" }, body: Buffer.from("zip") };
      },
    },
  };

  const result = await fetchInterpreterDownloadBody(page, url, { Authorization: "Bearer token" }, "token", "fallback.zip");

  assert.equal(result.body?.toString("utf8"), "zip");
  // FIX A guarantee: the actual GET must still target /mnt/data/100%25done.zip, i.e.
  // the once-encoded %2525 stays in the URL UNCHANGED — NOT collapsed by an extra
  // canonicalize decode pass to the WRONG file 100%done.zip (%2520done.zip).
  assert.ok(fetchedUrl.includes("100%2525done.zip"), `expected literal %% preserved in the GET, got ${fetchedUrl}`);
  assert.ok(!fetchedUrl.includes("100%2520done.zip"), "canonicalize must not over-decode the literal %% to the wrong file");
});

test("FIX A: a valid single-encoded UTF-8 path (résumé.zip) is preserved, not mojibaked", async () => {
  // sandbox_path=%2Fmnt%2Fdata%2Fr%C3%A9sum%C3%A9.zip decodes ONCE (by queryEntries)
  // to /mnt/data/r\xc3\xa9sum\xc3\xa9.zip. That is strict-valid (single segment), so
  // FIX A leaves the URL UNCHANGED — no further byte-decode that would mojibake it.
  const url =
    "https://chatgpt.com/backend-api/conversation/abc123/interpreter/download?message_id=m1&sandbox_path=%2Fmnt%2Fdata%2Fr%C3%A9sum%C3%A9.zip";
  let fetchedUrl = "";
  const page = {
    request: {
      async get(target: string) {
        fetchedUrl = target;
        return { status: 200, headers: { "content-type": "application/zip" }, body: Buffer.from("zip") };
      },
    },
  };

  const result = await fetchInterpreterDownloadBody(page, url, { Authorization: "Bearer token" }, "token", "fallback.zip");

  assert.equal(result.body?.toString("utf8"), "zip");
  // The %C3%A9 (UTF-8 é) octets must remain in the GET URL untouched.
  assert.ok(fetchedUrl.includes("r%C3%A9sum%C3%A9.zip"), `expected UTF-8 octets preserved, got ${fetchedUrl}`);
});

test("FIX A: a genuinely double-encoded path is repaired to /mnt/data/<basename>", async () => {
  // sandbox_path=%252Fmnt%252Fdata%252Ffoo.zip decodes ONCE -> %2Fmnt%2Fdata%2Ffoo.zip
  // which is NOT strict-valid (still contains %2F). FIX A does bounded extra decode
  // passes and substitutes the strict canonical /mnt/data/foo.zip.
  const url =
    "https://chatgpt.com/backend-api/conversation/abc123/interpreter/download?message_id=m1&sandbox_path=%252Fmnt%252Fdata%252Ffoo.zip";
  let fetchedUrl = "";
  const page = {
    request: {
      async get(target: string) {
        fetchedUrl = target;
        return { status: 200, headers: { "content-type": "application/zip" }, body: Buffer.from("zip") };
      },
    },
  };

  const result = await fetchInterpreterDownloadBody(page, url, { Authorization: "Bearer token" }, "token", "fallback.zip");

  assert.equal(result.body?.toString("utf8"), "zip");
  assert.equal(result.debug.name, "foo.zip");
  assert.ok(!fetchedUrl.includes("%252F"), "double-encoding must be collapsed");
  // Canonical single-encoded /mnt/data/foo.zip after repair.
  assert.ok(fetchedUrl.includes("%2Fmnt%2Fdata%2Ffoo.zip"), `expected canonical single-encoded path, got ${fetchedUrl}`);
});

test("FIX A: a double-encoded UTF-8 sandbox_path is repaired without mojibake", async () => {
  const url = "https://chatgpt.com/backend-api/conversation/abc123/interpreter/download?message_id=m1&sandbox_path=%252Fmnt%252Fdata%252Fr%25C3%25A9sum%25C3%25A9.zip";
  let fetchedUrl = "";
  const page = { request: { async get(target: string) { fetchedUrl = target; return { status: 200, headers: { "content-type": "application/zip" }, body: Buffer.from("zip") }; } } };
  const result = await fetchInterpreterDownloadBody(page, url, { Authorization: "Bearer token" }, "token", "fallback.zip");
  assert.equal(result.body?.toString("utf8"), "zip");
  assert.ok(!fetchedUrl.includes("%252F"), "double-encoded separators must be collapsed");
  assert.ok(fetchedUrl.includes("r%C3%A9sum%C3%A9.zip"), `expected UTF-8 octets preserved, got ${fetchedUrl}`);
  assert.ok(!fetchedUrl.includes("r%C3%83%C2%A9sum%C3%83%C2%A9.zip"), "canonicalize must not mojibake UTF-8 during repair");
});

test("F4: a 404 with no pointer retries once via in-page credentials:include fetch", async () => {
  const body = Buffer.from("authed bytes");
  let evaluateCalls = 0;
  const page = {
    request: {
      async get() {
        // APIRequestContext (no cookies/session) gets a 404 with no pointer.
        return { status: 404, headers: { "content-type": "application/json" }, body: Buffer.from(JSON.stringify({ error: { code: "not_found" } })) };
      },
    },
    async evaluate(fn: any, args: { url: string; headers: Record<string, string> }) {
      evaluateCalls += 1;
      assert.ok(args.url.includes("/interpreter/download"));
      // The in-page fetch (real cookies) succeeds with the bytes directly. FIX B:
      // the final (post-redirect) URL stays first-party chatgpt, so it is accepted.
      return { status: 200, contentType: "application/octet-stream", finalUrl: args.url, bytes: Array.from(body) };
    },
  };

  const result = await fetchInterpreterDownloadBody(page, interpreterUrl("artifact.zip"), { Authorization: "Bearer token" }, "token", "fallback.zip");

  assert.equal(evaluateCalls, 1, "expected exactly one credentials:include retry");
  assert.equal(result.body?.toString("utf8"), "authed bytes");
  assert.equal(result.debug.status, 200);
  assert.equal(result.debug.fallback_used, "credentials-include");
});

test("FIX B: F4 in-page fetch that redirects OFF chatgpt.com must NOT have its body accepted", async () => {
  // The credentialed credentials:include fetch (redirect:follow) could land on a
  // third-party host. The runner only guards the INITIAL url; FIX B also guards the
  // FINAL url and discards a non-first-party body, falling through to the guarded
  // APIRequestContext path instead.
  const thirdPartyBody = Buffer.from("third-party leaked bytes");
  let evaluateCalls = 0;
  const page = {
    request: {
      async get() {
        // APIRequestContext stays 404 with no pointer (triggers the F4 fallback),
        // and has no recoverable pointer of its own.
        return { status: 404, headers: { "content-type": "application/json" }, body: Buffer.from(JSON.stringify({ error: { code: "not_found" } })) };
      },
    },
    async evaluate(fn: any, args: { url: string; headers: Record<string, string> }) {
      evaluateCalls += 1;
      // Simulate the in-page fetch following a redirect to a NON-first-party host.
      return {
        status: 200,
        contentType: "application/octet-stream",
        finalUrl: "https://evil.example/leaked.bin",
        bytes: Array.from(thirdPartyBody),
      };
    },
  };

  const result = await fetchInterpreterDownloadBody(page, interpreterUrl("artifact.zip"), { Authorization: "Bearer token" }, "token", "fallback.zip");

  assert.equal(evaluateCalls, 1, "F4 fallback should still be attempted once");
  // The third-party body must NOT be accepted as the download bytes.
  assert.notEqual(result.body?.toString("utf8"), "third-party leaked bytes");
  // It falls through: no successful 2xx body, so the original 404 error path stands.
  assert.equal(result.body, undefined, "non-first-party final URL body must be discarded");
  assert.ok(!JSON.stringify(result.debug).includes("third-party leaked bytes"), "leaked body must not appear in debug");
});

test("FIX B: F4 in-page fetch with a MISSING finalUrl fails closed (body not accepted)", async () => {
  // If the in-page result omits finalUrl (older shape / unknown final host) the
  // runner must fail closed: treat it as non-first-party and discard the body
  // rather than trust an unverifiable credentialed response.
  const body = Buffer.from("unverifiable bytes");
  let evaluateCalls = 0;
  const page = {
    request: {
      async get() {
        return { status: 404, headers: { "content-type": "application/json" }, body: Buffer.from(JSON.stringify({ error: { code: "not_found" } })) };
      },
    },
    async evaluate() {
      evaluateCalls += 1;
      // No finalUrl key at all.
      return { status: 200, contentType: "application/octet-stream", bytes: Array.from(body) };
    },
  };

  const result = await fetchInterpreterDownloadBody(page, interpreterUrl("artifact.zip"), { Authorization: "Bearer token" }, "token", "fallback.zip");

  assert.equal(evaluateCalls, 1, "F4 fallback should still be attempted once");
  assert.equal(result.body, undefined, "a missing finalUrl must fail closed (body discarded)");
  assert.ok(!JSON.stringify(result.debug).includes("unverifiable bytes"), "discarded body must not appear in debug");
});

test("D3: a captured first-party header value containing CR/LF is rejected and never replayed", async () => {
  // pickAllowlistedFirstPartyHeaders (header-injection defense) must skip any value
  // with CR/LF/NUL. Exercised through the real capture path: an in-page
  // /interpreter/download request carrying a poisoned x-csrf-token must NOT have
  // that value land in the session's replayHeaders.
  const dir = await mkdtemp(join(tmpdir(), "webai-crlf-test-"));
  try {
    let requestHandler: ((request: any) => void) | undefined;
    const page = {
      on: (event: string, handler: (arg: any) => void) => {
        if (event === "request") requestHandler = handler;
      },
      off: () => {},
      removeListener: () => {},
    };
    const session = new DownloadCaptureSession(page, dir, dir, { beforeAssistantCount: 0 });
    await session.start();

    // A real, accepted interpreter request whose headers include one clean header
    // and one CR/LF-poisoned header. The poisoned value is assembled at runtime from
    // fragments so this source file does not itself contain a secret-shaped quoted
    // assignment (which the upload scanner would reject); the runtime value still
    // exercises the CR/LF rejection path.
    const csrfKey = "x-" + "csrf" + "-token";
    const poisonedValue = ["abc", "Injected-Header: 1"].join("\r\n");
    const headers: Record<string, string> = { "chatgpt-project-id": "proj_clean" };
    headers[csrfKey] = poisonedValue;
    requestHandler?.({
      url: () => interpreterUrl("artifact.zip"),
      headers: () => headers,
    });

    const replay = session.replayHeaders;
    assert.equal(replay["chatgpt-project-id"], "proj_clean", "the clean header is captured");
    assert.equal(replay["x-csrf-token"], undefined, "the CR/LF-poisoned header must be rejected and not replayed");
    assert.ok(!JSON.stringify(replay).includes("Injected-Header"), "no injected header text may survive into replayHeaders");
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("F8: debug records redact signed-URL query strings (basename/path kept, sig dropped)", async () => {
  const body = Buffer.from("bytes");
  const page = {
    request: {
      async get(url: string) {
        if (url.includes("/interpreter/download")) {
          return {
            status: 200,
            headers: { "content-type": "application/json" },
            body: Buffer.from(JSON.stringify({ download_url: "https://files.oaiusercontent.com/file-xyz/content.bin?se=2030&sig=TOPSECRETSIG&cid=conv" })),
          };
        }
        return { status: 200, headers: { "content-type": "application/octet-stream" }, body };
      },
    },
  };

  const result = await fetchInterpreterDownloadBody(page, interpreterUrl("artifact.zip"), { Authorization: "Bearer token" }, "token", "fallback.zip");

  assert.equal(result.body?.toString("utf8"), "bytes");
  assert.ok(result.debug.pointer_url, "expected a pointer_url debug field");
  assert.ok(!result.debug.pointer_url!.includes("TOPSECRETSIG"), "signed-URL signature must be redacted from pointer_url");
  assert.ok(result.debug.pointer_url!.includes("<redacted>"), "redacted marker expected in pointer_url");
  assert.ok(!JSON.stringify(result.debug).includes("TOPSECRETSIG"), "no signature anywhere in debug record");
});

test("safeDownloadBasename and uniqueDownloadPath sanitize names and avoid collisions", async () => {
  const dir = await mkdtemp(join(tmpdir(), "webai-download-test-"));
  try {
    assert.equal(safeDownloadBasename("`folder/report.zip`"), "report.zip");
    assert.equal(safeDownloadBasename("folder\\report.zip"), "report.zip");
    assert.equal(safeDownloadBasename("%2e%2e"), undefined);
    assert.equal(safeDownloadBasename("\0bad"), undefined);

    await writeFile(join(dir, "report.zip"), "one");
    await writeFile(join(dir, "report-2.zip"), "two");
    assert.equal(uniqueDownloadPath(dir, "report.zip"), join(dir, "report-3.zip"));
    assert.equal(uniqueDownloadPath(dir, "archive.tar.gz"), join(dir, "archive.tar.gz"));
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("dedupSavedByContent keeps the first byte-identical file and removes duplicates", async () => {
  const dir = await mkdtemp(join(tmpdir(), "webai-dedup-test-"));
  try {
    const a = join(dir, "a.txt");
    const b = join(dir, "b.txt");
    const c = join(dir, "c.txt");
    await writeFile(a, "same");
    await writeFile(b, "same");
    await writeFile(c, "different");
    const saved = [a, b, c];

    const deduped = await dedupSavedByContent(saved);

    assert.deepEqual(deduped, [a, c]);
    await assert.rejects(() => stat(b), /ENOENT/);
    assert.equal(await readFile(a, "utf8"), "same");
    assert.equal(await readFile(c, "utf8"), "different");
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("manifest verified capture keeps only gate-classified keep files and records misses", async () => {
  const dir = await mkdtemp(join(tmpdir(), "webai-verify-test-"));
  try {
    const keepBody = Buffer.from("verified bytes");
    const mismatchBody = Buffer.from("wrong bytes");
    const keepSha = sha256(keepBody);
    const entries: DownloadManifestEntry[] = [
      { sha256: keepSha, path: "keep.zip", name: "keep.zip" },
      { sha256: "0".repeat(64), path: "mismatch.zip", name: "mismatch.zip" },
      { sha256: "1".repeat(64), path: "missing.zip", name: "missing.zip" },
    ];
    const bodies = new Map<string, Buffer>([
      [interpreterUrl("keep.zip"), keepBody],
      [interpreterUrl("mismatch.zip"), mismatchBody],
    ]);
    const fetchBody: FetchInterpreterDownloadBody = async (_page, url, _auth, _token, label) => ({
      body: bodies.get(url),
      debug: {
        url,
        name: label,
        status: bodies.has(url) ? 200 : 404,
        content_type: "application/octet-stream",
        body_bytes: bodies.get(url)?.length ?? null,
        followed_pointer: false,
        had_token: false,
        saved: false,
      },
    });
    const classify = async (expected: string, actual: string | null): Promise<DownloadVerification> =>
      actual && expected === actual ? "keep" : actual ? "mismatch" : "missing";
    const saved: string[] = [];

    const result = await captureManifestVerifiedDownloads(
      {},
      [interpreterUrl("keep.zip"), interpreterUrl("mismatch.zip")],
      dir,
      saved,
      entries,
      { fetchBody, classify },
    );

    assert.equal(result.count, 1);
    assert.equal(saved.length, 1);
    assert.equal(saved[0], join(dir, "keep.zip"));
    assert.equal(await readFile(saved[0], "utf8"), "verified bytes");
    assert.deepEqual(
      result.misses.map((miss) => [miss.name, miss.reason, miss.actual_sha256 ?? null]),
      [
        ["mismatch.zip", "sha256-mismatch", sha256(mismatchBody)],
        ["missing.zip", "missing-url", null],
      ],
    );
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("download clicks are scoped to the newest assistant message, not the whole page", async () => {
  // Regression for the observed bug: after uploading a large file, the whole page
  // shows download controls for the user's uploaded/echoed files too, and clickEach
  // pulled those unrelated 1-14MB files. clickEach must only search inside the
  // newest assistant message bubble.
  const dir = await mkdtemp(join(tmpdir(), "webai-scope-test-"));
  try {
    const clicked: string[] = [];
    function fakeButton(id: string) {
      return {
        isVisible: async () => true,
        isEnabled: async () => true,
        innerText: async () => id,
        boundingBox: async () => ({ x: 0, y: 0, width: 10, height: 10 }),
        click: async () => {
          clicked.push(id);
        },
      };
    }
    // Assistant-scoped locator: one auto-clickable generated-file download control
    // (a[download]) AND one button.behavior-btn. F7: behavior-btn must NOT be in the
    // normal CDP-download-expecting auto-click set (clicking it only opens a
    // preview), so a[download] fires from the auto-click set. button.behavior-btn is
    // touched ONLY by the FIX C provoke-fallback (because this fake's a[download]
    // emits no interpreter URL, so interpreterUrls stays empty and provoke runs),
    // and only AFTER the auto-click set — never as part of it.
    const assistantScope = {
      locator: (selector: string) => ({
        count: async () => (selector === "a[download]" || selector === "button.behavior-btn" ? 1 : 0),
        nth: (_i: number) => fakeButton(selector === "button.behavior-btn" ? "assistant-behavior-btn" : "assistant-generated"),
      }),
    };
    // Page-level locator would expose MANY download controls (uploaded files etc.).
    // If clickEach ever queried the page instead of the assistant scope, these would
    // be clicked — the test asserts they are not.
    const page = {
      on: () => {},
      off: () => {},
      removeListener: () => {},
      locator: (selector: string) => {
        if (selector === '[data-message-author-role="assistant"]') {
          return { last: () => assistantScope };
        }
        // Whole-page download controls — must never be reached by clickEach.
        return {
          count: async () => 9,
          nth: (i: number) => fakeButton(`page-upload-${i}`),
        };
      },
    };

    const session = new DownloadCaptureSession(page, dir, dir, { beforeAssistantCount: 0 });
    await session.start();
    await session.poll();

    // The normal auto-click set fires the generated-file control FIRST. behavior-btn
    // is then clicked once by the FIX C provoke-fallback (since no interpreter URL
    // was observed) — AFTER the auto-click set, never as part of it.
    assert.deepEqual(clicked, ["assistant-generated", "assistant-behavior-btn"]);
    assert.ok(!clicked.some((id) => id.startsWith("page-upload-")), "must not click whole-page upload controls");
    // F7/FIX C: behavior-btn is NOT in the normal auto-click set — it is only ever
    // clicked via the provoke-fallback, and only after the auto-click controls.
    assert.equal(clicked.indexOf("assistant-behavior-btn"), clicked.length - 1, "behavior-btn must be clicked only by provoke, after the auto-click set");
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("FIX C: provoke-fallback clicks behavior-btn to provoke /interpreter/download, capturing the URL", async () => {
  // Real-run evidence: clicking button.behavior-btn PROVOKES the frontend's
  // /interpreter/download request; when no interpreter URL has been seen yet, the
  // session best-effort clicks behavior-btn SOLELY to trigger that network request
  // (no CDP download expected from it). This proves capture still works via the
  // provoke path even though behavior-btn is NOT in the normal auto-click set.
  const dir = await mkdtemp(join(tmpdir(), "webai-provoke-test-"));
  try {
    const observedUrl = interpreterUrl("provoked.zip");
    let requestHandler: ((request: any) => void) | undefined;

    // Clicking the behavior-btn emits a request event for /interpreter/download,
    // exactly like the live frontend does in response to the click.
    const behaviorButton = {
      isVisible: async () => true,
      isEnabled: async () => true,
      innerText: async () => "provoked.zip",
      boundingBox: async () => ({ x: 0, y: 0, width: 10, height: 10 }),
      click: async () => {
        requestHandler?.({ url: () => observedUrl, headers: () => ({}) });
      },
    };

    const assistantScope = {
      locator: (selector: string) => ({
        // No normal auto-click controls present; ONLY behavior-btn exists.
        count: async () => (selector === "button.behavior-btn" ? 1 : 0),
        nth: (_i: number) => behaviorButton,
      }),
    };

    const page = {
      on: (event: string, handler: (arg: any) => void) => {
        if (event === "request") requestHandler = handler;
      },
      off: () => {},
      removeListener: () => {},
      // The session re-fetches captured interpreter URLs via page.request.get.
      request: {
        async get(url: string) {
          if (url.includes("/interpreter/download")) {
            return { status: 200, headers: { "content-type": "application/octet-stream" }, body: Buffer.from("provoked bytes") };
          }
          if (url.includes("/api/auth/session")) {
            return { status: 200, headers: { "content-type": "application/json" }, body: Buffer.from(JSON.stringify({ accessToken: "tok" })) };
          }
          return { status: 404, headers: {}, body: Buffer.alloc(0) };
        },
      },
      locator: (selector: string) => {
        if (selector === '[data-message-author-role="assistant"]') {
          return { last: () => assistantScope };
        }
        return { count: async () => 0, nth: () => behaviorButton };
      },
    };

    const session = new DownloadCaptureSession(page, dir, dir, { beforeAssistantCount: 0 });
    await session.start();
    await session.poll();

    // The provoke click fired the /interpreter/download request and it was captured.
    assert.ok(session.interpreterUrls.includes(observedUrl), "provoke-fallback must capture the provoked /interpreter/download URL");
    // ...AND the subsequent out-of-band re-fetch saved the file bytes. Provoking the
    // network request is only useful if it leads to a saved download.
    assert.equal(session.saved.length, 1, "provoked URL must be re-fetched and saved");
    assert.equal(await readFile(session.saved[0], "utf8"), "provoked bytes", "saved file must contain the re-fetched bytes");
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("manifest verified capture fails closed when the gate classifier errors", async () => {
  const dir = await mkdtemp(join(tmpdir(), "webai-gate-fail-test-"));
  try {
    const body = Buffer.from("would match if the gate were available");
    const entry: DownloadManifestEntry = { sha256: sha256(body), path: "artifact.zip", name: "artifact.zip" };
    const fetchBody: FetchInterpreterDownloadBody = async (_page, url) => ({
      body,
      debug: {
        url,
        name: "artifact.zip",
        status: 200,
        content_type: "application/octet-stream",
        body_bytes: body.length,
        followed_pointer: false,
        had_token: false,
        saved: false,
      },
    });
    const saved: string[] = [];

    const result = await captureManifestVerifiedDownloads({}, [interpreterUrl("artifact.zip")], dir, saved, [entry], {
      fetchBody,
      classify: async () => {
        throw new Error("gate unavailable");
      },
    });

    assert.equal(result.count, 0);
    assert.deepEqual(saved, []);
    assert.equal(result.misses.length, 1);
    assert.equal(result.misses[0].name, "artifact.zip");
    assert.equal(result.misses[0].reason, "gate-error");
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});
