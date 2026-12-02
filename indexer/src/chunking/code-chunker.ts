import type { CodeChunk } from "../chunk-types";
import { fallbackChunk } from "./fallback-chunker";
import { extractChunks } from "./node-extractors";
import { type ParserPool, TreeSitterRuntimeError } from "./parser-pool";

/**
 * How a file was chunked.
 *
 * - `tree-sitter`: AST chunks from an installed grammar.
 * - `fallback`: expected fallback (unknown language, no grammar installed, or
 *   the AST walk produced zero chunks).
 * - `degraded`: a grammar IS installed but loading it or parsing failed
 *   (grammar load error, parse cancelled); fallback chunks were used.
 */
export type ChunkStrategy = "tree-sitter" | "fallback" | "degraded";

/** Chunks for one file plus the strategy that produced them. */
export interface ChunkOutcome {
  readonly chunks: readonly CodeChunk[];
  readonly strategy: ChunkStrategy;
}

/**
 * Chunk a single source file and report which {@link ChunkStrategy} produced
 * the chunks. Uses tree-sitter when a grammar is installed for `language`,
 * otherwise the heading-aware fallback splitter ({@link fallbackChunk}).
 *
 * @param pool     - Shared {@link ParserPool} (WASM runtime + grammar cache).
 * @param repoId   - Canonical repo identifier (absolute repo root path).
 * @param filePath - File path relative to the repo root.
 * @param source   - Full source text of the file.
 * @param language - Grammar name, or `null` for files with no known grammar.
 * @throws {TreeSitterRuntimeError} When the core WASM runtime cannot be
 *   initialised. This is an environment defect and is never degraded to
 *   fallback chunks, so a broken install cannot overwrite good AST chunks.
 */
export async function chunkFileDetailed(
  pool: ParserPool,
  repoId: string,
  filePath: string,
  source: string,
  language: string | null,
): Promise<ChunkOutcome> {
  if (language === null || !pool.hasGrammar(language)) {
    return { chunks: fallbackChunk(repoId, filePath, source), strategy: "fallback" };
  }

  try {
    const parser = await pool.getParser(language);
    const tree = parser.parse(source);
    if (tree === null) {
      return { chunks: fallbackChunk(repoId, filePath, source), strategy: "degraded" };
    }

    const chunks = extractChunks(tree, source, repoId, filePath, language);
    if (chunks.length === 0) {
      return { chunks: fallbackChunk(repoId, filePath, source), strategy: "fallback" };
    }
    return { chunks, strategy: "tree-sitter" };
  } catch (err) {
    if (err instanceof TreeSitterRuntimeError) {
      throw err;
    }
    return { chunks: fallbackChunk(repoId, filePath, source), strategy: "degraded" };
  }
}

/**
 * Chunk a single source file into {@link CodeChunk}s ready for embedding.
 * Same behaviour as {@link chunkFileDetailed}, without the strategy.
 *
 * @throws {TreeSitterRuntimeError} When the core WASM runtime cannot be initialised.
 */
export async function chunkFile(
  pool: ParserPool,
  repoId: string,
  filePath: string,
  source: string,
  language: string | null,
): Promise<readonly CodeChunk[]> {
  const outcome = await chunkFileDetailed(pool, repoId, filePath, source, language);
  return outcome.chunks;
}
