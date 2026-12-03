/**
 * Post-install smoke check for the tree-sitter runtime.
 *
 * Usage (from `indexer/` or the Nix package's `lib/ariadne-indexer` directory):
 *   bun scripts/check-tree-sitter-runtime.ts [grammars-dir]
 *
 * 1. Initialises the core runtime through `ParserPool.getParser` with an empty
 *    grammars directory; reaching "Grammar not found" proves the runtime
 *    started. Exit 1 otherwise.
 * 2. When `grammars-dir` contains `tree-sitter-typescript.wasm`, also loads that
 *    grammar and parses a snippet. Exit 1 on failure.
 */

/* v8 ignore start */
import { existsSync } from "node:fs";
import { join } from "node:path";

import { ParserPool } from "../src/chunking/parser-pool";

const GRAMMAR_NOT_FOUND = 'Grammar not found for language "typescript"';
const grammarsDir = process.argv[2];

const probeOutcome = await new ParserPool("/nonexistent-grammars").getParser("typescript").then(
  () => "unexpected: a parser loaded without a grammar",
  (err: unknown) => (err instanceof Error ? err.message : String(err)),
);
if (!probeOutcome.startsWith(GRAMMAR_NOT_FOUND)) {
  console.error(`FAIL: tree-sitter runtime did not initialise: ${probeOutcome.split("\n")[0]}`);
  process.exit(1);
}
console.log("tree-sitter runtime OK");

if (grammarsDir !== undefined && existsSync(join(grammarsDir, "tree-sitter-typescript.wasm"))) {
  const pool = new ParserPool(grammarsDir);
  const parser = await pool.getParser("typescript");
  const tree = parser.parse("export function probe(): number {\n  return 1;\n}\n");
  if (tree === null || tree.rootNode.childCount === 0) {
    console.error("FAIL: typescript grammar loaded but parse produced no nodes");
    process.exit(1);
  }
  console.log(`typescript grammar OK: ${pool.grammarPath("typescript")}`);
}
/* v8 ignore stop */
