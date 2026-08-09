declare module "node:assert/strict" {
  const assert: {
    equal(actual: unknown, expected: unknown, message?: string): void;
    deepEqual(actual: unknown, expected: unknown, message?: string): void;
    ok(value: unknown, message?: string): void;
    match(actual: string, regexp: RegExp, message?: string): void;
    rejects(block: () => unknown | Promise<unknown>, error?: RegExp | object | ((err: unknown) => boolean), message?: string): Promise<void>;
    throws(block: () => unknown, error?: RegExp | object | ((err: unknown) => boolean), message?: string): void;
  };
  export default assert;
}

declare module "node:child_process" {
  export interface ChildProcess {
    pid?: number;
    unref(): void;
  }
  export function spawn(command: string, args?: readonly string[], options?: Record<string, unknown>): ChildProcess;
}

declare module "node:crypto" {
  export function randomBytes(size: number): { toString(encoding?: string): string };
}

declare module "node:fs" {
  export function openSync(path: string, flags: string): number;
  export function closeSync(fd: number): void;
  export function mkdirSync(path: string, options?: { recursive?: boolean }): string | undefined;
  export function writeFileSync(path: string, data: string, options?: { flag?: string; encoding?: string }): void;
  export function utimesSync(path: string, atime: number | Date, mtime: number | Date): void;
  export function unlinkSync(path: string): void;
}

declare module "node:fs/promises" {
  export function appendFile(path: string, data: string, options?: { encoding?: string }): Promise<void>;
  export function mkdir(path: string, options?: { recursive?: boolean }): Promise<unknown>;
  export function mkdtemp(prefix: string): Promise<string>;
  export function readFile(path: string, options?: { encoding?: string } | string): Promise<string>;
  export function rename(oldPath: string, newPath: string): Promise<void>;
  export function rm(path: string, options?: { recursive?: boolean; force?: boolean }): Promise<void>;
  export function stat(path: string): Promise<{ isDirectory(): boolean; isFile(): boolean }>;
  export function writeFile(path: string, data: string, options?: { encoding?: string } | string): Promise<void>;
}

declare module "node:os" {
  export function tmpdir(): string;
}

declare module "node:path" {
  export function basename(path: string): string;
  export function dirname(path: string): string;
  export function isAbsolute(path: string): boolean;
  export function join(...paths: string[]): string;
  export function resolve(...paths: string[]): string;
}

declare module "node:process" {
  const process: {
    argv: string[];
    execArgv: string[];
    execPath: string;
    env: Record<string, string | undefined>;
    pid: number;
    exit(code?: number): never;
    exitCode?: number;
    stdout: { write(chunk: string): unknown };
    stderr: { write(chunk: string): unknown };
  };
  export default process;
}

declare module "node:test" {
  export function test(name: string, fn: () => unknown | Promise<unknown>): void;
}

declare module "node:url" {
  export function fileURLToPath(url: string | URL): string;
}

declare module "playwright" {
  export const chromium: any;
}
