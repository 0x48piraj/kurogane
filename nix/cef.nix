{
  lib,
  stdenv,
  fetchurl,
  cef-binary,
  linkFarm,
  symlinkJoin,
  writeTextDir,
}:

let
  version = "156.0.35";
  gitRevision = "ee5e2fa";
  chromiumVersion = "156.0.8078.149";

  # SHA-1 values come from the CEF build index
  archives = {
    x86_64-linux = {
      platform = "linux64";
      sha1 = "0a67d621190535e2c959dce5a8d8668cdbbf0fbd";
      hash = "sha256-l8/AID2u9JPbcGoXcVXUX/CG9vNMbPfdqYacEfjK5mM=";
    };
    aarch64-linux = {
      platform = "linuxarm64";
      sha1 = "367ce2e0ef2e4f61068cbe95efbdff3c0a4b2a52";
      hash = "sha256-C4RgEVF9jnEq3Q7LK1ZCyLwj4QwIhcReyniBmljipXU=";
    };
    aarch64-darwin = {
      platform = "macosarm64";
      sha1 = "14032aaff696366d738ad54868cb7e52f4c610cb";
      hash = "sha256-DlWBNT8q+g3MUUoR5kpp47Fo2gTV6F2SuMggtphH1v0=";
    };
  };

  inherit (stdenv.hostPlatform) system;
  archive = archives.${system} or (throw "nix/cef.nix pins no CEF archive for ${system}");
  archiveName = "cef_binary_${version}+g${gitRevision}+chromium-${chromiumVersion}_${archive.platform}_minimal.tar.xz";

  src = fetchurl {
    url = "https://cef-builds.spotifycdn.com/${archiveName}";
    inherit (archive) hash;
  };

  cef =
    if stdenv.hostPlatform.isDarwin then
      stdenv.mkDerivation {
        pname = "cef-binary";
        inherit version src;

        dontConfigure = true;
        dontBuild = true;

        installPhase = ''
          cp -R . $out
        '';
      }
    else
      (cef-binary.override { inherit version gitRevision chromiumVersion; }).overrideAttrs (old: {
        inherit src;

        # CEF bundles ANGLE in libcef.so; patch only libraries present in the archive
        # Goes away when nixos-unstable has https://github.com/NixOS/nixpkgs/pull/571896
        installPhase = lib.concatMapStringsSep "\n" (
          line:
          let
            name = lib.findFirst (name: lib.hasInfix "/${name}" line) null [
              "libEGL.so"
              "libGLESv2.so"
            ];
          in
          if name != null && lib.hasPrefix "patchelf" (lib.trim line) then
            "[ ! -e ${old.passthru.buildType}/${name} ] || ${line}"
          else
            line
        ) (lib.splitString "\n" old.installPhase);
      });

  # CEF's license and credits which every bundle carries
  notices = linkFarm "cef-notices-${version}" (
    lib.genAttrs [ "LICENSE.txt" "CREDITS.html" ] (name: "${cef}/${name}")
  );

  archiveJson = writeTextDir "archive.json" (
    builtins.toJSON {
      type = "minimal";
      name = archiveName;
      inherit (archive) sha1;
    }
  );
in
# Bundle the runtime, notices and build metadata
symlinkJoin {
  pname = "cef-with-archive";
  inherit version;

  paths = [
    "${cef}/Release"
  ]
  ++ lib.optional (!stdenv.hostPlatform.isDarwin) "${cef}/Resources"
  ++ [
    notices
    archiveJson
  ];

  # Verifies the pinned archive against its declared SHA-1
  passthru.tests.cef-archive-sha1 = fetchurl {
    name = "cef-archive-sha1";
    url = "file://${src}";
    inherit (archive) sha1;
  };

  meta = {
    inherit (cef-binary.meta)
      description
      homepage
      license
      sourceProvenance
      ;
    platforms = builtins.attrNames archives;
  };
}
