use core::future::pending;
use core::sync::atomic::Ordering;

use embassy_futures::select::{Either4, select4};
use embassy_nrf::cracen::Cracen;
use embassy_nrf::mode::Blocking;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Instant, Timer};
use nrf_802154::{Error, MAX_PSDU_SIZE, Radio, TxError};
use panweave::Event;
use panweave::aps::Destination;
use panweave::codec::{Encode, Writer};
use panweave::mac::radio::{RadioError, RxMetadata, TxOptions, TxResult};
use panweave::mac::service::MacAction;
use panweave::runtime::{RestoreDetail, Restored, StackEvent};
use panweave::types::time::Instant as StackInstant;
use panweave::types::{Channel, ProfileId};
use panweave::zcl::clusters::{door_lock, identify, io, on_off, window_covering};
use panweave::zcl::frame::Direction;
use panweave::zcl::global::{AttributeValue, command as global_command};
use panweave::zcl::{Role, Value};

use crate::board::status_led;
use crate::garage::controller::{
    DoorState, GARAGE_READY, GARAGE_STATUS, GarageCommand, GarageSnapshot, queue_command,
};

use crate::garage::target::{DoorFeedback, DoorRequest};

use crate::storage::ZigbeeStorage;
use crate::zigbee::config::{self, COVER, GarageNode, LIGHT};

pub static BUTTON_PRESSED: Signal<CriticalSectionRawMutex, ()> = Signal::new();

fn now() -> StackInstant {
    StackInstant::from_millis(Instant::now().as_millis())
}

pub async fn run(
    mut radio: Radio<'_>,
    cracen: Cracen<'static, Blocking>,
    storage: ZigbeeStorage,
    #[cfg(zgdo_ota)] mut ota: crate::ota::Ota,
) -> ! {
    let mut node = config::build(cracen, storage);
    node.poll(now());
    match node.initialize().expect("restore Zigbee state") {
        Restored::OnNetwork => defmt::info!("Resuming the saved Zigbee network"),
        Restored::FactoryNew => match node.stack.restore_detail() {
            RestoreDetail::Empty | RestoreDetail::Incomplete => {
                node.steer().expect("start Zigbee network steering");
            }
            detail => panic!("cannot restore Zigbee state: {detail:?}"),
        },
    }
    radio.set_rx_when_idle(true);
    defmt::info!("Zigbee radio ready");
    let mut frame = [0; MAX_PSDU_SIZE];
    let mut channel = Channel::new_2_4ghz(radio.channel()).expect("2.4 GHz radio channel");
    let mut channel_since = radio.now_us();
    let mut light = None;
    let mut pending_light = None;
    let mut light_request = 0u32;
    let mut door_feedback = DoorFeedback::default();
    let mut led_mode = status_led::Mode::Off;

    loop {
        node.poll(now());
        #[cfg(zgdo_ota)]
        ota.poll(&mut node, now());
        while let Some(event) = node.next_event() {
            match event {
                #[cfg(zgdo_ota)]
                Event::Stack(StackEvent::ZclCommand(frame) | StackEvent::ZclResponse(frame)) => {
                    ota.receive(&mut node, frame, now());
                }
                Event::Stack(StackEvent::OnOff {
                    endpoint: LIGHT,
                    on,
                }) => {
                    light_request = light_request.wrapping_add(1);
                    if queue_command(GarageCommand::SetLight(on, Some(light_request))) {
                        pending_light = Some((light_request, on));
                    }
                    // Panweave has already applied the command. Undo it if the queue rejected it.
                    set_light_attribute(&mut node, pending_light.map(|(_, on)| on).or(light));
                }
                Event::Stack(StackEvent::WindowCovering {
                    endpoint: COVER,
                    command,
                }) => {
                    if !cover_command(command).is_some_and(queue_command) {
                        report_door_position(&mut node, door_feedback.position);
                    }
                }
                Event::Stack(StackEvent::DoorLock {
                    endpoint: COVER,
                    action,
                    ..
                }) => {
                    queue_command(GarageCommand::SetLockout(action == door_lock::Action::Lock));
                }
                Event::Stack(StackEvent::Joined { short, pan_id, .. }) => {
                    defmt::info!("Joined PAN {=u16:x} as {=u16:x}", pan_id.0, short.0);
                }
                Event::Stack(StackEvent::JoinFailed(status)) => {
                    defmt::debug!("Zigbee join attempt: {:?}", defmt::Debug2Format(&status));
                }
                Event::Stack(StackEvent::LinkKeyUpdateFailed) => {
                    defmt::debug!("Trust Center link-key update failed");
                }
                Event::Stack(StackEvent::Left { .. }) => defmt::info!("Left the Zigbee network"),
                Event::Commissioning(outcome) => {
                    defmt::info!("Commissioning: {:?}", defmt::Debug2Format(&outcome));
                    defmt::debug!(
                        "Radio counters: {:?}",
                        defmt::Debug2Format(&nrf_802154::rx_stats())
                    );
                }
                Event::Stack(StackEvent::PersistenceFailed { kind, error }) => {
                    defmt::warn!(
                        "Zigbee storage {:?}: {:?}",
                        defmt::Debug2Format(&kind),
                        defmt::Debug2Format(&error)
                    );
                }
                _ => {}
            }
        }

        let mode = led_status(&node);
        if mode != led_mode {
            led_mode = mode;
            status_led::MODE.signal(mode);
            defmt::info!("Zigbee LED: {:?}", mode);
        }

        if let Some(action) = node.next_radio_action() {
            match action {
                MacAction::Configure(config) => {
                    assert!(!config.pan_coordinator && config.rx_on_when_idle);
                    radio.set_pan_id(Some(config.pan_id.0));
                    radio.set_short_addr(Some(config.short_address.0));
                    radio.set_ext_addr(Some(config.extended_address.0));
                    radio.set_promiscuous(config.promiscuous);
                }
                MacAction::SetChannel {
                    page,
                    channel: next,
                } => {
                    assert!(page.0 == 0 && next.is_2_4ghz());
                    if next != channel {
                        radio.set_channel(next.raw());
                        channel = next;
                        channel_since = radio.now_us();
                    }
                }
                MacAction::Transmit { frame, options, .. } => {
                    let result = transmit(&mut radio, &frame, options).await;
                    // Poll the clock before the completion starts any response timer.
                    node.poll(now());
                    node.on_tx_complete(result);
                }
                MacAction::SetPending { short, extended } => {
                    // Keep ACKs advertising pending data while rebuilding the list or if it fills.
                    radio.set_src_match_enabled(false);
                    radio.clear_pending();
                    let fits = short
                        .iter()
                        .all(|addr| radio.set_pending_short(addr.0, true))
                        && extended
                            .iter()
                            .all(|addr| radio.set_pending_ext(addr.0, true));
                    radio.set_src_match_enabled(fits);
                }
                MacAction::EnergyDetect { .. } => {
                    // Steering uses active beacon scans. For a management energy
                    // scan, treat unsampled channels as busy to complete the request.
                    defmt::warn!("Energy measurement unavailable");
                    node.on_energy_result(u8::MAX);
                }
            }
            continue;
        }

        let deadline = async {
            let at = node.next_deadline();
            #[cfg(zgdo_ota)]
            let at = Some(at.map_or(ota.deadline(), |at| at.min(ota.deadline())));
            match at {
                Some(at) => Timer::at(Instant::from_millis(at.as_millis())).await,
                None => pending().await,
            }
        };
        // Dropping the RX future leaves the Nordic receive queue intact.
        let wake = select4(
            GARAGE_STATUS.wait(),
            BUTTON_PRESSED.wait(),
            radio.receive(&mut frame),
            deadline,
        )
        .await;
        node.poll(now());
        match wake {
            Either4::First(status) => {
                light = status.wall_light.or(status.light);
                if pending_light.is_some_and(|(request, _)| status.light_result == Some(request)) {
                    pending_light = None;
                }
                set_light_attribute(&mut node, pending_light.map(|(_, on)| on).or(light));
                publish_status(&mut node, status);
                report_door_position(
                    &mut node,
                    door_feedback.observe(status.position, status.door_failures),
                );
                config::set_ready(&mut node, GARAGE_READY.load(Ordering::Acquire));
            }
            Either4::Second(()) if node.stack.is_operating() => {
                queue_command(GarageCommand::Door(DoorRequest::Toggle));
            }
            Either4::Second(()) => config::retry_join(&mut node),
            Either4::Fourth(()) => {}
            Either4::Third(Ok(rx)) => {
                // Nordic can queue frames across a retune. Do not attribute
                // a frame from the previous channel to the current one.
                if rx.time.is_some_and(|received| received < channel_since) {
                    continue;
                }
                config::set_ready(&mut node, GARAGE_READY.load(Ordering::Acquire));
                node.on_radio_frame(
                    &frame[..usize::from(rx.len)],
                    RxMetadata {
                        lqi: rx.lqi.unwrap_or_default(),
                        rssi_dbm: rx.power,
                        timestamp_us: rx.time,
                        channel: Some(channel),
                        ..Default::default()
                    },
                );
            }
            Either4::Third(Err(error)) => {
                defmt::warn!("Radio receive: {:?}", defmt::Debug2Format(&error));
                Timer::after_millis(1).await;
            }
        }
    }
}

fn led_status(node: &GarageNode) -> status_led::Mode {
    use status_led::Mode;

    let identifying = [COVER, LIGHT].into_iter().any(|endpoint| {
        node.stack
            .zcl
            .cluster(endpoint, identify::ID, Role::Server)
            .is_some_and(|cluster| identify::identify_time(cluster) > 0)
    });
    if identifying {
        Mode::Identify
    } else if node.bdb.is_busy() && !node.bdb.is_on_network() {
        Mode::Pairing
    } else if node.bdb.is_busy() {
        Mode::Connecting
    } else {
        Mode::Off
    }
}

fn cover_command(command: window_covering::Command) -> Option<GarageCommand> {
    use window_covering::Command;

    let request = match command {
        Command::Open | Command::LiftPercentage(0) | Command::LiftValue(0) => DoorRequest::Open,
        Command::Close | Command::LiftPercentage(100) | Command::LiftValue(u16::MAX) => {
            DoorRequest::Close
        }
        Command::Stop => DoorRequest::Stop,
        Command::LiftPercentage(percent @ 1..=99) => DoorRequest::Position(100 - percent),
        Command::LiftValue(value) => {
            let span = u32::from(u16::MAX);
            let closed = (u32::from(value) * 100 + span / 2) / span;
            DoorRequest::Position(100 - closed.clamp(1, 99) as u8)
        }
        _ => return None,
    };
    Some(GarageCommand::Door(request))
}

fn set_light_attribute(node: &mut GarageNode, light: Option<bool>) {
    let cluster = node
        .stack
        .zcl
        .cluster_mut(LIGHT, on_off::ID, Role::Server)
        .expect("Garage On/Off server");
    cluster.set(on_off::ON_OFF.id, &panweave::zcl::Value::Bool(light));
}

fn report_door_position(node: &mut GarageNode, position: Option<u8>) {
    let Some(open) = position else { return };
    let mut bytes = [0; 4];
    let mut writer = Writer::new(&mut bytes);
    let record = AttributeValue {
        id: window_covering::CURRENT_POSITION_LIFT_PERCENTAGE.id,
        value: Value::Uint {
            width: 1,
            value: u64::from(100 - open.min(100)),
        },
    };
    // ZHA needs a fresh report after failure, even when the position is unchanged.
    if record.encode(&mut writer).is_ok()
        && node
            .stack
            .zcl
            .send_global(
                Destination::Bound,
                ProfileId::HOME_AUTOMATION,
                window_covering::ID,
                COVER,
                global_command::REPORT_ATTRIBUTES,
                Direction::ToClient,
                None,
                &bytes,
            )
            .is_err()
    {
        defmt::warn!("Could not report garage position after command failure");
    }
}

fn publish_status(node: &mut GarageNode, status: GarageSnapshot) {
    let zcl = &mut node.stack.zcl;
    let cover = zcl
        .cluster_mut(COVER, window_covering::ID, Role::Server)
        .expect("Window Covering server");
    // ZHA interprets a reported 0xff position as a negative percentage.
    if let Some(open) = status.position {
        let closed = 100 - open.min(100);
        cover.set_u16(
            window_covering::CURRENT_POSITION_LIFT.id,
            window_covering::position(0, u16::MAX, closed),
        );
        cover.set_u8(window_covering::CURRENT_POSITION_LIFT_PERCENTAGE.id, closed);
    }
    if let Some(count) = status.openings {
        cover.set_u16(window_covering::NUMBER_OF_ACTUATIONS_LIFT.id, count);
    }
    let lock = zcl
        .cluster_mut(COVER, door_lock::ID, Role::Server)
        .expect("Door Lock server");
    door_lock::set_lock_state(
        lock,
        match status.lockout {
            Some(true) => door_lock::lock_state::LOCKED,
            Some(false) => door_lock::lock_state::UNLOCKED,
            None => door_lock::lock_state::UNDEFINED,
        },
    );
    door_lock::set_door_state(
        lock,
        match status.door {
            Some(DoorState::Open) => door_lock::door_state::OPEN,
            Some(DoorState::Closed) => door_lock::door_state::CLOSED,
            _ => door_lock::door_state::UNDEFINED,
        },
    );
    let obstruction = zcl
        .cluster_mut(COVER, io::Kind::BinaryInput.id(), Role::Server)
        .expect("Garage obstruction input server");
    config::set_obstruction(obstruction, status.obstructed);
    if let Some(value) = status.motion {
        let sensor = zcl
            .cluster_mut(LIGHT, io::Kind::BinaryInput.id(), Role::Server)
            .expect("Garage motion input server");
        io::set_present_value(sensor, io::PresentValue::Binary(value));
    }
    if let Some(count) = status.openings {
        let sensor = zcl
            .cluster_mut(LIGHT, io::Kind::AnalogInput.id(), Role::Server)
            .expect("Garage analog input server");
        io::set_present_value(sensor, io::PresentValue::Analog(f32::from(count)));
    }
}

async fn transmit(
    radio: &mut Radio<'_>,
    frame: &[u8],
    options: TxOptions,
) -> Result<TxResult, RadioError> {
    // Both APIs take the MAC frame without a PHR or FCS.
    let mut ack = [0; MAX_PSDU_SIZE];
    let ack_buf = options.ack_request.then_some(ack.as_mut_slice());
    if let Some(power) = options.tx_power_dbm {
        radio.set_tx_power(power);
    }
    let result = if options.csma {
        radio.transmit_csma_ca(frame, ack_buf).await
    } else {
        radio.transmit(frame, false, ack_buf).await
    };

    if let Some(power) = options.tx_power_dbm {
        radio.set_tx_power(power);
    }

    match result {
        Ok(Some(meta)) => Ok(TxResult {
            acked: true,
            frame_pending: meta.len != 0 && ack[0] & 0x10 != 0,
            timestamp_us: None,
        }),
        // An unacknowledged completion lets MacService own the frame retries.
        Ok(None) | Err(Error::Transmit(TxError::NoAck | TxError::InvalidAck)) => {
            Ok(TxResult::default())
        }
        Err(Error::Transmit(TxError::BusyChannel)) => Err(RadioError::ChannelAccessFailure),
        Err(Error::TransmitDataTooLarge) => Err(RadioError::FrameTooLong),
        Err(Error::ScheduleTransmit) => Err(RadioError::NotReady),
        Err(error) => {
            defmt::warn!("Radio transmit: {:?}", defmt::Debug2Format(&error));
            Err(RadioError::HardwareFault)
        }
    }
}
