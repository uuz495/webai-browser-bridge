import { mkdirSync, unlinkSync, utimesSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import process from "node:process";

// Keep the historical directory as the fallback because the owner's external
// focus guard already watches it. New callers should use WEBAI_BROWSER_BUSY_DIR.
const DEFAULT_BUSY_DIR = "/tmp/comet_busy.d";
const REFRESH_MS = 15_000;

export interface BusyMarker {
  path: string;
  stop: () => void;
}

export function startBusyMarker(name = "checkpoint"): BusyMarker {
  const dir = process.env.WEBAI_BROWSER_BUSY_DIR ?? process.env.COMET_BUSY_DIR ?? DEFAULT_BUSY_DIR;
  const owner = `${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`;
  const marker = join(dir, `${sanitizeBusyMarkerName(name)}-${owner}`);
  let stopped = false;

  touchMarker(dir, marker);
  const interval = setInterval(() => touchMarker(dir, marker), REFRESH_MS) as ReturnType<typeof setInterval> & { unref?: () => void };
  interval.unref?.();

  return {
    path: marker,
    stop: () => {
      if (stopped) return;
      stopped = true;
      try {
        clearInterval(interval);
      } catch {
        // Best effort only.
      }
      try {
        unlinkSync(marker);
      } catch {
        // Best effort only.
      }
    },
  };
}

export function sanitizeBusyMarkerName(name: string): string {
  return name.replace(/[^A-Za-z0-9._-]+/g, "-").replace(/^[-.]+|[-.]+$/g, "") || "automation";
}

function touchMarker(dir: string, marker: string): void {
  try {
    mkdirSync(dir, { recursive: true });
    writeFileSync(marker, "", { flag: "a" });
    const now = new Date();
    utimesSync(marker, now, now);
  } catch {
    // A missing focus guard must never break the runner.
  }
}
