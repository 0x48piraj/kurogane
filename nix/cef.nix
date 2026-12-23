{
  lib,
  stdenv,
  fetchurl,
  cef-binary,
  cefVersion,
  linkFarm,
  symlinkJoin,
  writeTextFile,
}:

let
  version = cefVersion;
  gitRevision = "ee5e2fa";
  chromiumVersion = "156.0.8078.149";

  platform =
    {
      "x86_64-linux" = "linux64";
      "aarch64-linux" = "linuxarm64";
      "armv7l-linux" = "linuxarm";

      "x86_64-darwin" = "macosx64";
      "aarch64-darwin" = "macosarm64";

      "x86_64-windows" = "windows64";
      "aarch64-windows" = "windowsarm64";
      "i686-windows" = "windows32";
    }
    .${stdenv.hostPlatform.system} or (throw "Unsupported platform: ${stdenv.hostPlatform.system}");

  # Archive SHA-1 published in the CEF build index
  sha1 =
    {
      "x86_64-linux" = "0a67d621190535e2c959dce5a8d8668cdbbf0fbd";
      "aarch64-linux" = "367ce2e0ef2e4f61068cbe95efbdff3c0a4b2a52";
      "aarch64-darwin" = "14032aaff696366d738ad54868cb7e52f4c610cb";
    }
    .${stdenv.hostPlatform.system};

  darwinHash = "sha256-DlWBNT8q+g3MUUoR5kpp47Fo2gTV6F2SuMggtphH1v0=";

  linuxSrcHashes = {
    aarch64-linux = "sha256-C4RgEVF9jnEq3Q7LK1ZCyLwj4QwIhcReyniBmljipXU=";
    x86_64-linux = "sha256-l8/AID2u9JPbcGoXcVXUX/CG9vNMbPfdqYacEfjK5mM=";
  };

  cef =
    if stdenv.hostPlatform.isDarwin then
      stdenv.mkDerivation {
        pname = "cef-binary";
        inherit version;

        src = fetchurl {
          url = "https://cef-builds.spotifycdn.com/cef_binary_${version}+g${gitRevision}+chromium-${chromiumVersion}_${platform}_minimal.tar.xz";

          hash = darwinHash;
        };

        dontConfigure = true;
        dontBuild = true;

        installPhase = ''
          cp -R . $out
        '';
      }
    else
      (cef-binary.override {
        inherit version gitRevision chromiumVersion;
        srcHashes = linuxSrcHashes;
      }).overrideAttrs
        (old: {
          src = fetchurl {
            url = "https://cef-builds.spotifycdn.com/cef_binary_${version}+g${gitRevision}+chromium-${chromiumVersion}_${platform}_minimal.tar.xz";
            hash = linuxSrcHashes.${stdenv.hostPlatform.system};
          };

          # CEF bundles ANGLE in libcef.so; patch only libraries present in the archive
          # Goes away when https://github.com/NixOS/nixpkgs/pull/571896 lands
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
  notices = linkFarm "cef-notices-${cefVersion}" (
    lib.genAttrs [ "LICENSE.txt" "CREDITS.html" ] (name: "${cef}/${name}")
  );

  archiveJson = writeTextFile {
    name = "cef-archive.json";
    destination = "/archive.json";
    text = builtins.toJSON {
      type = "minimal";
      name = "cef_binary_${cefVersion}+g${gitRevision}+chromium-${chromiumVersion}_${platform}_minimal.tar.xz";
      inherit sha1;
    };
  };
in
# Bundle the runtime, notices and build metadata
symlinkJoin {
  name = "cef-with-archive-${cefVersion}";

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
    url = "file://${cef.src}";
    inherit sha1;
  };
}
