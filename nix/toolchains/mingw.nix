# Cross-compiling to Windows (x86_64-pc-windows-gnu) with MinGW. The MinGW
# compiler is referenced only through the cargo variables, so it never
# replaces the host compiler. `rustTargets` is what the Rust toolchain must
# carry a std for.
{ pkgs }:
let
  mingw = pkgs.pkgsCross.mingw-msvcrt-x86_64;
in
{
  rustTargets = [ "x86_64-pc-windows-gnu" ];
  # x86_64-w64-mingw32-dlltool, for windows-sys raw-dylib.
  packages = [ mingw.buildPackages.binutils ];
  env = {
    CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = "${mingw.stdenv.cc}/bin/x86_64-w64-mingw32-cc";
    CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS = "-L native=${mingw.windows.pthreads}/lib";
  };
}
