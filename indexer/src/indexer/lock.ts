import { FFIType, dlopen } from "bun:ffi";
import { constants, closeSync, fstatSync, mkdirSync, openSync, statSync } from "node:fs";
import { dirname } from "node:path";

import type { Result } from "../backends/retrieval-result";

/** Exit code when another index run holds the lock (`EX_TEMPFAIL`). */
export const LOCK_BUSY_EXIT_CODE = 75;

const LOCK_EX = 2;
const LOCK_NB = 4;

/** `flock(2)`: 0 on success, -1 on failure. */
export type FlockFn = (fd: number, operation: number) => number;

/** A held refresh lock, released when the process exits; never unlocked explicitly. */
export interface HeldLock {
  readonly path: string;
  readonly fd: number;
  /** True when the locked description arrived on fd 0 (ariadne's refresh spawn). */
  readonly inherited: boolean;
}

/** The refresh lock could not be taken. */
export class RefreshLockError extends Error {
  /** True when another process holds the lock (exit {@link LOCK_BUSY_EXIT_CODE}). */
  readonly busy: boolean;

  constructor(message: string, busy = false) {
    super(message);
    this.name = "RefreshLockError";
    this.busy = busy;
  }
}

/** Lock file for `dbPath`: the db path with `.refresh.lock` appended (Rust `lock_path_for`). */
export function lockPathFor(dbPath: string): string {
  return `${dbPath}.refresh.lock`;
}

function libcPath(platform: string): string | undefined {
  if (platform === "darwin") return "/usr/lib/libSystem.B.dylib";
  if (platform === "linux") return "libc.so.6";
  return undefined;
}

/** Load libc `flock` through `bun:ffi` (macOS and Linux only). */
export function loadFlock(platform: string = process.platform): Result<FlockFn, RefreshLockError> {
  const path = libcPath(platform);
  if (path === undefined) {
    return { ok: false, error: new RefreshLockError(`flock is not supported on ${platform}`) };
  }
  try {
    const lib = dlopen(path, {
      flock: { args: [FFIType.i32, FFIType.i32], returns: FFIType.i32 },
    });
    return { ok: true, value: (fd, operation) => lib.symbols.flock(fd, operation) };
  } catch (err) {
    const reason = err instanceof Error ? err.message : String(err);
    return { ok: false, error: new RefreshLockError(`cannot load flock from ${path}: ${reason}`) };
  }
}

/** True when fd 0 is an open description of the file at `path` (same device and inode). */
export function stdinIsLockFile(path: string): boolean {
  try {
    const target = statSync(path, { bigint: true, throwIfNoEntry: false });
    if (target === undefined) return false;
    const stdin = fstatSync(0, { bigint: true });
    return stdin.dev === target.dev && stdin.ino === target.ino;
  } catch {
    return false;
  }
}

/**
 * Take the cross-process refresh lock: exclusive, non-blocking `flock`.
 *
 * When fd 0 already is an open description of the lock file (ariadne passes
 * its locked description as the child's stdin), `flock` is called on fd 0:
 * re-locking the same description succeeds, while a foreign holder still
 * makes it busy. Otherwise the file (and its directory) is created if needed
 * and locked on a new description. A new description is always busy while
 * ariadne holds the lock, which is why fd 0 is checked first. fd 0 is never
 * read or closed.
 *
 * `bun:ffi` exposes no errno, so a failing `flock` on the valid fd is
 * reported as busy (EWOULDBLOCK under `LOCK_NB`); FFI and open failures are
 * not busy.
 */
export function acquireRefreshLock(
  path: string,
  flock?: FlockFn,
): Result<HeldLock, RefreshLockError> {
  let lockFn = flock;
  if (lockFn === undefined) {
    const loaded = loadFlock();
    if (!loaded.ok) return loaded;
    lockFn = loaded.value;
  }
  const inherited = stdinIsLockFile(path);
  let fd = 0;
  try {
    if (!inherited) {
      mkdirSync(dirname(path), { recursive: true });
      fd = openSync(path, constants.O_RDWR | constants.O_CREAT, 0o644);
    }
  } catch (err) {
    const reason = err instanceof Error ? err.message : String(err);
    return {
      ok: false,
      error: new RefreshLockError(`cannot open refresh lock ${path}: ${reason}`),
    };
  }
  if (lockFn(fd, LOCK_EX | LOCK_NB) !== 0) {
    if (!inherited) closeSync(fd);
    return {
      ok: false,
      error: new RefreshLockError(`refresh lock ${path} is held by another index run`, true),
    };
  }
  return { ok: true, value: { path, fd, inherited } };
}
