{
  description = "VTS mouse fallback, built from source";

  # A nixos-26.11 commit; move it deliberately with `nix flake update`.
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/ff8c1669a92f2e940794464130164ea73ed8c9a6";

  outputs =
    { nixpkgs, ... }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forEachSystem = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      manifest = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package;
    in
    {
      packages = forEachSystem (pkgs: {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = manifest.name;
          inherit (manifest) version;
          src = pkgs.lib.cleanSource ./.;
          cargoLock.lockFile = ./Cargo.lock;

          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = [ pkgs.alsa-lib ];

          postInstall = ''
            install -Dm644 packaging/${manifest.name}.desktop -t $out/share/applications
            install -Dm644 assets/icon.svg $out/share/icons/hicolor/scalable/apps/${manifest.name}.svg
          '';

          # The window and GL backends load these at run time rather than linking them.
          postFixup = ''
            patchelf --add-rpath ${
              pkgs.lib.makeLibraryPath [
                pkgs.libGL
                pkgs.libxkbcommon
                pkgs.wayland
                pkgs.libx11
                pkgs.libxcursor
                pkgs.libxi
                pkgs.libxrandr
              ]
            } $out/bin/${manifest.name}
          '';

          meta = {
            inherit (manifest) description;
            license = pkgs.lib.licenses.mit;
            mainProgram = manifest.name;
            platforms = pkgs.lib.platforms.linux;
          };
        };
      });
    };
}
