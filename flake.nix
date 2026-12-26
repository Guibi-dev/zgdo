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
            extensions = [ "llvm-tools" ];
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
          otaRunner = pkgs.writeShellApplication {
            name = "zgdo-ota";
            runtimeInputs = nativeTools ++ [
              pkgs.mcuboot-imgtool
              pkgs.openssl
              pkgs.xxd
              pkgs.jq
              pkgs.srecord
              pkgs.stdenv.cc
              pkgs.git
              pkgs.ninja
              pkgs.dtc
              pkgs.gcc-arm-embedded
              (pkgs.python3.withPackages (ps: with ps; [
                west pyelftools pyyaml packaging pykwalify jsonschema
                psutil anytree cbor2 intelhex cryptography pyserial setuptools
              ]))
            ];
            text = ''
              if [ ! -f Cargo.toml ] || [ ! -f ota/mcuboot.conf ]; then
                echo "Run this command from the ZGDO repository root." >&2
                exit 1
              fi
              version=$(cargo metadata --locked --offline --no-deps --format-version 1 | jq -er '.packages[] | select(.name == "zgdo") | .version')
              if [ "$#" -gt 0 ] && [ "$1" != --bootloader ]; then
                version=$1
                shift
              fi
              if [[ ! $version =~ ^([0-9]{1,3})\.([0-9]{1,3})\.([0-9]{1,5})$ ]]; then
                echo "Invalid version." >&2
                exit 2
              fi
              major=$((10#''${BASH_REMATCH[1]}))
              minor=$((10#''${BASH_REMATCH[2]}))
              patch=$((10#''${BASH_REMATCH[3]}))
              number=$((major * 16777216 + minor * 65536 + patch))
              if ((major > 255 || minor > 255 || patch > 65535 || number == 0 || number == 4294967295)); then
                echo "Invalid version." >&2
                exit 2
              fi
              bootloader=
              if [ "$#" -gt 0 ]; then
                if [ "$#" -ne 2 ] || [ "$1" != --bootloader ] || [ ! -f "$2" ]; then
                  echo "Expected --bootloader PATH." >&2
                  exit 2
                fi
                bootloader=$2
                outside=$(srec_cat "$bootloader" -Intel -exclude 0x0 0x10000 -o - -Binary | wc -c | tr -d ' ')
                start=$(srec_cat "$bootloader" -Intel -crop 0x0 0x1 -o - -Binary | wc -c | tr -d ' ')
                if [ "$outside" -ne 0 ] || [ "$start" -ne 1 ]; then
                  echo "Bootloader HEX must occupy only the boot partition and start at zero." >&2
                  exit 1
                fi
              fi
              if [ -z "$bootloader" ]; then
                workspace="$PWD/target/ota-ncs"
                project_root=$PWD
                if [ ! -f "$workspace/.west/config" ]; then
                  mkdir -p "$PWD/target"
                  west init -m https://github.com/nrfconnect/sdk-nrf --mr v3.3.0 "$workspace"
                fi
                (
                  cd "$workspace"
                  west config -- manifest.project-filter '-.*,+zephyr,+mcuboot,+mbedtls,+oberon-psa-crypto,+nrfxlib,+cmsis,+cmsis_6,+hal_nordic'
                  west update --narrow --fetch-opt=--depth=1
                  export ZEPHYR_TOOLCHAIN_VARIANT=gnuarmemb
                  export GNUARMEMB_TOOLCHAIN_PATH="${pkgs.gcc-arm-embedded}"
                  west build --no-sysbuild -p always -b nrf54lm20dk/nrf54lm20a/cpuapp \
                    -d "$workspace/build-zgdo-boot" bootloader/mcuboot/boot/zephyr -- \
                    -DDTC_OVERLAY_FILE="$project_root/ota/partitions.overlay" \
                    -DCONF_FILE="$project_root/ota/mcuboot.conf"
                )
                bootloader="$workspace/build-zgdo-boot/zephyr/zephyr.hex"
              fi
              export LIBCLANG_PATH="${libclang}"
              ${lib.optionalString pkgs.stdenv.hostPlatform.isDarwin "export LIBRARY_PATH=${pkgs.libiconv}/lib"}
              rust_sysroot=$(rustc --print sysroot)
              export PATH="${clang}/bin:$rust_sysroot/lib/rustlib/${pkgs.stdenv.hostPlatform.rust.rustcTarget}/bin:$PATH"
              export CARGO_TARGET_DIR="''${CARGO_TARGET_DIR:-$PWD/target/ota}"
              export ZGDO_OTA_VERSION=$number
              export CARGO_ENCODED_RUSTFLAGS=$'-C\x1flink-arg=-Tlink.x\x1f-C\x1flink-arg=-Tdefmt.x\x1f-L\x1f.'
              cargo build --locked --release --target ${target}
              output="target/ota-$version"
              mkdir -p "$output"
              cp "$CARGO_TARGET_DIR/${target}/release/zgdo" "$output/zgdo.elf"
              llvm-objcopy -O binary "$output/zgdo.elf" "$output/zgdo.bin"
              vector=$(xxd -p -s 4 -l 4 "$output/zgdo.bin")
              if [ "''${#vector}" -ne 8 ]; then
                echo "Missing reset vector." >&2
                exit 1
              fi
              reset=$((16#''${vector:6:2}''${vector:4:2}''${vector:2:2}''${vector:0:2}))
              if (( (reset & 1) == 0 || reset < 0x10800 || reset >= 0xf5000 )); then
                echo "Incorrect firmware link address." >&2
                exit 1
              fi
              imgtool sign --version "$version" --align 16 --max-align 16 \
                --header-size 0x800 --slot-size 0xe4000 --max-sectors 232 \
                --pad-header "$output/zgdo.bin" "$output/zgdo.mcuboot.bin"
              payload=$(wc -c < "$output/zgdo.mcuboot.bin" | tr -d ' ')
              if ((payload > 0xe0000)); then
                echo "Image is too large." >&2
                exit 1
              fi
              size=$((payload + 62))
              little_endian() {
                local value=$1 bytes=$2 i
                for ((i = 0; i < bytes; i++)); do
                  printf '%02x' "$(( (value >> (8 * i)) & 255 ))"
                done
              }
              ota="$output/zgdo-$version.ota"
              {
                printf '1ef1ee0b000138000000f1ff475a'
                little_endian "$number" 4
                printf '0200'
                printf 'ZGDO nRF54LM20A' | xxd -p | tr -d '\n'
                printf '%034d' 0
                little_endian "$size" 4
                printf '0000'
                little_endian "$payload" 4
              } | xxd -r -p > "$ota"
              cat "$output/zgdo.mcuboot.bin" >> "$ota"
              checksum=$(openssl dgst -sha3-256 -r "$ota")
              checksum="''${checksum%% *}"
              jq -n --arg path "zgdo-$version.ota" --arg checksum "sha3-256:$checksum" \
                --argjson version "$number" --argjson size "$size" \
                '{firmwares: [{path: $path, file_version: $version, file_size: $size, image_type: 23111, manufacturer_id: 65521, model_names: ["ZGDO"], manufacturer_names: ["Guibi-dev"], checksum: $checksum}]}' > "$output/index.json"
              if [ -n "$bootloader" ]; then
                srec_cat "$bootloader" -Intel "$output/zgdo.mcuboot.bin" -Binary -offset 0x10000 \
                  -o "$output/zgdo-factory.hex" -Intel
              fi
              echo "OTA image and index written to $output"
            '';
          };
        in
        {
          packages.default = firmware;
          apps.default = {
            type = "app";
            program = lib.getExe runner;
          };
          apps.ota = {
            type = "app";
            program = lib.getExe otaRunner;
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
      apps = nixpkgs.lib.mapAttrs (_: system: system.apps) perSystem;
      devShells = nixpkgs.lib.mapAttrs (_: system: system.devShells) perSystem;
    };
}
