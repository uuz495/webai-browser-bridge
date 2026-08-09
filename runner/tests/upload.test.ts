import assert from "node:assert/strict";
import { chmod, mkdtemp, readFile, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import test from "node:test";
import { prepareUploadBundle, stageUploadBundle, uniqueUploadName } from "../src/upload.ts";
import { RunnerError } from "../src/types.ts";

async function tempRoot(): Promise<string> {
  return await mkdtemp(join(tmpdir(), "webai-upload-test-"));
}

async function writeFakeGate(
  dir: string,
  mode: "pass" | "block" | "error" | "garbage" | "archive" | "archive-blocked" | "binary-blocked",
): Promise<string> {
  const path = join(dir, `fake-gate-${mode}.js`);
  const source = `#!/usr/bin/env node
const fs = require("node:fs");
const mode = ${JSON.stringify(mode)};
const command = process.argv[2];
let input = "";
process.stdin.setEncoding("utf8");
process.stdin.on("data", (chunk) => { input += chunk; });
process.stdin.on("end", () => {
  if (mode === "error") process.exit(23);
  if (mode === "garbage") { console.log("not-json"); return; }
  const payload = JSON.parse(input || "{}");
  if (command === "scan-upload") {
    if (mode === "block" && String(payload.path || "").includes("block")) {
      console.log(JSON.stringify({ ok: false, reason: "secret-content", message: "blocked by fake gate", hits: [] }));
      return;
    }
    const scanPath = String(payload.path || "");
    if ((mode === "archive" || mode === "archive-blocked" || mode === "binary-blocked") && (scanPath.includes("webai-archive") || scanPath.endsWith(".zip"))) {
      // scan-upload rejects ALL archives by design; the runner must route to verify-archive
      // (or, for a trusted-internal bootstrap zip, the archive bypass).
      console.log(JSON.stringify({ ok: false, reason: "archive", message: "Archive upload rejected", hits: [] }));
      return;
    }
    if (mode === "binary-blocked" && scanPath.includes("callerbin") && !payload.allow_binary) {
      // Mirrors the gate: a binary caller file is rejected unless allow_binary is set. Used to prove
      // a co-bundled trusted bootstrap zip does NOT relax the binary scan for caller content.
      console.log(JSON.stringify({ ok: false, reason: "binary", message: "Binary upload rejected", hits: [] }));
      return;
    }
    console.log(JSON.stringify({ ok: true, size: fs.statSync(payload.path).size, hits: [] }));
    return;
  }
  if (command === "verify-archive") {
    if (mode === "archive-blocked") {
      console.log(JSON.stringify({ ok: false, reason: "secret-content", message: "member leaked", hits: [{ pattern: "p", start: 0, end: 1 }] }));
      return;
    }
    console.log(JSON.stringify({ ok: true, member_count: 3, total_uncompressed: 100, archive_sha256: "0".repeat(64), hits: [] }));
    return;
  }
  if (command === "disclose") {
    console.log(JSON.stringify({ text: "DISCLOSURE for " + payload.url }));
    return;
  }
  if (command === "pack-archive") {
    // Simulate the gate-OWNED packer: members are scanned during packing; write the out
    // archive so the runner can stat/hash it, then report success.
    fs.writeFileSync(payload.out, "FAKE-ARCHIVE");
    console.log(JSON.stringify({ ok: true, archive: { path: payload.out, sha256: "0".repeat(64), bytes: fs.statSync(payload.out).size, member_count: (payload.members || []).length } }));
    return;
  }
  console.error("unexpected command " + command);
  process.exit(2);
});
`;
  await writeFile(path, source, { encoding: "utf8" });
  await chmod(path, 0o755);
  return path;
}

test("uniqueUploadName is safe and collision-resistant", () => {
  const used = new Set<string>();
  assert.equal(uniqueUploadName(1, "/tmp/Foo.txt", used), "01-Foo.txt");
  assert.equal(uniqueUploadName(1, "/tmp/foo.txt", used), "01-foo-2.txt");
  assert.equal(uniqueUploadName(2, "/tmp/has spaces&symbols.md", used), "02-has_spaces_symbols.md");
  assert.equal(uniqueUploadName(0, "/tmp/anything.txt", used, true), "00-implement.md");
});

test("staging copies files, writes manifests, scans generated MANIFEST.md, and emits disclosure", async () => {
  const root = await tempRoot();
  const gate = await writeFakeGate(root, "pass");
  const checkpoint = join(root, "brief.md");
  const attachmentA = join(root, "a.txt");
  const attachmentB = join(root, "b.txt");
  const outDir = join(root, "out");
  await writeFile(checkpoint, "implement this\n", { encoding: "utf8" });
  await writeFile(attachmentA, "alpha\n", { encoding: "utf8" });
  await writeFile(attachmentB, "beta\n", { encoding: "utf8" });

  const result = await prepareUploadBundle({
    checkpoint,
    attachments: [attachmentA, attachmentB],
    outDir,
    url: "https://chatgpt.com/?temporary-chat=true",
    gateBin: gate,
    zipAttachments: false,
  });

  assert.equal(result.zipped, false);
  assert.deepEqual(result.uploadPaths.map((path) => basename(path)), ["MANIFEST.md", "00-implement.md", "01-a.txt", "02-b.txt"]);
  assert.equal((await readFile(join(result.stageDir, "00-implement.md"), "utf8")), "implement this\n");
  assert.equal((await readFile(join(result.stageDir, "01-a.txt"), "utf8")), "alpha\n");
  assert.equal((await readFile(result.disclosurePath, "utf8")), "DISCLOSURE for https://chatgpt.com/?temporary-chat=true\n");

  const manifestMarkdown = await readFile(result.manifestPath, "utf8");
  assert.match(manifestMarkdown, /# Upload Manifest/);
  assert.match(manifestMarkdown, /00-implement\.md/);
  assert.match(manifestMarkdown, /01-a\.txt/);

  const manifest = JSON.parse(await readFile(result.jsonManifestPath, "utf8"));
  assert.equal(manifest.total_bytes, (await stat(checkpoint)).size + (await stat(attachmentA)).size + (await stat(attachmentB)).size);
  assert.deepEqual(
    manifest.entries.map((entry: Record<string, unknown>) => [entry.role, entry.staged]),
    [
      ["checkpoint", "00-implement.md"],
      ["attachment", "01-a.txt"],
      ["attachment", "02-b.txt"],
    ],
  );
  assert.deepEqual(
    manifest.uploaded_artifacts.map((entry: Record<string, unknown>) => entry.name),
    ["MANIFEST.md", "00-implement.md", "01-a.txt", "02-b.txt"],
  );
});

test("staging blocks the whole bundle when scan-upload returns ok:false", async () => {
  const root = await tempRoot();
  const gate = await writeFakeGate(root, "block");
  const checkpoint = join(root, "brief.md");
  const blocked = join(root, "block.txt");
  await writeFile(checkpoint, "brief\n", { encoding: "utf8" });
  await writeFile(blocked, "fake secret\n", { encoding: "utf8" });

  await assert.rejects(
    () => stageUploadBundle({ checkpoint, attachments: [blocked], outDir: join(root, "out"), gateBin: gate }),
    (err: unknown) => err instanceof RunnerError && err.kind === "upload-exfil-blocked" && /secret-content/.test(err.message),
  );
});

test("Stage M: a follow-up re-runs the full secret/upload gate and rejects a secret-bearing attachment", async () => {
  // A follow-up reuses the parent tab but does NOT get a scan exemption: its upload bundle goes
  // through the SAME prepareUploadBundle/scanUpload path with the SAME gate_bin (carried in the
  // follow-up's task.json). Here a secret-shaped follow-up attachment is blocked exactly like a root
  // submission would be — proving the follow-up cannot smuggle credentials past the gate.
  const root = await tempRoot();
  const gate = await writeFakeGate(root, "block");
  const checkpoint = join(root, "followup-brief.md");
  const secretAttachment = join(root, "block-followup-secret.txt");
  await writeFile(checkpoint, "please refine the previous answer\n", { encoding: "utf8" });
  await writeFile(secretAttachment, "AWS_SECRET_ACCESS_KEY=looks-like-a-secret\n", { encoding: "utf8" });

  await assert.rejects(
    () =>
      prepareUploadBundle({
        checkpoint,
        attachments: [secretAttachment],
        outDir: join(root, "followup-out"),
        url: "https://chatgpt.com/?temporary-chat=true",
        gateBin: gate,
      }),
    (err: unknown) =>
      err instanceof RunnerError && err.kind === "upload-exfil-blocked" && /secret-content/.test(err.message),
  );
});

test("staging fails closed when the gate process errors or emits garbage", async () => {
  const root = await tempRoot();
  const checkpoint = join(root, "brief.md");
  const attachment = join(root, "file.txt");
  await writeFile(checkpoint, "brief\n", { encoding: "utf8" });
  await writeFile(attachment, "content\n", { encoding: "utf8" });

  const errorGate = await writeFakeGate(root, "error");
  await assert.rejects(
    () => stageUploadBundle({ checkpoint, attachments: [attachment], outDir: join(root, "out-error"), gateBin: errorGate }),
    (err: unknown) => err instanceof RunnerError && err.kind === "upload-exfil-blocked" && /gate-error/.test(err.message),
  );

  const garbageGate = await writeFakeGate(root, "garbage");
  await assert.rejects(
    () => stageUploadBundle({ checkpoint, attachments: [attachment], outDir: join(root, "out-garbage"), gateBin: garbageGate }),
    (err: unknown) => err instanceof RunnerError && err.kind === "upload-exfil-blocked" && /gate-error/.test(err.message),
  );
});

test("zipAttachments uploads checkpoint, manifest, and one attachment zip carrier", async () => {
  const root = await tempRoot();
  const gate = await writeFakeGate(root, "pass");
  const checkpoint = join(root, "brief.md");
  const attachment = join(root, "notes.txt");
  const outDir = join(root, "out-zip");
  await writeFile(checkpoint, "brief\n", { encoding: "utf8" });
  await writeFile(attachment, "notes\n", { encoding: "utf8" });

  const result = await prepareUploadBundle({
    checkpoint,
    attachments: [attachment],
    outDir,
    url: "https://chatgpt.com/?temporary-chat=true",
    gateBin: gate,
    zipAttachments: true,
  });

  assert.equal(result.zipped, true);
  assert.deepEqual(result.uploadPaths.map((path) => basename(path)), ["00-implement.md", "MANIFEST.md", "attachments-bundle.zip"]);
  const manifest = JSON.parse(await readFile(result.jsonManifestPath, "utf8"));
  assert.deepEqual(
    manifest.uploaded_artifacts.map((entry: Record<string, unknown>) => entry.name),
    ["00-implement.md", "MANIFEST.md", "attachments-bundle.zip"],
  );
});

test("zipAttachments partitions evidence across multiple carrier files", async () => {
  const root = await tempRoot();
  const gate = await writeFakeGate(root, "pass");
  const checkpoint = join(root, "brief.md");
  const attachments = ["a.txt", "b.txt", "c.txt"].map((name) => join(root, name));
  await writeFile(checkpoint, "brief\n", { encoding: "utf8" });
  for (const path of attachments) await writeFile(path, "123456\n", { encoding: "utf8" });

  const result = await stageUploadBundle({
    checkpoint,
    attachments,
    outDir: join(root, "out-partitioned"),
    gateBin: gate,
    zipAttachments: true,
    archiveSourceTargetBytes: 10,
  });

  assert.equal(result.zipped, true);
  assert.deepEqual(result.uploadPaths.map((path) => basename(path)), [
    "00-implement.md",
    "MANIFEST.md",
    "attachments-bundle-01.zip",
    "attachments-bundle-02.zip",
    "attachments-bundle-03.zip",
  ]);
});

test("near-ceiling evidence uploads directly instead of entering a smaller carrier", async () => {
  const root = await tempRoot();
  const gate = await writeFakeGate(root, "pass");
  const checkpoint = join(root, "brief.md");
  const small = join(root, "small.txt");
  const large = join(root, "large.txt");
  await writeFile(checkpoint, "brief\n", { encoding: "utf8" });
  await writeFile(small, "small\n", { encoding: "utf8" });
  await writeFile(large, "larger-than-target\n", { encoding: "utf8" });

  const result = await stageUploadBundle({
    checkpoint,
    attachments: [small, large],
    outDir: join(root, "out-direct-large"),
    gateBin: gate,
    zipAttachments: true,
    archiveSourceTargetBytes: 10,
  });

  assert.deepEqual(result.uploadPaths.map((path) => basename(path)), [
    "00-implement.md",
    "MANIFEST.md",
    "attachments-bundle.zip",
    "02-large.txt",
  ]);
});

test("prepared upload fails clearly when it cannot fit the ChatGPT file-slot budget", async () => {
  const root = await tempRoot();
  const gate = await writeFakeGate(root, "pass");
  const checkpoint = join(root, "brief.md");
  const attachmentA = join(root, "a.txt");
  const attachmentB = join(root, "b.txt");
  await writeFile(checkpoint, "brief\n", { encoding: "utf8" });
  await writeFile(attachmentA, "a\n", { encoding: "utf8" });
  await writeFile(attachmentB, "b\n", { encoding: "utf8" });

  await assert.rejects(
    () => stageUploadBundle({
      checkpoint,
      attachments: [attachmentA, attachmentB],
      outDir: join(root, "out-too-many"),
      gateBin: gate,
      zipAttachments: false,
      maxUploadFiles: 3,
    }),
    (err: unknown) =>
      err instanceof RunnerError &&
      err.kind === "upload-limit-exceeded" &&
      /accepts at most 3/.test(err.message),
  );
});

test("a gate-built archive attachment is routed to verify-archive and accepted", async () => {
  // scan-upload rejects the archive (reason "archive"); the runner must fall through to
  // verify-archive, which re-scans members and accepts a legitimate gate-built bundle.
  const root = await tempRoot();
  const gate = await writeFakeGate(root, "archive");
  const checkpoint = join(root, "brief.md");
  const archive = join(root, "workspace.webai-archive");
  await writeFile(checkpoint, "brief\n", { encoding: "utf8" });
  await writeFile(archive, "PK fake gate archive bytes\n", { encoding: "utf8" });

  const result = await stageUploadBundle({
    checkpoint,
    attachments: [archive],
    outDir: join(root, "out"),
    gateBin: gate,
    zipAttachments: true,
  });
  assert.ok(
    result.uploadPaths.some((p) => p.includes("webai-archive")),
    "the verified archive is staged for upload",
  );
  assert.equal(result.zipped, false, "a verified archive must not be nested in a carrier ZIP");
  assert.equal(result.manifest.entries[1]?.role, "verified-archive");
});

test("a canonical investigate snapshot preserves source vocabulary while remaining archive-verified", async () => {
  const root = await tempRoot();
  const checkpoint = join(root, "brief.md");
  const archive = join(root, "git-tracked-project.zip");
  const evidence = join(root, "evidence.md");
  await writeFile(checkpoint, "investigate\n", { encoding: "utf8" });
  await writeFile(archive, "PK canonical archive\n", { encoding: "utf8" });
  await writeFile(evidence, "ordinary evidence\n", { encoding: "utf8" });

  const verifyOverrides: boolean[] = [];
  const result = await stageUploadBundle({
    checkpoint,
    attachments: [archive, evidence],
    canonicalSnapshotAttachments: [archive],
    outDir: join(root, "out-canonical"),
    zipAttachments: false,
    scanUpload: async (path, opts) => path.endsWith(".zip")
      ? { ok: false, reason: "archive", message: "route to verifier", hits: [] }
      : { ok: true, size: (await stat(path)).size, hits: [] },
    verifyArchive: async (_path, opts) => {
      verifyOverrides.push(Boolean(opts.allowSecretLike));
      return opts.allowSecretLike
        ? { ok: true, member_count: 2, total_uncompressed: 20, archive_sha256: "0".repeat(64), hits: [] }
        : { ok: false, reason: "secret-content", message: "source vocabulary", hits: [] };
    },
  });

  assert.deepEqual(verifyOverrides, [true, true]);
  assert.equal(result.manifest.entries[1]?.role, "canonical-snapshot");
  assert.equal(result.manifest.entries[2]?.role, "attachment");
});

test("an archive that fails verify-archive blocks the whole bundle", async () => {
  // verify-archive (not scan-upload) is the boundary for a gate-built archive; if its
  // member re-scan rejects, the whole upload is blocked fail-closed.
  const root = await tempRoot();
  const gate = await writeFakeGate(root, "archive-blocked");
  const checkpoint = join(root, "brief.md");
  const archive = join(root, "workspace.webai-archive");
  await writeFile(checkpoint, "brief\n", { encoding: "utf8" });
  await writeFile(archive, "PK fake gate archive bytes\n", { encoding: "utf8" });

  await assert.rejects(
    () => stageUploadBundle({ checkpoint, attachments: [archive], outDir: join(root, "out"), gateBin: gate }),
    (err: unknown) =>
      err instanceof RunnerError && err.kind === "upload-exfil-blocked" && /archive verification blocked/.test(err.message),
  );
});

test("a trusted internal bootstrap zip uploads directly while a caller bare archive is still rejected", async () => {
  // Phase 0e (item 4): the daemon's OWN bootstrap zip (marked via internalBootstrapAttachments) is
  // trusted by construction — its scan-upload "archive" rejection bypasses verify-archive, so it
  // uploads even though verify-archive would reject it. A caller-supplied bare archive (NOT marked)
  // hits the SAME "archive" rejection but is routed to verify-archive and stays blocked. The
  // scanner is not weakened for caller content.
  const root = await tempRoot();
  // "archive-blocked": scan-upload rejects archives (reason "archive") AND verify-archive returns
  // ok:false — so the trusted-internal bypass is the ONLY way the bootstrap zip can upload.
  const gate = await writeFakeGate(root, "archive-blocked");
  const checkpoint = join(root, "brief.md");
  const bootstrapZip = join(root, "rust-toolchain-1.96.0-x86_64-linux.zip");
  await writeFile(checkpoint, "implement rust\n", { encoding: "utf8" });
  await writeFile(bootstrapZip, "PK fake rust toolchain bytes\n", { encoding: "utf8" });

  const result = await stageUploadBundle({
    checkpoint,
    attachments: [bootstrapZip],
    internalBootstrapAttachments: [bootstrapZip],
    outDir: join(root, "out-internal"),
    gateBin: gate,
    allowLarge: true,
    allowBinary: true,
    zipAttachments: true,
  });
  // With no PACKABLE (caller) attachments, there is no carrier bundle; the bootstrap zip is uploaded
  // directly alongside the checkpoint + manifest.
  assert.equal(result.zipped, false);
  assert.ok(
    result.uploadPaths.some((p) => p.endsWith(".zip") && basename(p).includes("rust-toolchain")),
    "the trusted bootstrap zip is uploaded directly",
  );
  assert.ok(
    result.uploadPaths.some((p) => basename(p) === basename(bootstrapZip)),
    "the trusted bootstrap keeps the exact saved-file basename",
  );
  const manifest = JSON.parse(await readFile(result.jsonManifestPath, "utf8"));
  assert.ok(
    manifest.entries.some((e: Record<string, unknown>) => e.role === "internal-bootstrap"),
    "the bootstrap zip is recorded honestly as an internal-bootstrap entry",
  );

  // A caller-supplied bare archive (NOT marked internal) is STILL rejected by verify-archive.
  const callerArchive = join(root, "caller-evil.zip");
  await writeFile(callerArchive, "PK caller archive bytes\n", { encoding: "utf8" });
  await assert.rejects(
    () =>
      stageUploadBundle({
        checkpoint,
        attachments: [callerArchive],
        outDir: join(root, "out-caller"),
        gateBin: gate,
        allowLarge: true,
        allowBinary: true,
      }),
    (err: unknown) =>
      err instanceof RunnerError && err.kind === "upload-exfil-blocked" && /archive verification blocked/.test(err.message),
    "a caller-supplied bare archive must still be rejected by verify-archive",
  );
});

test("a trusted bootstrap zip rides directly alongside a caller attachment carrier bundle", async () => {
  // Phase 0e (item 4): the real re-enablement shape — a caller attachment + the daemon bootstrap zip.
  // The caller attachment is bundled into the carrier zip; the trusted bootstrap zip is uploaded
  // DIRECTLY (never packed as a binary member, which the gate packer rejects + the sandbox could not
  // find a nested toolchain zip).
  const root = await tempRoot();
  const gate = await writeFakeGate(root, "archive-blocked");
  const checkpoint = join(root, "brief.md");
  const callerNote = join(root, "notes.txt");
  const bootstrapZip = join(root, "rust-toolchain-1.96.0-x86_64-linux.zip");
  await writeFile(checkpoint, "implement rust\n", { encoding: "utf8" });
  await writeFile(callerNote, "caller context\n", { encoding: "utf8" });
  await writeFile(bootstrapZip, "PK fake rust toolchain bytes\n", { encoding: "utf8" });

  const result = await stageUploadBundle({
    checkpoint,
    attachments: [callerNote, bootstrapZip],
    internalBootstrapAttachments: [bootstrapZip],
    outDir: join(root, "out-mixed"),
    gateBin: gate,
    allowLarge: true,
    allowBinary: true,
    zipAttachments: true,
  });
  assert.equal(result.zipped, true, "the caller attachment is bundled");
  const names = result.uploadPaths.map((p) => basename(p));
  assert.ok(names.includes("attachments-bundle.zip"), "the caller attachment rides in the carrier bundle");
  assert.ok(
    names.some((n) => n.endsWith(".zip") && n.includes("rust-toolchain")),
    "the trusted bootstrap zip is uploaded directly, not packed",
  );
});

test("a co-bundled internal bootstrap zip does NOT relax the binary scan for a caller attachment (INV-A)", async () => {
  // Phase 0e (item 4 / INV-A): the daemon derives the caller-facing allow_binary/allow_large flags
  // from CALLER attachments only, so a trusted bootstrap zip riding along does NOT relax the
  // size/binary scan for caller content. With allowBinary=false, a caller binary attachment must
  // still be rejected even though the bootstrap zip is present + trusted (the zip would upload via
  // its archive bypass; the caller binary fails closed).
  const root = await tempRoot();
  const gate = await writeFakeGate(root, "binary-blocked");
  const checkpoint = join(root, "brief.md");
  const callerBin = join(root, "callerbin.dat");
  const bootstrapZip = join(root, "rust-toolchain-1.96.0-x86_64-linux.zip");
  await writeFile(checkpoint, "implement rust\n", { encoding: "utf8" });
  await writeFile(callerBin, "caller binary payload\n", { encoding: "utf8" });
  await writeFile(bootstrapZip, "PK fake rust toolchain bytes\n", { encoding: "utf8" });

  await assert.rejects(
    () =>
      stageUploadBundle({
        checkpoint,
        attachments: [callerBin, bootstrapZip],
        internalBootstrapAttachments: [bootstrapZip],
        outDir: join(root, "out-inva-binary"),
        gateBin: gate,
        allowLarge: false,
        allowBinary: false,
        zipAttachments: true,
      }),
    (err: unknown) =>
      err instanceof RunnerError &&
      err.kind === "upload-exfil-blocked" &&
      /upload preflight blocked/.test(err.message) &&
      /binary/.test(err.message),
    "a caller binary attachment must be rejected when allowBinary is false, despite a trusted bootstrap zip",
  );
});
