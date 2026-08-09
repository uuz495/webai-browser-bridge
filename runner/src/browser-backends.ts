import { spawn, spawnSync } from "node:child_process";
import { realpathSync } from "node:fs";
import {
  attachToOpenedTab,
  cdpAvailable,
  cdpBrowserInstanceId,
  findLiveTabByNonce,
  findLiveTabById,
  normalizeBrowserOpenMode,
  openTabForBrowser,
  type AttachedPage,
  type BrowserOpenMode,
  type CdpTab,
} from "./cdp.ts";
import type { BrowserSecretScanProfile } from "./types.ts";

export type BrowserBackendId =
  | "atlas"
  | "comet"
  | "chrome"
  | "chrome-for-testing"
  | "chromium"
  | "cdp";

export type BrowserBackendRole = "primary" | "fallback";

export interface ListenerProcess {
  command: string;
  executablePath: string;
}

export interface BrowserBackendSpec {
  id: BrowserBackendId;
  role: BrowserBackendRole;
  cdpPort: number;
  openMode: BrowserOpenMode;
  startCommand?: string;
  readyTimeoutMs: number;
}

export interface BrowserBackendEvents {
  phase(name: string, details: Record<string, unknown>): void;
  warning(kind: string, message: string): void | Promise<void>;
}

interface StartResult {
  ok: boolean;
  detail?: string;
}

export interface BrowserBackendDependencies {
  available(port: number): Promise<boolean>;
  instanceId(port: number): Promise<string | undefined>;
  open(
    port: number,
    targetUrl: string,
    mode: BrowserOpenMode,
  ): Promise<{ tab: CdpTab & { id: string }; mode: Exclude<BrowserOpenMode, "auto"> }>;
  attach(port: number, tab: CdpTab, targetUrl: string, outDir: string): Promise<AttachedPage>;
  findByNonce(port: number, nonce: string): Promise<(CdpTab & { id: string }) | undefined>;
  findById(port: number, targetId: string): Promise<(CdpTab & { id: string }) | undefined>;
  start(command: string): StartResult;
  listenerProcesses(port: number): ListenerProcess[];
  sleep(ms: number): Promise<void>;
}

export interface BrowserBackend {
  readonly spec: BrowserBackendSpec;
  readonly id: BrowserBackendId;
  readonly cdpPort: number;
  readonly openMode: BrowserOpenMode;
  readonly role: BrowserBackendRole;
  ensureReady(events: BrowserBackendEvents): Promise<boolean>;
  instanceId(): Promise<string | undefined>;
  openTab(targetUrl: string): Promise<{ tab: CdpTab & { id: string }; mode: Exclude<BrowserOpenMode, "auto"> }>;
  attach(tab: CdpTab, targetUrl: string, outDir: string): Promise<AttachedPage>;
  findTabByNonce(nonce: string): Promise<(CdpTab & { id: string }) | undefined>;
  findTabById(targetId: string): Promise<(CdpTab & { id: string }) | undefined>;
  listenerProcesses(): ListenerProcess[];
  nativePasteBundleId(): string | undefined;
  selectSecretExemptProfile(
    profiles: readonly BrowserSecretScanProfile[],
    processes?: readonly ListenerProcess[],
  ): BrowserSecretScanProfile | undefined;
}

export interface BrowserBackendOrderOptions {
  primaryCdpPort: number;
  primaryOpenMode?: unknown;
  fallbackCdpPort?: number;
  fallbackStartCommand?: string;
  forceAtlasPrimary?: boolean;
  fallbackReadyTimeoutMs?: number;
}

const DEFAULT_FALLBACK_READY_TIMEOUT_MS = 60_000;

const defaultDependencies: BrowserBackendDependencies = {
  available: cdpAvailable,
  instanceId: cdpBrowserInstanceId,
  open: openTabForBrowser,
  attach: attachToOpenedTab,
  findByNonce: findLiveTabByNonce,
  findById: findLiveTabById,
  start: startBrowserCommand,
  listenerProcesses: listenerProcessesForPort,
  sleep: (ms) => new Promise((resolveSleep) => setTimeout(resolveSleep, ms)),
};

export class CdpBrowserBackend implements BrowserBackend {
  readonly spec: BrowserBackendSpec;
  private readonly dependencies: BrowserBackendDependencies;

  constructor(
    spec: BrowserBackendSpec,
    dependencies: BrowserBackendDependencies = defaultDependencies,
  ) {
    this.spec = spec;
    this.dependencies = dependencies;
  }

  get id(): BrowserBackendId {
    const observed = this.listenerProcesses()
      .map((processInfo) => browserBackendIdFromProcessCommand(processInfo.command))
      .filter((value): value is BrowserBackendId => Boolean(value));
    return observed.length === 1 ? observed[0]! : this.spec.id;
  }

  get cdpPort(): number {
    return this.spec.cdpPort;
  }

  get openMode(): BrowserOpenMode {
    return this.spec.openMode;
  }

  get role(): BrowserBackendRole {
    return this.spec.role;
  }

  async ensureReady(events: BrowserBackendEvents): Promise<boolean> {
    events.phase("cdp-probe", {
      port: this.cdpPort,
      backend: this.spec.id,
      role: this.role,
    });
    if (await this.dependencies.available(this.cdpPort)) return true;

    if (this.spec.startCommand) {
      const result = this.dependencies.start(this.spec.startCommand);
      if (!result.ok) {
        await events.warning(
          "browser-backend-start",
          `${this.spec.id} backend launcher could not be started: ${result.detail || "unknown error"}`,
        );
      }
    }

    if (this.spec.readyTimeoutMs <= 0) return false;
    const deadline = Date.now() + this.spec.readyTimeoutMs;
    do {
      if (await this.dependencies.available(this.cdpPort)) return true;
      await this.dependencies.sleep(1_000);
    } while (Date.now() < deadline);
    return false;
  }

  instanceId() {
    return this.dependencies.instanceId(this.cdpPort);
  }

  openTab(targetUrl: string) {
    return this.dependencies.open(this.cdpPort, targetUrl, this.openMode);
  }

  attach(tab: CdpTab, targetUrl: string, outDir: string) {
    return this.dependencies.attach(this.cdpPort, tab, targetUrl, outDir);
  }

  findTabByNonce(nonce: string) {
    return this.dependencies.findByNonce(this.cdpPort, nonce);
  }

  findTabById(targetId: string) {
    return this.dependencies.findById(this.cdpPort, targetId);
  }

  listenerProcesses(): ListenerProcess[] {
    return this.dependencies.listenerProcesses(this.cdpPort);
  }

  nativePasteBundleId(): string | undefined {
    const processes = this.listenerProcesses();
    if (processes.length !== 1) return undefined;
    return browserBundleIdFromProcessCommand(processes[0]!.command);
  }

  selectSecretExemptProfile(
    profiles: readonly BrowserSecretScanProfile[],
    processes: readonly ListenerProcess[] = this.listenerProcesses(),
  ): BrowserSecretScanProfile | undefined {
    return selectSecretExemptProfile(processes, this.cdpPort, profiles);
  }
}

export class BrowserBackendRouter {
  private selectedIndex = 0;
  readonly ordered: readonly BrowserBackend[];

  constructor(ordered: readonly BrowserBackend[]) {
    if (ordered.length === 0) throw new Error("browser backend order cannot be empty");
    this.ordered = ordered;
  }

  get current(): BrowserBackend {
    return this.ordered[this.selectedIndex]!;
  }

  async selectInitial(events: BrowserBackendEvents): Promise<BrowserBackend | undefined> {
    for (let index = 0; index < this.ordered.length; index += 1) {
      const backend = this.ordered[index]!;
      if (!(await backend.ensureReady(events))) continue;
      this.selectedIndex = index;
      if (index > 0) {
        await events.warning(
          "browser-backend-fallback",
          `Using ${backend.id} fallback on 127.0.0.1:${backend.cdpPort}.`,
        );
      }
      return backend;
    }
    return undefined;
  }

  async selectNext(events: BrowserBackendEvents): Promise<BrowserBackend | undefined> {
    for (let index = this.selectedIndex + 1; index < this.ordered.length; index += 1) {
      const backend = this.ordered[index]!;
      if (!(await backend.ensureReady(events))) continue;
      this.selectedIndex = index;
      await events.warning(
        "browser-backend-fallback",
        `Switching to ${backend.id} fallback on 127.0.0.1:${backend.cdpPort}.`,
      );
      return backend;
    }
    return undefined;
  }
}

export function buildBrowserBackendOrder(
  options: BrowserBackendOrderOptions,
  dependencies: BrowserBackendDependencies = defaultDependencies,
): BrowserBackend[] {
  const openMode = options.forceAtlasPrimary
    ? "atlas_native"
    : normalizeBrowserOpenMode(options.primaryOpenMode);
  const primaryId: BrowserBackendId = options.forceAtlasPrimary || openMode !== "cdp_rest"
    ? "atlas"
    : "cdp";
  const backends: BrowserBackend[] = [
    new CdpBrowserBackend({
      id: primaryId,
      role: "primary",
      cdpPort: options.primaryCdpPort,
      openMode,
      readyTimeoutMs: 0,
    }, dependencies),
  ];
  if (
    options.fallbackCdpPort
    && options.fallbackCdpPort > 0
    && options.fallbackCdpPort !== options.primaryCdpPort
  ) {
    backends.push(new CdpBrowserBackend({
      id: "comet",
      role: "fallback",
      cdpPort: Math.trunc(options.fallbackCdpPort),
      openMode: "cdp_rest",
      startCommand: options.fallbackStartCommand,
      readyTimeoutMs: Math.max(0, options.fallbackReadyTimeoutMs ?? DEFAULT_FALLBACK_READY_TIMEOUT_MS),
    }, dependencies));
  }
  return backends;
}

export function browserBackendIdFromProcessCommand(command: string): BrowserBackendId | undefined {
  if (/\/ChatGPT Atlas\.app\//i.test(command)) return "atlas";
  if (/\/Comet\.app\//i.test(command)) return "comet";
  if (/\/Google Chrome for Testing\.app\//i.test(command)) return "chrome-for-testing";
  if (/\/Google Chrome\.app\//i.test(command)) return "chrome";
  if (/\/Chromium\.app\//i.test(command)) return "chromium";
  return undefined;
}

export function nativePasteBundleIdForBackend(id: BrowserBackendId): string | undefined {
  if (id === "atlas") return "com.openai.atlas.web";
  if (id === "comet") return "ai.perplexity.comet";
  if (id === "chrome") return "com.google.Chrome";
  if (id === "chrome-for-testing") return "com.google.Chrome.forTesting";
  if (id === "chromium") return "org.chromium.Chromium";
  return undefined;
}

export function browserBundleIdFromProcessCommand(command: string): string | undefined {
  const id = browserBackendIdFromProcessCommand(command);
  return id ? nativePasteBundleIdForBackend(id) : undefined;
}

export function browserBundleIdForCdpPort(port: number): string | undefined {
  const processes = listenerProcessesForPort(port);
  if (processes.length !== 1) return undefined;
  return browserBundleIdFromProcessCommand(processes[0]!.command);
}

export function browserCommandMatchesSecretExemptProfile(
  command: string,
  selectedPort: number,
  profile: BrowserSecretScanProfile,
  executablePath?: string,
): boolean {
  if (profile.cdp_port !== selectedPort) return false;
  const app = profile.app_path.trim();
  const userDataDir = profile.user_data_dir.trim();
  if (!app || !userDataDir) return false;
  const parsed = parseChromiumCommand(command);
  if (!parsed) return false;
  const ports = parsed.flags.get("remote-debugging-port") ?? [];
  const profiles = parsed.flags.get("user-data-dir") ?? [];
  if (ports.length !== 1 || ports[0] !== String(selectedPort) || profiles.length !== 1) return false;
  try {
    const expectedExecutable = realpathSync(app);
    const invokedExecutable = realpathSync(parsed.executable);
    const listenerExecutable = realpathSync(executablePath ?? parsed.executable);
    const expectedProfile = realpathSync(userDataDir);
    const effectiveProfile = realpathSync(profiles[0]!);
    return invokedExecutable === expectedExecutable
      && listenerExecutable === expectedExecutable
      && effectiveProfile === expectedProfile;
  } catch {
    return false;
  }
}

export function selectSecretExemptProfile(
  processes: readonly ListenerProcess[],
  selectedPort: number,
  profiles: readonly BrowserSecretScanProfile[],
): BrowserSecretScanProfile | undefined {
  if (processes.length !== 1) return undefined;
  const matches = profiles.filter((profile) =>
    browserCommandMatchesSecretExemptProfile(
      processes[0]!.command,
      selectedPort,
      profile,
      processes[0]!.executablePath,
    )
  );
  return matches.length === 1 ? matches[0] : undefined;
}

export function listenerProcessesForPort(port: number): ListenerProcess[] {
  const listeners = spawnSync(
    "lsof",
    ["-nP", `-iTCP:${port}`, "-sTCP:LISTEN", "-t"],
    { encoding: "utf8", timeout: 5_000, maxBuffer: 1024 * 1024 },
  );
  if (listeners.error || listeners.status !== 0) return [];
  const pids = [...new Set(String(listeners.stdout || "").split(/\s+/).filter(Boolean))];
  const processes: ListenerProcess[] = [];
  for (const pid of pids) {
    const processInfo = spawnSync(
      "ps",
      ["-ww", "-p", pid, "-o", "command="],
      { encoding: "utf8", timeout: 5_000, maxBuffer: 4 * 1024 * 1024 },
    );
    const textFiles = spawnSync(
      "lsof",
      ["-a", "-p", pid, "-d", "txt", "-Fn"],
      { encoding: "utf8", timeout: 5_000, maxBuffer: 4 * 1024 * 1024 },
    );
    const executablePath = String(textFiles.stdout || "")
      .split(/\r?\n/)
      .find((line) => line.startsWith("n/"))
      ?.slice(1);
    if (
      !processInfo.error
      && processInfo.status === 0
      && processInfo.stdout.trim()
      && !textFiles.error
      && textFiles.status === 0
      && executablePath
    ) {
      processes.push({ command: processInfo.stdout.trim(), executablePath });
    }
  }
  return processes;
}

interface ParsedBrowserCommand {
  executable: string;
  flags: Map<string, string[]>;
}

function parseChromiumCommand(command: string): ParsedBrowserCommand | undefined {
  const firstFlag = command.search(/\s+--[A-Za-z0-9][A-Za-z0-9-]*(?==|\s|$)/);
  const executable = stripOuterQuotes((firstFlag < 0 ? command : command.slice(0, firstFlag)).trim());
  if (!executable) return undefined;
  const flags = new Map<string, string[]>();
  if (firstFlag < 0) return { executable, flags };
  const segments = command
    .slice(firstFlag)
    .trim()
    .split(/\s+(?=--[A-Za-z0-9][A-Za-z0-9-]*(?==|\s|$))/);
  for (const segment of segments) {
    const match = /^--([A-Za-z0-9][A-Za-z0-9-]*)(?:=([\s\S]*)|\s+([\s\S]*))?$/.exec(segment);
    if (!match) return undefined;
    const name = match[1]!;
    const value = stripOuterQuotes((match[2] ?? match[3] ?? "").trim());
    const values = flags.get(name) ?? [];
    values.push(value);
    flags.set(name, values);
  }
  return { executable, flags };
}

function stripOuterQuotes(value: string): string {
  if (value.length >= 2) {
    const first = value[0];
    const last = value[value.length - 1];
    if ((first === '"' && last === '"') || (first === "'" && last === "'")) {
      return value.slice(1, -1);
    }
  }
  return value;
}

function startBrowserCommand(command: string): StartResult {
  try {
    const child = spawn("/bin/zsh", ["-lc", command], {
      detached: true,
      stdio: "ignore",
      env: {
        ...process.env,
        LANG: "en_US.UTF-8",
        LC_ALL: "en_US.UTF-8",
      },
    });
    // Readiness polling, rather than launcher lifetime, is the browser-start success boundary.
    child.once("error", () => undefined);
    child.unref();
    return { ok: true };
  } catch (error) {
    return {
      ok: false,
      detail: error instanceof Error ? error.message : String(error),
    };
  }
}
