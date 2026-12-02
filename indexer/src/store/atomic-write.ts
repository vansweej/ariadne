import { mkdir, rename, unlink, writeFile } from "node:fs/promises";
import { dirname } from "node:path";

/**
 * Write `data` to `path` atomically: write a sibling temp file, then rename
 * it over `path`, so readers see the old or the new content, never a partial
 * file. Creates the parent directory like `Bun.write`. On failure the temp
 * file is removed and the error is rethrown.
 */
export async function writeFileAtomic(path: string, data: string): Promise<void> {
  await mkdir(dirname(path), { recursive: true });
  const tmp = `${path}.tmp-${process.pid}-${crypto.randomUUID()}`;
  try {
    await writeFile(tmp, data);
    await rename(tmp, path);
  } catch (err) {
    await unlink(tmp).catch(() => undefined);
    throw err;
  }
}
