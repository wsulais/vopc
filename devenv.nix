{ pkgs, ... }: {
  languages.rust = {
    enable = true;
    channel = "stable";
  };

  packages = [
    # PDAL supplies the COPC baseline the VOPC benchmark measures against, and
    # is the only way to build a COPC from a flat LAZ tile without writing an
    # octree builder first. `pdal info` also serves as the cross-check on
    # tools/las-header.py, which parses the header by hand.
    pkgs.pdal

    pkgs.cargo-deny # dependency licence + advisory gate
    pkgs.reuse      # SPDX/REUSE conformance
    pkgs.jq
    pkgs.hyperfine  # benchmark timing harness

    # gungraun drives Valgrind's callgrind to count instructions deterministically,
    # which is how the harness separates decode cost from IO cost. Without it,
    # `cargo bench --features callgrind` cannot run.
    pkgs.valgrind

    # `custom-labels`, pulled in transitively by vortex's tracing stack, runs bindgen
    # in its build script and therefore needs libclang at build time.
    pkgs.llvmPackages.libclang
    pkgs.clang
  ];

  env.LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";

  # govctl is not packaged in nixpkgs. It is built from source at
  # ~/Documents/code/rust/govctl and invoked by absolute path, or put on PATH by
  # the caller. Recorded here so the omission reads as deliberate.
}
