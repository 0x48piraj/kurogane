{
  lib,
  stdenv,
  callPackage,
  craneLib,
  makeWrapper,
  runCommand,
  rustc,
  cargo,
  pkg-config,
  cctools,
  gitMinimal,
  mesa-demos,
  openssl,
  nss,
  nspr,
  pango,
  cairo,
  glib,
  expat,
  fontconfig,
  dbus,
  at-spi2-core,
  libGL,
  vulkan-loader,
  libxkbcommon,
  wayland,
  libX11,
  libXcomposite,
  libXcursor,
  libXdamage,
  libXext,
  libXfixes,
  libXi,
  libXrandr,
  libXrender,
  libXScrnSaver,
  libXtst,
  libxcb,
  gtk3,
  alsa-lib,
  at-spi2-atk,
  atk,
  cups,
  gdk-pixbuf,
  libva,
  libgbm,
  libvdpau,
  systemd,
  libiconv,
}:

let
  cef-binary = callPackage ./cef.nix { };

  # nixpkgs packages glxinfo inside mesa-demos beside its demo programs.
  # A copy of the one binary keeps mesa-demos out of the closure.
  glxinfo = runCommand "glxinfo" { } ''
    install -Dm755 ${mesa-demos}/bin/glxinfo $out/bin/glxinfo
  '';

  buildInputs = [
    openssl
    nss
    nspr
    pango
    cairo
    glib
    expat
    fontconfig
  ]
  ++ lib.optionals stdenv.hostPlatform.isLinux [
    dbus
    at-spi2-core
    libGL
    vulkan-loader
    libxkbcommon
    wayland
    libX11
    libXcomposite
    libXcursor
    libXdamage
    libXext
    libXfixes
    libXi
    libXrandr
    libXrender
    libXScrnSaver
    libXtst
    libxcb
    gtk3
    alsa-lib
    at-spi2-atk
    atk
    cups
    gdk-pixbuf
    libva
    libgbm
    libvdpau
    systemd
  ]
  # macOS Rust binaries link libiconv which apple-sdk omits
  ++ lib.optionals stdenv.hostPlatform.isDarwin [
    libiconv
  ];

  # macOS's own libiconv for applications to link
  # A library in the Nix store would tie their bundles to this machine
  systemLibiconv = runCommand "system-libiconv" { nativeBuildInputs = [ cctools ]; } ''
    install -Dm644 ${lib.getLib libiconv}/lib/libiconv.2.dylib $out/lib/libiconv.2.dylib
    install_name_tool -id /usr/lib/libiconv.2.dylib $out/lib/libiconv.2.dylib
    ln -s libiconv.2.dylib $out/lib/libiconv.dylib
  '';

  # Tools the installed CLI runs to build applications
  runtimeTools = [
    rustc
    cargo
    pkg-config
    stdenv.cc
  ]
  # kurogane doctor reads the GPU through glxinfo
  ++ lib.optionals stdenv.hostPlatform.isLinux [
    glxinfo
  ]
  # macOS bundles link CEF with otool and install_name_tool
  ++ lib.optionals stdenv.hostPlatform.isDarwin [
    cctools
  ];
in
craneLib.buildPackage {
  pname = "kurogane";
  inherit (craneLib.crateNameFromCargoToml { cargoToml = ../Cargo.toml; }) version;

  src = craneLib.cleanCargoSource ../.;
  cargoExtraArgs = "-p kurogane-cli";

  strictDeps = true;
  inherit buildInputs;
  nativeBuildInputs = runtimeTools ++ [ makeWrapper ];
  nativeCheckInputs = [ gitMinimal ];

  # Cargo runs outside stdenv; specifically provide its build dependencies
  # On macOS rustc otherwise targets an older macOS than Nix's Rust standard library
  # The user's git comes first; it holds their credential helpers
  postInstall = ''
    wrapProgram $out/bin/kurogane \
      --prefix LIBRARY_PATH : ${
        lib.makeLibraryPath (lib.optionals stdenv.hostPlatform.isDarwin [ systemLibiconv ] ++ buildInputs)
      } \
      --set CEF_PATH ${cef-binary} \
      --prefix PATH : ${lib.makeBinPath runtimeTools} \
      --suffix PATH : ${lib.makeBinPath [ gitMinimal ]} \
      --prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath (buildInputs ++ [ stdenv.cc.cc ])} \
      --prefix PKG_CONFIG_PATH : ${lib.makeSearchPath "lib/pkgconfig" buildInputs} \
      ${lib.optionalString stdenv.hostPlatform.isDarwin "--set-default MACOSX_DEPLOYMENT_TARGET ${stdenv.hostPlatform.darwinMinVersion}"}
  '';

  passthru = { inherit cef-binary; };

  meta = {
    description = "Composable Chromium runtime for Rust";
    longDescription = ''
      Kurogane is a Rust-native runtime built on [Chromium Embedded Framework (CEF)](https://en.wikipedia.org/wiki/Chromium_Embedded_Framework), bringing Chromium to desktop applications while giving you control over windowing, event loops and lifecycle when you need it.
    '';
    homepage = "https://github.com/0x48piraj/kurogane";
    changelog = "https://github.com/0x48piraj/kurogane/releases";
    # Mirrors the allow-list in cargo-deny
    license = with lib.licenses; [
      asl20
      llvm-exception
      bsd2
      bsd3
      isc
      mit
      zlib
      mpl20
      cc0
      ofl
      unicode-30
      bzip2
      ufl
      {
        free = true;
        shortName = "CDLA-Permissive-2.0";
      }
    ];
    sourceProvenance = [ lib.sourceTypes.fromSource ] ++ cef-binary.meta.sourceProvenance; # cef is binaryNativeCode
    maintainers = [
      {
        name = "Piyush Raj";
        email = "hello@piyushraj.org";
        github = "0x48piraj";
        githubId = 5800726;
      }
      {
        name = "Romana";
        email = "science.zip@protonmail.com";
        github = "R0M-A";
        githubId = 86451288;
      }
    ];
    inherit (cef-binary.meta) platforms;
    mainProgram = "kurogane";
  };
}
