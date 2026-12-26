# Zigbee OTA Updates

ZGDO can receive firmware updates over Zigbee using MCUboot.
The first installation requires a USB debug connection.
Later updates can be sent by an OTA server such as ZHA.

The OTA firmware and bootloader use a different memory layout from the standalone firmware built with `cargo build --release`.
Once MCUboot is installed, use the OTA build command below for subsequent updates.

## First installation

You need Nix and probe-rs.
Run the following command from the ZGDO repository root:

```sh
nix run .#ota
```

The version is read from `Cargo.toml`.
The first run downloads nRF Connect SDK v3.3.0 into `target/ota-ncs` and builds MCUboot automatically.
It also builds the firmware and writes `target/ota-0.1.0/zgdo-factory.hex`, the OTA image, and its index.
Later runs reuse the downloaded workspace and rebuild MCUboot.

Select the intended probe and flash the factory image.
Omit `--probe` if only one probe is connected.

```sh
probe-rs list
probe-rs download --chip nRF54LM20A --probe <probe-id> --binary-format hex \
  --verify --reset target/ota-0.1.0/zgdo-factory.hex
```

The factory image writes the bootloader and primary firmware slot.
The garage and Zigbee journals keep their existing addresses.
Avoid a full-chip erase when migrating an existing installation.

The configured MCUboot checks the image's SHA-256 hash.
The images are unsigned, so this check does not authenticate the publisher.
An existing bootloader configured to require signatures must be replaced with this configuration before it can start these images.

## Build an update

Increase the package version in `Cargo.toml` above the version installed on the device, then run the OTA command from the repository root:

```sh
nix run .#ota
```

The output directory `target/ota-0.1.0/` contains:

- `zgdo-0.1.0.ota`, the Zigbee OTA image.
- `index.json`, the matching local provider index for zigpy.
- `zgdo.elf`, `zgdo.bin`, and `zgdo.mcuboot.bin`, the build and MCUboot images.

## Serve the update with ZHA

Copy `index.json` and `zgdo-0.1.0.ota` together to a directory accessible to Home Assistant.
For example, with both files in `/config/zgdo-ota`, add this to Home Assistant's configuration:

```yaml
zha:
  zigpy_config:
    ota:
      extra_providers:
        - type: zigpy_local
          index_file: /config/zgdo-ota/index.json
```

ZHA serves the image over Zigbee.
The manufacturer code `0xfff1` and image type `0x5a47` identify this private distribution.
See the [zigpy OTA configuration guide](https://github.com/zigpy/zigpy/wiki/OTA-Configuration) for provider configuration details.

## Installation and rollback

ZGDO downloads the image into its secondary slot.
After the OTA server allows installation, it waits for a recent opener status showing the door is at rest and for pending door commands to finish.
It then reboots into the new image as a trial.

The trial firmware confirms itself after it has joined Zigbee and received a fresh idle status from the opener.
If it does not become ready, it reboots and MCUboot restores the previous image.
For details, see the [MCUboot design documentation](https://docs.mcuboot.com/design.html).
