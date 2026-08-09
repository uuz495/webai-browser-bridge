import { spawnSync } from "node:child_process";

export const HAMMERSPOON_CLI = "/Applications/Hammerspoon.app/Contents/Frameworks/hs/hs";

export function runHammerspoonLua(command: string): string {
  const result = spawnSync(
    HAMMERSPOON_CLI,
    ["-q", "-t", "5", "-c", command],
    { encoding: "utf8", timeout: 7_000 },
  );
  const output = result.stdout.trim();
  if (result.status !== 0 || (output !== "ok" && !output.startsWith("ok:"))) {
    const detail = result.error?.message || result.stderr.trim() || output || `exit ${String(result.status)}`;
    throw new Error(`Hammerspoon command failed: ${detail}`);
  }
  return output;
}
