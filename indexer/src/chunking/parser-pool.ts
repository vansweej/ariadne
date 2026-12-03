import { existsSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { Language, Parser } from "web-tree-sitter";

import type { Result } from "../backends/retrieval-result";

/**
 * Default directory where tree-sitter `.wasm` grammar files are stored.
 *
 * The CLI resolves the directory from `ARIADNE_GRAMMARS_DIR` (see `../config`);
 * the constructor itself never reads the environment.
 * This legacy path is only the fallback for unpackaged runs; home-manager
 * still populates it for the ai-coding indexer until M6/M7. The Nix package's
 * launcher (`nix/index-codebase.in`) sets `ARIADNE_GRAMMARS_DIR` to the
 * `packages.grammars` store path built by `nix/grammars.nix`.
 *
 * Grammar files follow the naming convention:
 *   `tree-sitter-<language>.wasm`
 *
 * For example:
 *   `~/.local/share/ai-coding/grammars/tree-sitter-typescript.wasm`
 */
export const DEFAULT_GRAMMARS_DIR = join(homedir(), ".local", "share", "ai-coding", "grammars");

/**
 * Package-exported subpath of the core `web-tree-sitter` runtime wasm
 * (see the `exports` map in the `web-tree-sitter` package manifest).
 */
export const TREE_SITTER_WASM_SPECIFIER = "web-tree-sitter/tree-sitter.wasm";

/**
 * The core `web-tree-sitter` WASM runtime could not be located or initialised.
 *
 * This is an environment defect (broken install or package layout), never a
 * per-file condition: callers must propagate it instead of degrading to the
 * fallback chunker, otherwise a broken deployment silently replaces good AST
 * chunks with fallback chunks.
 */
export class TreeSitterRuntimeError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "TreeSitterRuntimeError";
  }
}

/** Resolves a module specifier to an absolute path or a `file://` URL. */
export type SpecifierResolver = (specifier: string) => string;

/**
 * Locate the core `tree-sitter.wasm` through module resolution instead of a
 * path relative to this source file.
 *
 * Independent of the `node_modules` layout: works for the isolated linker
 * (per-package `packages/codebase/node_modules`, plain dev `bun install`) and
 * for the hoisted linker used by the Nix build (`$out/node_modules` only).
 *
 * Candidates, in order:
 * 1. The package-exported subpath {@link TREE_SITTER_WASM_SPECIFIER}.
 * 2. `tree-sitter.wasm` next to the resolved `web-tree-sitter` entry module.
 *
 * @param resolveSpecifier - Module resolver; defaults to `Bun.resolveSync` from this directory.
 * @param fileExists       - Existence check; defaults to `existsSync`.
 * @returns `Ok(absolutePath)`, or `Err(TreeSitterRuntimeError)` listing every candidate tried.
 */
export function resolveTreeSitterWasm(
  resolveSpecifier: SpecifierResolver = (specifier) => Bun.resolveSync(specifier, import.meta.dir),
  fileExists: (path: string) => boolean = existsSync,
): Result<string, TreeSitterRuntimeError> {
  const tried: string[] = [];
  for (const candidate of wasmCandidates(resolveSpecifier)) {
    if (candidate.ok && fileExists(candidate.value)) {
      return candidate;
    }
    tried.push(candidate.ok ? `${candidate.value} (missing)` : candidate.error);
  }
  return {
    ok: false,
    error: new TreeSitterRuntimeError(
      `tree-sitter runtime wasm not found. Tried: ${tried.join("; ")}`,
    ),
  };
}

function wasmCandidates(resolveSpecifier: SpecifierResolver): readonly Result<string, string>[] {
  return [
    attempt(() => toFilePath(resolveSpecifier(TREE_SITTER_WASM_SPECIFIER))),
    attempt(() =>
      join(dirname(toFilePath(resolveSpecifier("web-tree-sitter"))), "tree-sitter.wasm"),
    ),
  ];
}

function attempt(compute: () => string): Result<string, string> {
  try {
    return { ok: true, value: compute() };
  } catch (err) {
    return { ok: false, error: errorMessage(err) };
  }
}

function toFilePath(resolved: string): string {
  return resolved.startsWith("file:") ? fileURLToPath(resolved) : resolved;
}

function errorMessage(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

async function initRuntimeFrom(
  resolveWasm: () => Result<string, TreeSitterRuntimeError>,
): Promise<Result<void, TreeSitterRuntimeError>> {
  const wasm = resolveWasm();
  if (!wasm.ok) {
    return wasm;
  }
  const wasmPath = wasm.value;
  try {
    await Parser.init({ locateFile: () => wasmPath });
    return { ok: true, value: undefined };
  } catch (err) {
    return {
      ok: false,
      error: new TreeSitterRuntimeError(
        `tree-sitter runtime failed to initialise from ${wasmPath}: ${errorMessage(err)}`,
      ),
    };
  }
}

/**
 * Manages a pool of `web-tree-sitter` Parser instances, one per language.
 *
 * Parsers are loaded lazily on first request and cached for the lifetime of
 * the pool. The WASM runtime is initialized once (on first `getParser()` call)
 * and shared across all parsers.
 *
 * Grammar files are loaded from `grammarsDir` using the naming convention:
 * `tree-sitter-<language>.wasm`
 *
 * ## Adding a new language
 * 1. Add the extension mapping in `discovery/detect-language.ts`.
 * 2. Add the AST node types in `chunking/node-extractors.ts`.
 * 3. Add the grammar's npm package, version and sha256 to `nix/grammars.nix`.
 *
 * @example
 * const pool = new ParserPool();
 * if (await pool.hasGrammar("typescript")) {
 *   const parser = await pool.getParser("typescript");
 *   const tree = parser.parse(sourceCode);
 * }
 */
export class ParserPool {
  private readonly grammarsDir: string;
  private readonly parsers = new Map<string, InstanceType<typeof Parser>>();
  private readonly resolveWasm: () => Result<string, TreeSitterRuntimeError>;
  private runtime: Promise<Result<void, TreeSitterRuntimeError>> | undefined;

  /**
   * @param grammarsDir - Directory holding `tree-sitter-<language>.wasm` grammars.
   * @param resolveWasm - Locates the core runtime wasm; defaults to
   *   {@link resolveTreeSitterWasm}. Injected in tests to simulate a broken layout.
   */
  constructor(
    grammarsDir: string = DEFAULT_GRAMMARS_DIR,
    resolveWasm: () => Result<string, TreeSitterRuntimeError> = () => resolveTreeSitterWasm(),
  ) {
    this.grammarsDir = grammarsDir;
    this.resolveWasm = resolveWasm;
  }

  /**
   * Initialise the shared WASM runtime once and cache the OUTCOME.
   *
   * Success and failure are both sticky: a broken runtime is reported once per
   * pool instead of being re-attempted (and re-failing) for every file.
   */
  initRuntime(): Promise<Result<void, TreeSitterRuntimeError>> {
    if (this.runtime === undefined) {
      this.runtime = initRuntimeFrom(this.resolveWasm);
    }
    return this.runtime;
  }

  /**
   * Check whether a grammar `.wasm` file exists for the given language.
   * Does not load or initialize the WASM runtime.
   *
   * @param language - Grammar name (e.g. `"typescript"`, `"rust"`).
   */
  hasGrammar(language: string): boolean {
    return existsSync(this.grammarPath(language));
  }

  /**
   * Return a fully initialized `Parser` for the given language.
   *
   * Initializes the WASM runtime on first call (idempotent).
   * Loads and caches the grammar on first request for that language.
   *
   * @param language - Grammar name (e.g. `"typescript"`, `"rust"`).
   * @throws {TreeSitterRuntimeError} If the core WASM runtime cannot be initialised.
   * @throws If the grammar file does not exist or fails to load.
   */
  async getParser(language: string): Promise<InstanceType<typeof Parser>> {
    const cached = this.parsers.get(language);
    if (cached !== undefined) return cached;

    const runtime = await this.initRuntime();
    if (!runtime.ok) {
      throw runtime.error;
    }

    const wasmPath = this.grammarPath(language);
    if (!existsSync(wasmPath)) {
      throw new Error(
        `Grammar not found for language "${language}": ${wasmPath}\nSet ARIADNE_GRAMMARS_DIR or --grammars to a directory with tree-sitter-${language}.wasm (the packaged index-codebase launcher defaults it to packages.grammars).`,
      );
    }

    const lang = await Language.load(wasmPath);
    const parser = new Parser();
    parser.setLanguage(lang);
    this.parsers.set(language, parser);
    return parser;
  }

  /** Absolute path to the `.wasm` file for the given language. */
  grammarPath(language: string): string {
    return join(this.grammarsDir, `tree-sitter-${language}.wasm`);
  }
}
