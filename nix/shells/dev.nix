# The development shell: the toolchains, dependency sets and tools a developer
# works with, listed for `mkShell`.
{
  lib,
  mkShell,
  just,
  rust,
  mingw,
  deps,
  tools,
}:
let
  buildInputs = deps.linux.buildInputs ++ deps.skia.buildInputs;
in
mkShell (
  {
    nativeBuildInputs =
      rust.packages
      ++ mingw.packages
      ++ deps.linux.nativeBuildInputs
      ++ deps.skia.nativeBuildInputs
      ++ deps.omniput.nativeBuildInputs
      ++ tools.tomet.packages
      ++ tools.rust.packages
      ++ tools.slint.packages
      ++ tools.gpu.packages
      ++ [ just ];
    inherit buildInputs;

    # The shell builds unoptimised C code, which _FORTIFY_SOURCE rejects.
    hardeningDisable = [ "fortify" ];

    PKG_CONFIG_PATH = lib.makeSearchPathOutput "dev" "lib/pkgconfig" buildInputs;
    LD_LIBRARY_PATH = lib.concatStringsSep ":" (
      [
        (lib.makeLibraryPath (
          lib.unique (
            deps.linux.runtimeDependencies ++ deps.slint.runtimeDependencies ++ deps.skia.runtimeDependencies
          )
        ))
      ]
      ++ deps.linux.libraryPath
    );

    shellHook = ''
      echo "🍙 Origiri dev shell (Rust + Slint + Tomet)"
    '';
  }
  // mingw.env
  // deps.skia.env
  // tools.gpu.env
)
