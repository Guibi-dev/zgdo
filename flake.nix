{
  description = "ZGDO firmware for the nRF54LM20A";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    { nixpkgs, rust-overlay, ... }:
    let
      target = "thumbv8m.main-none-eabihf";
      linuxSystems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forLinux = nixpkgs.lib.genAttrs linuxSystems;
      perSystem = nixpkgs.lib.genAttrs (linuxSystems ++ [ "aarch64-darwin" ]) (
        system:
        let
          pkgs = import nixpkgs {
            inherit system;
            overlays = [ rust-overlay.overlays.default ];
          };
          inherit (pkgs) lib;
          rust = (pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml).override {
            extensions = lib.optional pkgs.stdenv.hostPlatform.isDarwin "llvm-tools";
          };
          clang = pkgs.llvmPackages.clang-unwrapped;
          nativeTools = [
            rust
            clang
            pkgs.cmake
            pkgs.gnumake
          ];
          libclang = "${pkgs.llvmPackages.libclang.lib}/lib";
          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./.cargo
              ./Cargo.toml
              ./Cargo.lock
              ./build.rs
              ./memory.x
              ./rust-toolchain.toml
              ./src
            ];
          };
          firmware = pkgs.stdenv.mkDerivation {
            pname = "zgdo";
            version = "0.1.0";
            inherit src;
            cargoDeps = pkgs.rustPlatform.fetchCargoVendor {
              inherit src;
              hash = "sha256-1FWrhLeyLALM38Oc29JGNz2vTZF0927aGHjf7VZsM/8=";
            };

            nativeBuildInputs = nativeTools ++ [ pkgs.rustPlatform.cargoSetupHook ];
            LIBCLANG_PATH = libclang;
            dontUseCmakeConfigure = true;
            dontStrip = true;

            buildPhase = ''
              runHook preBuild
              cargo build --locked --offline --target ${target}
              runHook postBuild
            '';
            installPhase = ''
              runHook preInstall
              install -Dm644 target/${target}/debug/zgdo "$out/firmware/zgdo.elf"
              runHook postInstall
            '';
          };
          runner = pkgs.writeShellApplication {
            name = "zgdo";
            text = ''
              exec ${lib.getExe' pkgs.probe-rs-tools "probe-rs"} run --chip nRF54LM20A --preverify "$@" ${firmware}/firmware/zgdo.elf
            '';
          };
        in
        {
          packages.default = firmware;
          apps.default = {
            type = "app";
            program = lib.getExe runner;
          };
          devShells.default = pkgs.mkShell {
            packages = nativeTools ++ [ pkgs.probe-rs-tools ];
            LIBCLANG_PATH = libclang;
            shellHook = ''
              export PATH="${clang}/bin:$PATH"
            '';
          };
        }
      );
    in
    {
      packages = forLinux (system: perSystem.${system}.packages);
      apps = forLinux (system: perSystem.${system}.apps);
      devShells = nixpkgs.lib.mapAttrs (_: system: system.devShells) perSystem;
    };
}
