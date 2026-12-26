# Zigbee Garage Door Opener

ZGDO is open-source Rust firmware for controlling a Chamberlain Security+ 2.0 garage door opener over Zigbee.
It runs on a nRF54LM20A and communicates with the opener through its wired wall-control bus.
Control stays fully local and requires no myQ account.

With continuous power, ZGDO also acts as a Zigbee router and relays traffic for other devices.

## Features

- Open, close, and stop the door.
- Report its position and movement.
- Set an intermediate position after the firmware learns the door's travel time.
- Control the opener light and lock.
- Report motion, obstruction, and the opening count.
- Receive state changes from the opener, including changes made at the wall control.

## Supported Hardware

- Seeed Studio XIAO nRF54LM20A, powered over USB.
- Chamberlain Security+ 2.0 opener with a round yellow learn button.
- A ratgdo-compatible wall-bus interface with a 3.3 V logic side.
- A Zigbee coordinator and a USB debug connection for programming the XIAO.

## Wiring & Safety

Disconnect the opener from mains power and its backup battery, if fitted, before wiring.
Simply connect to the ports on the garage door opener, while keeping the original wall control and safety sensors connected.
See the [interface circuit](https://github.com/Kaldek/rat-ratgdo#you-are-expected-to-know-how-to-create-the-described-circuit-using-your-own-prototyping-skills--that-is-this-project-is-for-people-who-can-solder-well-and-know-how-to-read-schematics) and [Security+ 2.0 wiring diagrams](https://ratcloud.llc/pages/wiring).

| XIAO pin     | Connection                                                                                        |
| ------------ | ------------------------------------------------------------------------------------------------- |
| D6 (`P1_08`) | TX. Connect to the gate of the AO3400A and to the common ground.                                  |
| D7 (`P1_09`) | RX. Connect to the drain of the 2N7000.                                                           |
| D4 (`P1_03`) | Optional conditioned obstruction input. It is high at idle and pulses low when the beam is clear. |
| GND          | Common ground with the opener's white terminal and both MOSFET sources.                           |

Make sure to **never** wire the nRF directly to the garage door opener's red wire.
It is 12V and it will fry your board.
The reference interface uses an AO3400A for TX, a 2N7000 for RX, and three 10 kΩ resistors.
Without D4, the firmware reads obstruction status from the wall bus.

## Building & Flashing

From the repository root, enter the Nix development shell and build the release firmware.

```sh
nix develop
cargo run --release --locked
```

For a build that supports Zigbee firmware updates, follow the [OTA setup guide](ota/README.md).

## Pairing

A ZGDO without a saved Zigbee network enters pairing mode at startup.
To pair, start looking for new Zigbee devices, then power on the ZGDO.
The onboard LED will blink slowly while it searches and tries to connect.
If the search ends before it joins, briefly press the board button while your coordinator is searching.

After a normal power cycle, an already paired ZGDO reconnects to its saved network.
To pair it again, remove the ZGDO through the current coordinator while the board is powered and reachable.
Wait for it to leave, start searching for devices on the intended coordinator, then power-cycle the ZGDO.

## Using ZGDO

The Zigbee controller can issue open, close, and stop commands and display the door's reported state.
Closing requires a recent opener status and a clear safety beam.
To reverse the door, send Stop and wait for the opener to confirm before sending the new direction.

After observing a full run in the requested direction, ZGDO uses the learned travel time to estimate intermediate positions.
Position is an estimate based on travel time, and will vary slightly from run to run.
The opener's reports confirm the light and lock state after a command.

Before using remote control, check operation on site, including stopping and refusing to close with the safety beam interrupted.

## Troubleshooting

| Symptom                                                | What to check                                                                                                    |
| ------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------- |
| The device does not join                               | Open joining on the coordinator and move the XIAO closer. The RTT log reports a successful join as `Joined PAN`. |
| RTT stays at `Waiting for Security+ 2.0 opener status` | Verify the common ground, the conditioned RX path, and the interface wiring.                                     |
| Close is rejected                                      | Check that the opener is reporting a recent state and that the safety beam is clear.                             |
| Intermediate positions are inaccurate                  | Allow a complete run in the direction being tested so the firmware can learn its duration.                       |

## Development & Contributing

Run the host tests and check formatting before submitting a change.

```sh
cargo test-host
cargo fmt --check
cargo build --locked --release
```

The host tests cover Security+ framing, sampled receive data, and door-control rules.
Hardware behavior requires bench testing.
For bug reports, include the opener model, board revision, Zigbee coordinator, steps to reproduce, and relevant RTT output with sensitive information removed.

The firmware entry point is [`src/main.rs`](src/main.rs).
Board and interrupt setup lives in [`src/board/`](src/board/), the wall bus and door logic in [`src/garage/`](src/garage/), and the Zigbee integration in [`src/zigbee/`](src/zigbee/).
The bus uses EasyDMA to capture RX through SPIM20 and PWM20 for TX. The radio uses GRTC CC3–CC5, MPSL uses CC7–CC11, and the Embassy time driver uses CC1.

## Acknowledgements & Credits

- [ratgdo](https://github.com/ratgdo) and [rat-ratgdo](https://github.com/Kaldek/rat-ratgdo)
  for the wall-bus interface reference and documentation.
- [Clayton Smith and the secplus project](https://github.com/argilo/secplus)
  for publishing captured Security+ frames used to check the wire codec.
- [Panweave](https://crates.io/crates/panweave) for the Zigbee stack,
  [Embassy](https://github.com/embassy-rs/embassy) for the embedded runtime and HAL,
  and [Nordic Semiconductor](https://github.com/nrfconnect/sdk-nrfxlib) for its radio libraries.
