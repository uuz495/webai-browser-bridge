#!/usr/bin/env -S node --experimental-strip-types
import { resolve } from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import { main } from "./cli.ts";

process.env.WEBAI_CHATGPT_TRANSPORT = "extension";

function isEntrypoint(): boolean {
  const argvScript = process.argv[1];
  return Boolean(argvScript) && resolve(argvScript) === fileURLToPath(import.meta.url);
}

if (isEntrypoint()) {
  main().catch((error: unknown) => {
    const message = error instanceof Error ? error.message : String(error);
    process.stderr.write(`${message}\n`);
    process.exitCode = 1;
  });
}
