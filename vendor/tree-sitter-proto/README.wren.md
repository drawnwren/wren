# Vendored protobuf grammar

This directory contains the generated parser and Rust binding from
`coder3101/tree-sitter-proto` commit `10653e6` (release `0.4.0`). It is vendored
so Wren's bundled `.proto` highlighting is available on the first frame and in
offline/Nix builds. The upstream MIT license is preserved in `LICENSE`.

The highlight query remains in `crates/wren-provider/queries/proto.scm` beside
Wren's other Neovim-compatible queries.
