# Slint's Skia renderer, built by skia-bindings: cmake, ninja and python drive
# the build, bindgen needs libclang, and the prebuilt Skia links against
# libstdc++.
{ pkgs }:
let
  cc = pkgs.stdenv.cc;
in
{
  nativeBuildInputs = with pkgs; [
    cmake
    ninja
    python3
    uv
    llvmPackages.libclang
  ];
  buildInputs = [ cc.cc.lib ];
  runtimeDependencies = [ cc.cc.lib ];
  env = {
    LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
    BINDGEN_EXTRA_CLANG_ARGS =
      "-isystem ${cc.cc}/include/c++/${cc.cc.version} "
      + "-isystem ${cc.cc}/include/c++/${cc.cc.version}/${pkgs.stdenv.hostPlatform.config} "
      + "-isystem ${cc.libc.dev}/include";
  };
}
