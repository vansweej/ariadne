# Tree-sitter grammars for the ariadne indexer: one directory holding
# tree-sitter-<language>.wasm for every language below, extracted from the
# grammar's npm tarball (package/tree-sitter-<language>.wasm).
#
# Same versions and hashes as home-manager modules/grammars.nix, which keeps
# deploying ~/.local/share/ai-coding/grammars for the legacy ai-coding
# indexer until M6/M7. To add or bump a grammar, change it here and get the
# hash with:
#   nix-prefetch-url https://registry.npmjs.org/tree-sitter-<name>/-/tree-sitter-<name>-<version>.tgz
{ lib
, runCommand
, fetchurl
}:

let
  grammarDefs = [
    { name = "typescript"; version = "0.23.2"; sha256 = "18bqly5v0q4fpmaf9gxrkpaa57c7rdiywxax2j2mi9rhb71n7pqg"; }
    { name = "javascript"; version = "0.25.0"; sha256 = "14pvgx859jknwd9w7grd5jgrcp1nmxycmmpdm1dm5fiss0iww532"; }
    { name = "rust"; version = "0.24.0"; sha256 = "1fy5hsqbn7cvacrjfvsgyyyix79ap7kj4201xw9yq3x4kq5xlj22"; }
    { name = "c"; version = "0.24.1"; sha256 = "07j5ayvy2mi1kri58s8dhn2x5dw08cgvszy0nfhjypb6hxvcv7lf"; }
    { name = "cpp"; version = "0.23.4"; sha256 = "1g3nwwwr9zvgci2i8shv3k3hvi34qb0c74ssy7cbx9p7f0piapb1"; }
    { name = "python"; version = "0.25.0"; sha256 = "15k0s9ba8kwki4573ixz9m8cparb3srcvaylmagdf7qqm0znpdv3"; }
  ];

  tarball = { name, version, sha256 }: fetchurl {
    url = "https://registry.npmjs.org/tree-sitter-${name}/-/tree-sitter-${name}-${version}.tgz";
    inherit sha256;
  };

  extract = grammar: ''
    tar -xzf ${tarball grammar} --strip-components 1 -C "$out" "package/tree-sitter-${grammar.name}.wasm"
    test -s "$out/tree-sitter-${grammar.name}.wasm"
  '';

  attrs = {
    passthru.languages = map (grammar: grammar.name) grammarDefs;
    meta.platforms = [ "aarch64-darwin" "x86_64-linux" "aarch64-linux" ];
  };

  buildScript = ''
    mkdir -p "$out"
    ${lib.concatMapStrings extract grammarDefs}
    test "$(find "$out" -name 'tree-sitter-*.wasm' | wc -l)" -eq ${toString (builtins.length grammarDefs)}
  '';
in
runCommand "ariadne-tree-sitter-grammars" attrs buildScript
