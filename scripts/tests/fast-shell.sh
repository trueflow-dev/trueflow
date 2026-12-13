#!/usr/bin/env bash
set -eu

nix develop .#fast -c bash -eu -c '
  host=$(rustc -vV | sed -n "s/^host: //p")
  sysroot=$(rustc --print sysroot)
  for tool in cargo-clippy rustfmt; do
    test -x "$sysroot/bin/$tool"
  done
  test ! -e "$sysroot/bin/rust-analyzer"
  for target in "$sysroot"/lib/rustlib/*/lib; do
    test "$target" = "$sysroot/lib/rustlib/$host/lib"
  done
'
