# The ariadne indexer as a Nix package: the Bun/TypeScript sources from
# indexer/ with a hoisted node_modules installed by bun2nix from
# indexer/bun.nix.generated, copied to $out/lib/ariadne-indexer, and the
# launcher $out/bin/index-codebase generated from ./index-codebase.in.
{ lib
, stdenv
, bun
, bun2nix
, autoPatchelfHook
, gitMinimal
, runtimeShell
, grammars
}:

let
  appDir = "lib/ariadne-indexer";
  isLinux = stdenv.hostPlatform.isLinux;
  # Co-located tests stay out of the package: some read fixtures from
  # ../../crates, and a result symlink must never expose tests to bun test.
  testFiles = lib.fileset.fileFilter (file: lib.hasSuffix ".test.ts" file.name) ../indexer/src;
in
stdenv.mkDerivation {
  pname = "ariadne-indexer";
  version = "0.1.0";

  # Only what the indexer needs at run time. node_modules, bin/ (the dev
  # shim), test/, every test file under src/ and the dev bun config (its
  # test preload lives in test/) stay out.
  src = lib.fileset.toSource {
    root = ../indexer;
    fileset = lib.fileset.unions [
      ../indexer/package.json
      ../indexer/bun.lock
      ../indexer/tsconfig.json
      (lib.fileset.difference ../indexer/src testFiles)
      ../indexer/scripts
    ];
  };

  nativeBuildInputs = [
    bun
    # Sets BUN_INSTALL_CACHE_DIR from bunDeps and runs bun install.
    bun2nix.hook
  ] ++ lib.optionals isLinux [ autoPatchelfHook ];

  # Linux: libgcc_s and libstdc++ for the prebuilt LanceDB addon and biome
  # binaries; autoPatchelf adds glibc itself.
  buildInputs = lib.optionals isLinux [ stdenv.cc.cc.lib ];

  # Per-package fetches generated from indexer/bun.lock (sha512 integrity).
  bunDeps = bun2nix.fetchBunDeps {
    bunNix = ../indexer/bun.nix.generated;
  };

  # bunInstallFlags replaces the hook defaults (the hook still appends
  # --ignore-scripts). hoisted: the isolated linker breaks LanceDB's prebuild
  # resolution. copyfile: clonefile and hardlink fail against the store
  # (darwin) or under fs.protected_hardlinks (Linux). --frozen-lockfile:
  # fail instead of rewriting bun.lock.
  bunInstallFlags = [ "--linker=hoisted" "--backend=copyfile" "--frozen-lockfile" ];

  # Sources run as TypeScript through bun run; nothing is compiled.
  dontUseBunBuild = true;
  dontUseBunCheck = true;

  # No dependency needs a lifecycle script: LanceDB prebuilds are separate
  # packages in the bun2nix output, and biome's install script is dev-only.
  dontRunLifecycleScripts = true;

  installPhase = ''
    runHook preInstall
    mkdir -p "$out/${appDir}" "$out/bin"
    cp -rP . "$out/${appDir}/"
    # Comment-only runtime bun config; the launcher passes it with --config.
    install -m 0444 ${./bunfig-run.toml} "$out/${appDir}/bunfig.toml"
    # The indexer only runs git rev-parse and git ls-files, so gitMinimal is enough.
    substitute ${./index-codebase.in} "$out/bin/index-codebase" \
      --subst-var-by shell ${runtimeShell} \
      --subst-var-by git ${gitMinimal} \
      --subst-var-by grammars ${grammars} \
      --subst-var-by bun ${bun}/bin/bun \
      --subst-var-by app "$out/${appDir}"
    chmod +x "$out/bin/index-codebase"
    runHook postInstall
  '';

  # darwin: no fixup at all, so the LanceDB .node keeps its system library
  # paths. Linux: fixup runs only for autoPatchelf, which points the prebuilt
  # ELF files at Nix glibc and libgcc_s (Nix glibc never searches /usr/lib).
  # Non-ELF files, static executables and foreign-architecture ELF files are
  # skipped by autoPatchelf; a same-architecture musl prebuild, if bun installs
  # one, needs libc.musl and is never loaded, so only that soname is ignored.
  dontFixup = stdenv.hostPlatform.isDarwin;
  dontStrip = true;
  dontPatchELF = true;
  dontPatchShebangs = true;
  dontCheckForBrokenSymlinks = true;
  autoPatchelfIgnoreMissingDeps = [ "libc.musl-x86_64.so.1" "libc.musl-aarch64.so.1" ];

  # Smoke-test the installed (and, on Linux, patched) tree: the tree-sitter
  # runtime initialises and the LanceDB native addon loads from the store.
  doInstallCheck = true;
  installCheckPhase = ''
    runHook preInstallCheck
    export HOME="$TMPDIR"
    export BUN_RUNTIME_TRANSPILER_CACHE_PATH=0
    cd "$out/${appDir}"
    bun scripts/check-tree-sitter-runtime.ts ${grammars} > "$TMPDIR/tree-sitter.log"
    cat "$TMPDIR/tree-sitter.log"
    grep -q "typescript grammar OK" "$TMPDIR/tree-sitter.log"
    set +e
    "$out/bin/index-codebase" --help > "$TMPDIR/help.log" 2>&1
    help_code=$?
    set -e
    cat "$TMPDIR/help.log"
    test "$help_code" -eq 2
    grep -q "unknown option --help" "$TMPDIR/help.log"
    probe_db="$TMPDIR/probe.lance"
    mkdir -p "$probe_db"
    PROBE_DB="$probe_db" bun --eval 'import("@lancedb/lancedb").then(async (lancedb) => { const db = await lancedb.connect(String(process.env.PROBE_DB)); console.log("lancedb OK", (await db.tableNames()).length); }).catch((err) => { console.error("FAIL: lancedb", err); process.exit(1); });'
    runHook postInstallCheck
  '';

  meta = {
    description = "ariadne codebase indexer (Bun/TypeScript)";
    mainProgram = "index-codebase";
    platforms = [ "aarch64-darwin" "x86_64-linux" "aarch64-linux" ];
  };
}
