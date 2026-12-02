import type { Result } from "../backends/retrieval-result";
import { writeFileAtomic } from "./atomic-write";

/** Manifest layout version (Rust `MANIFEST_SCHEMA_VERSION`). */
export const MANIFEST_SCHEMA_VERSION = 1;

/** Contents of `<db>.<table>.manifest.json` (Rust `Manifest`). */
export interface StoreManifest {
  readonly model: string;
  readonly dim: number;
  readonly schema_version: number;
}

/** The manifest is unreadable or rejects this run. */
export class ManifestError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "ManifestError";
  }
}

/** What {@link ensureManifest} did. */
export type ManifestOutcome = "unchanged" | "written";

/** Manifest path: the db path with `.<table>.manifest.json` appended (Rust `manifest_path_for`). */
export function manifestPathFor(dbPath: string, table: string): string {
  return `${dbPath}.${table}.manifest.json`;
}

interface ModelName {
  readonly base: string;
  readonly tag: string | undefined;
}

function splitModel(name: string): ModelName {
  const colon = name.indexOf(":");
  if (colon === -1) return { base: name, tag: undefined };
  const tag = name.slice(colon + 1);
  return { base: name.slice(0, colon), tag: tag === "latest" ? undefined : tag };
}

/**
 * True when vectors built with `stored` can be queried with `configured`
 * (Rust `models_compatible`): equal bases (text before the first `:`) and
 * equal tags unless one side has none; a `latest` tag counts as none.
 */
export function modelsCompatible(stored: string, configured: string): boolean {
  const left = splitModel(stored);
  const right = splitModel(configured);
  const tagsOk = left.tag === undefined || right.tag === undefined || left.tag === right.tag;
  return left.base === right.base && tagsOk;
}

function isManifest(value: unknown): value is StoreManifest {
  if (typeof value !== "object" || value === null) return false;
  const v = value as Record<string, unknown>;
  return (
    typeof v.model === "string" && Number.isInteger(v.dim) && Number.isInteger(v.schema_version)
  );
}

function failure(message: string): Result<never, ManifestError> {
  return { ok: false, error: new ManifestError(message) };
}

/** Read the manifest at `path`; `null` when it does not exist. */
export async function readManifest(
  path: string,
): Promise<Result<StoreManifest | null, ManifestError>> {
  const file = Bun.file(path);
  if (!(await file.exists())) return { ok: true, value: null };
  let parsed: unknown;
  try {
    parsed = await file.json();
  } catch (err) {
    return failure(`unreadable manifest ${path}: ${err instanceof Error ? err.message : err}`);
  }
  if (!isManifest(parsed)) return failure(`malformed manifest ${path}`);
  return { ok: true, value: parsed };
}

/**
 * Check the manifest before any row is written, and stamp it when absent.
 *
 * Refuses when the table width differs from the embedder width, when the
 * manifest has another `schema_version`, or when its model is not
 * {@link modelsCompatible} with `model`. A stale `dim` is rewritten with the
 * probed table width. Writes are atomic.
 */
export async function ensureManifest(
  path: string,
  model: string,
  storedWidth: number,
  embedderWidth: number,
): Promise<Result<ManifestOutcome, ManifestError>> {
  if (storedWidth !== embedderWidth) {
    return failure(
      `the table stores ${storedWidth}-wide vectors but ${model} produces ${embedderWidth}; use a fresh --db-path`,
    );
  }
  const current = await readManifest(path);
  if (!current.ok) return current;
  const existing = current.value;
  if (existing !== null) {
    if (existing.schema_version !== MANIFEST_SCHEMA_VERSION) {
      return failure(
        `manifest ${path} has schema_version ${existing.schema_version}; this indexer writes ${MANIFEST_SCHEMA_VERSION}`,
      );
    }
    if (!modelsCompatible(existing.model, model)) {
      return failure(
        `store was built with model ${existing.model}; refusing to add ${model} embeddings (use a fresh --db-path)`,
      );
    }
    if (existing.dim === storedWidth) return { ok: true, value: "unchanged" };
  }
  const manifest: StoreManifest = {
    model,
    dim: storedWidth,
    schema_version: MANIFEST_SCHEMA_VERSION,
  };
  await writeFileAtomic(path, `${JSON.stringify(manifest, null, 2)}\n`);
  return { ok: true, value: "written" };
}
