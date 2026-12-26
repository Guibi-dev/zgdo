//! Security+ 2.0 wall-control transport for the XIAO nRF54LM20A.

use core::future::pending;
use core::sync::atomic::{AtomicBool, Ordering};

use embassy_futures::select::{Either5, select5};
use embassy_nrf::gpio::Input;
use embassy_nrf::pwm::{SequenceConfig, SequencePwm, SingleSequenceMode, SingleSequencer};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::{channel::Channel, signal::Signal};
use embassy_time::{Duration, Instant, Timer, with_timeout};
use panweave_storage::{Key, Kind, Storage, StorageError};

use crate::garage::bus::codec::{self, FRAME_LEN};
use crate::garage::bus::rx::{FRAMES, bus_active};
use crate::garage::release::ButtonRelease;
use crate::garage::target::{DoorAnswer, DoorRequest, PendingDoor, obstructed};
use crate::garage::timing::{IdleStatusPoll, bus_has_been_quiet, new_wall_light_frame};
use crate::garage::travel::DoorTravel;
use crate::storage::GarageStorage;

static GARAGE_COMMANDS: Channel<CriticalSectionRawMutex, (GarageCommand, Instant), 4> =
    Channel::new();
pub static GARAGE_STATUS: Signal<CriticalSectionRawMutex, GarageSnapshot> = Signal::new();
pub static GARAGE_READY: AtomicBool = AtomicBool::new(false);
#[cfg(zgdo_ota)]
static UPDATE_SAFE_UNTIL: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static BEAM_STATUS: Signal<CriticalSectionRawMutex, Option<bool>> = Signal::new();

const GET_STATUS: u16 = 0x080;
const STATUS: u16 = 0x081;
const LOCK: u16 = 0x18c;
const DOOR_ACTION: u16 = 0x280;
const LIGHT: u16 = 0x281;
const CLIENT_ID: u32 = 0x539;
const MOTOR_ON: u16 = 0x284;
const MOTION: u16 = 0x285;
const GET_OPENINGS: u16 = 0x48b;
const OPENINGS: u16 = 0x48c;

const DOOR_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const STATUS_TIMEOUT: Duration = Duration::from_secs(8);
const MOVING_POLL: Duration = Duration::from_millis(400);
const COUNTER_KEY: Key = Key::with_id(Kind::Application, 1);
const TRAVEL_KEY: Key = Key::with_id(Kind::Application, 2);
const COUNTER_LIMIT: u32 = 1 << 28;
const RESERVATION: u32 = 32;

#[derive(Clone, Copy, Debug)]
pub enum GarageCommand {
    Door(DoorRequest),
    SetLight(bool, Option<u32>),
    SetLockout(bool),
    #[cfg(zgdo_ota)]
    RefreshStatus,
}

#[cfg(zgdo_ota)]
pub fn may_activate_update() -> bool {
    let until = UPDATE_SAFE_UNTIL.load(Ordering::Acquire);
    let remaining = until.wrapping_sub(Instant::now().as_millis() as u32);
    until != 0 && (1..=8_000).contains(&remaining) && GARAGE_COMMANDS.is_empty()
}

pub fn queue_command(command: GarageCommand) -> bool {
    if GARAGE_COMMANDS.try_send((command, Instant::now())).is_err() {
        defmt::warn!("Garage command queue full");
        return false;
    }
    true
}

pub use crate::garage::target::DoorState;

/// Missing fields have not been observed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GarageSnapshot {
    pub door: Option<DoorState>,
    pub position: Option<u8>,
    pub door_failures: u32,
    pub light: Option<bool>,
    pub wall_light: Option<bool>,
    pub light_result: Option<u32>,
    pub lockout: Option<bool>,
    pub obstructed: Option<bool>,
    pub motion: Option<bool>,
    pub openings: Option<u16>,
}

struct RollingCode {
    client: u32,
    next: u32,
    limit: u32,
    storage: GarageStorage,
    release: Option<ButtonRelease>,
}

impl RollingCode {
    fn load(mut storage: GarageStorage, entropy: u32) -> Result<Self, StorageError> {
        let mut record = [0; 8];
        let (client, limit) = match storage.load(COUNTER_KEY, &mut record)? {
            None => ((entropy << 12) | CLIENT_ID, 0),
            Some(8) => {
                let stored_client = u32::from_le_bytes(record[..4].try_into().unwrap());
                let limit = u32::from_le_bytes(record[4..].try_into().unwrap());
                if stored_client & 0xfff != CLIENT_ID || limit > COUNTER_LIMIT {
                    return Err(StorageError::Corrupt);
                }
                (stored_client, limit)
            }
            Some(_) => return Err(StorageError::Corrupt),
        };
        Ok(Self {
            client,
            next: limit,
            limit,
            storage,
            release: None,
        })
    }

    fn allocate(&mut self) -> Result<u32, StorageError> {
        if self.next == COUNTER_LIMIT {
            return Err(StorageError::Full);
        }
        if self.next == self.limit {
            let limit = (self.limit + RESERVATION).min(COUNTER_LIMIT);
            let mut record = [0; 8];
            record[..4].copy_from_slice(&self.client.to_le_bytes());
            record[4..].copy_from_slice(&limit.to_le_bytes());
            // A reboot skips the entire reservation, including an interrupted press.
            self.storage.store(COUNTER_KEY, &record)?;
            self.limit = limit;
        }
        let code = self.next;
        self.next += 1;
        Ok(code)
    }
}

#[derive(Clone, Copy)]
struct Packet {
    command: u16,
    argument: u8,
    first: u8,
    second: u8,
}

struct LightConfirmation {
    on: bool,
    request: Option<u32>,
    deadline: Instant,
}

impl Packet {
    fn new(command: u16, argument: u8) -> Self {
        Self {
            command,
            argument,
            first: 0,
            second: 0,
        }
    }

    fn encode(self, client: u32, rolling: u32) -> Option<[u8; FRAME_LEN]> {
        let fixed = (u64::from(self.command >> 8) << 32) | u64::from(client);
        let data = u32::from_le_bytes([self.command as u8, self.argument, self.first, self.second]);
        codec::encode(rolling, fixed, data)
    }

    fn decode(frame: &[u8; FRAME_LEN], own_client: u32) -> Option<Self> {
        let Some((_, fixed, data)) = codec::decode(frame) else {
            defmt::debug!("Garage RX invalid Security+ frame");
            return None;
        };
        if fixed as u32 == own_client {
            defmt::debug!("Garage RX ignored own client frame");
            return None;
        }
        let [command, argument, first, second] = data.to_le_bytes();
        Some(Self {
            command: codec::wireline_command_id(fixed, command),
            argument: argument & 0x0f,
            first,
            second,
        })
    }
}

// PWM20 generates the complete preamble and all 8N1 bits in hardware so the
// Zigbee radio interrupts cannot distort the wall-bus timing. The transistor
// sinks the bus when D6 is high. D7 senses the level after voltage conditioning.
async fn transmit(
    pwm: &mut SequencePwm<'static>,
    frame: &[u8; FRAME_LEN],
    mut can_start: impl FnMut() -> bool,
) -> bool {
    let wave = codec::pwm_wave(frame);
    let player = SingleSequencer::new(pwm, &wave, SequenceConfig::default());
    let deadline = Instant::now() + Duration::from_millis(100);
    let mut quiet_since = None;
    loop {
        let now = Instant::now();
        if now >= deadline {
            defmt::debug!("Garage TX skipped: bus did not go quiet");
            return false;
        }
        let active = bus_active();
        if bus_has_been_quiet(&mut quiet_since, Instant::now().as_micros(), active) {
            if !can_start() {
                return false;
            }
            if !bus_active() {
                break;
            }
            quiet_since = None;
        }
        Timer::after_micros(52).await;
    }

    if player.start(SingleSequenceMode::Times(1)).is_err() {
        defmt::debug!("Garage TX failed to start");
        return false;
    }
    defmt::debug!("Garage TX started");
    Timer::after_millis(23).await;
    player.stop();
    true
}

async fn send(
    pwm: &mut SequencePwm<'static>,
    rolling: &mut RollingCode,
    packet: Packet,
    can_start: impl FnMut() -> bool,
) -> bool {
    if rolling.release.is_some() {
        return false;
    }
    let code = match rolling.allocate() {
        Ok(code) => code,
        Err(error) => {
            defmt::error!("Garage rolling counter: {:?}", defmt::Debug2Format(&error));
            return false;
        }
    };
    let Some(frame) = packet.encode(rolling.client, code) else {
        return false;
    };
    defmt::debug!(
        "Garage TX cmd={=u16:#x} arg={=u8}",
        packet.command,
        packet.argument
    );
    let release = if packet.command == DOOR_ACTION {
        let Some(frame) = (Packet { first: 0, ..packet }).encode(rolling.client, code) else {
            return false;
        };
        Some(frame)
    } else {
        None
    };
    if !transmit(pwm, &frame, can_start).await {
        return false;
    }
    rolling.release =
        release.map(|frame| ButtonRelease::after_press(frame, Instant::now().as_millis()));
    // The press is on the wire. Only the matching release may transmit next.
    true
}

fn door_action(action: u8) -> Packet {
    Packet {
        command: DOOR_ACTION,
        argument: action,
        first: 1,
        second: 1,
    }
}

/// A conditioned sensor tap idles high while awake, with low pulses when clear.
/// An input stuck low is disconnected/asleep and leaves the bus status in charge.
#[embassy_executor::task]
pub async fn monitor_beam(mut input: Input<'static>) {
    let mut active = false;
    let mut quiet_windows = 0;
    let mut previous = None;
    loop {
        let until = Instant::now() + Duration::from_millis(50);
        let mut pulses = 0;
        while with_timeout(
            until.saturating_duration_since(Instant::now()),
            input.wait_for_falling_edge(),
        )
        .await
        .is_ok()
        {
            pulses += 1;
        }
        let next = if pulses >= 3 {
            active = true;
            quiet_windows = 0;
            Some(false)
        } else if input.is_low() {
            active = false;
            quiet_windows = 0;
            None
        } else if active {
            quiet_windows += 1;
            if quiet_windows >= 3 {
                quiet_windows = 3;
                Some(true)
            } else {
                previous
            }
        } else {
            None
        };
        if next != previous {
            previous = next;
            BEAM_STATUS.signal(next);
        }
    }
}

#[embassy_executor::task]
pub async fn run(mut pwm: SequencePwm<'static>, storage: GarageStorage, entropy: u32) {
    let mut rolling = match RollingCode::load(storage, entropy) {
        Ok(rolling) => rolling,
        Err(error) => {
            defmt::error!("Garage journal: {:?}", defmt::Debug2Format(&error));
            return;
        }
    };
    let mut record = [0; 8];
    let mut travel = match rolling.storage.load(TRAVEL_KEY, &mut record) {
        Ok(Some(8)) => DoorTravel::from_record(record),
        Ok(None) => DoorTravel::default(),
        Ok(Some(_)) | Err(_) => {
            defmt::warn!("Could not load garage travel calibration");
            DoorTravel::default()
        }
    };
    let mut snapshot = GarageSnapshot::default();
    let mut pending_door: Option<PendingDoor<GarageCommand>> = None;
    let mut door_answer: Option<(DoorAnswer, Instant, Option<DoorState>)> = None;
    let mut position_stop: Option<(DoorState, Instant)> = None;
    let mut resume_after_stop = None;
    let mut arrival_check = None;
    let mut last_status = None;
    let mut light_confirmation: Option<LightConfirmation> = None;
    let mut last_wall_light = None;
    let mut accessory_poll_until = None;
    let mut motion_until = None;
    let mut next_query = Instant::now();
    let mut idle_status = IdleStatusPoll::new(next_query.as_millis());
    let mut next_openings = Some(next_query);
    let mut published = None;
    let mut bus_obstructed = None;
    let mut beam_obstructed = None;
    let mut motor_running_until = None;
    defmt::info!("Waiting for Security+ 2.0 opener status");
    loop {
        let mut received_status = false;
        let release_at = rolling.release.as_ref().map(|r| r.due_ms);
        match select5(
            async {
                match release_at {
                    Some(at) => Timer::at(Instant::from_millis(at)).await,
                    None => pending().await,
                }
            },
            BEAM_STATUS.wait(),
            FRAMES.receive(),
            async {
                if release_at.is_some() {
                    pending::<()>().await;
                }
                GARAGE_COMMANDS.receive().await
            },
            Timer::at(
                [
                    motion_until,
                    door_answer.map(|(_, at, _)| at),
                    arrival_check,
                    position_stop.map(|(_, at)| at),
                ]
                .into_iter()
                .flatten()
                .fold(next_query, Instant::min),
            ),
        )
        .await
        {
            Either5::First(()) => {
                if let Some(release) = rolling.release.as_mut() {
                    if transmit(&mut pwm, &release.frame, || true).await {
                        rolling.release = None;
                    } else {
                        release.retry(Instant::now().as_millis());
                        defmt::warn!("Garage button release pending");
                    }
                }
            }
            Either5::Third(frame) => {
                if let Some(packet) = Packet::decode(&frame, rolling.client) {
                    let now = Instant::now();
                    match packet.command {
                        STATUS => {
                            received_status = true;
                            let door = DoorState::from_status(packet.argument);
                            let prior_calibration = travel.record();
                            if let Some(state) = door
                                && Some(state) != snapshot.door
                            {
                                if position_stop.is_some_and(|(direction, _)| direction != state) {
                                    position_stop = None;
                                }
                                arrival_check = travel.duration_ms(state).map(|duration| {
                                    now + Duration::from_millis(u64::from(duration) + 2_000)
                                });
                                if state == DoorState::Closed {
                                    next_openings = Some(now);
                                    next_query = now;
                                }
                            }
                            if door.is_some_and(|state| !state.moving()) {
                                motor_running_until = None;
                            }
                            snapshot.position = travel.observe(
                                snapshot.door,
                                door,
                                snapshot.position,
                                now.as_millis(),
                            );
                            snapshot.door = door;
                            if let Some((expected, deadline, before)) = door_answer
                                && now < deadline
                            {
                                if door.is_some_and(|state| expected.accepts(state, before)) {
                                    door_answer = None;
                                    if expected == DoorAnswer::Stopping
                                        && let Some(command) = resume_after_stop.take()
                                    {
                                        pending_door = Some(PendingDoor::new(
                                            command,
                                            (now + DOOR_REQUEST_TIMEOUT).as_millis(),
                                        ));
                                        next_query = now;
                                    }
                                    defmt::info!("Garage movement command confirmed by opener");
                                } else if door == Some(DoorState::Stopped) && door != before {
                                    door_answer = None;
                                    snapshot.door_failures = snapshot.door_failures.wrapping_add(1);
                                    defmt::warn!(
                                        "Opener stopped before confirming the requested movement"
                                    );
                                }
                            }
                            let calibration = travel.record();
                            if prior_calibration != calibration
                                && let Err(error) = rolling.storage.store(TRAVEL_KEY, &calibration)
                            {
                                defmt::warn!(
                                    "Garage travel calibration: {:?}",
                                    defmt::Debug2Format(&error)
                                );
                            }
                            let light = packet.second & 2 != 0;
                            if let Some(confirmation) = &light_confirmation
                                && confirmation.on == light
                            {
                                snapshot.light_result =
                                    confirmation.request.or(snapshot.light_result);
                                light_confirmation = None;
                                defmt::info!("Light request confirmed by opener: {=bool}", light);
                            }
                            if snapshot.light != Some(light) {
                                defmt::info!("Opener light on: {=bool}", light);
                            }
                            snapshot.light = Some(light);
                            snapshot.wall_light = None;
                            accessory_poll_until = None;
                            snapshot.lockout = Some(packet.second & 1 != 0);
                            bus_obstructed = Some(packet.first & 0x40 == 0);
                            snapshot.obstructed = obstructed(bus_obstructed, beam_obstructed);
                            if last_status.is_none() && door.is_some() {
                                defmt::info!("Security+ 2.0 opener online");
                            }
                            last_status = Some(now);
                            idle_status.received(now.as_millis());
                            GARAGE_READY.store(door.is_some(), Ordering::Release);
                            if door.is_some_and(DoorState::moving) {
                                next_query = next_query.min(now + MOVING_POLL);
                            }
                        }
                        LIGHT
                            if packet.argument <= 2
                                && new_wall_light_frame(
                                    &mut last_wall_light,
                                    frame,
                                    now.as_millis(),
                                ) =>
                        {
                            snapshot.wall_light = match packet.argument {
                                0 => Some(false),
                                1 => Some(true),
                                _ => snapshot.wall_light.or(snapshot.light).map(|on| !on),
                            };
                            if let Some(confirmation) = light_confirmation.take() {
                                snapshot.light_result =
                                    confirmation.request.or(snapshot.light_result);
                            }
                            accessory_poll_until = Some(now + STATUS_TIMEOUT);
                            next_query = next_query.min(now + MOVING_POLL);
                            defmt::debug!("Wall light command received");
                        }
                        OPENINGS if packet.argument == 0 || snapshot.openings.is_some() => {
                            snapshot.openings =
                                Some(u16::from_be_bytes([packet.first, packet.second]));
                            next_openings = None;
                        }
                        MOTOR_ON => {
                            motor_running_until = Some(now + STATUS_TIMEOUT);
                        }
                        MOTION => {
                            snapshot.motion = Some(true);
                            motion_until = Some(now + Duration::from_secs(3));
                            if snapshot.wall_light.or(snapshot.light) == Some(false) {
                                accessory_poll_until =
                                    accessory_poll_until.max(Some(now + MOVING_POLL));
                                next_query = now;
                            }
                        }
                        _ => {}
                    }
                }
            }
            Either5::Fourth((command, queued_at)) => {
                #[cfg(zgdo_ota)]
                if matches!(command, GarageCommand::RefreshStatus) {
                    accessory_poll_until = Some(Instant::now() + MOVING_POLL);
                    next_query = Instant::now();
                    continue;
                }
                if let GarageCommand::SetLight(on, request) = command {
                    if let Some(previous) = light_confirmation
                        .take()
                        .and_then(|confirmation| confirmation.request)
                    {
                        snapshot.light_result = Some(previous);
                    }
                    if send(
                        &mut pwm,
                        &mut rolling,
                        Packet::new(LIGHT, u8::from(on)),
                        || true,
                    )
                    .await
                    {
                        let now = Instant::now();
                        light_confirmation = Some(LightConfirmation {
                            on,
                            request,
                            deadline: now + STATUS_TIMEOUT,
                        });
                        next_query = next_query.min(now + MOVING_POLL);
                        defmt::info!("Light request sent: {=bool}", on);
                    } else {
                        snapshot.light_result = request.or(snapshot.light_result);
                        defmt::warn!("Light request could not be transmitted");
                    }
                } else if let GarageCommand::SetLockout(on) = command {
                    let deadline = queued_at + DOOR_REQUEST_TIMEOUT;
                    if Instant::now() < deadline
                        && send(
                            &mut pwm,
                            &mut rolling,
                            Packet::new(LOCK, u8::from(on)),
                            || Instant::now() < deadline,
                        )
                        .await
                    {
                        accessory_poll_until = Some(Instant::now() + STATUS_TIMEOUT);
                        next_query = next_query.min(Instant::now() + MOVING_POLL);
                    }
                } else {
                    let now = Instant::now();
                    let request =
                        PendingDoor::new(command, (queued_at + DOOR_REQUEST_TIMEOUT).as_millis());
                    let stopping_at_position = pending_door.as_ref().is_some_and(|request| {
                        matches!(request.command, GarageCommand::Door(DoorRequest::StopAt(_)))
                    });
                    let overrides_timed_stop = matches!(
                        command,
                        GarageCommand::Door(DoorRequest::Stop)
                    ) || matches!(command, GarageCommand::Door(request) if snapshot.door.is_some_and(|state| request.continues_to_endpoint(state)));
                    if !request.expired(now.as_millis())
                        && door_answer.is_some_and(|(answer, until, _)| {
                            answer == DoorAnswer::Stopping && now < until
                        })
                    {
                        resume_after_stop = match command {
                            GarageCommand::Door(
                                DoorRequest::Open | DoorRequest::Close | DoorRequest::Position(_),
                            ) => Some(command),
                            _ => None,
                        };
                    } else if !request.expired(now.as_millis())
                        && (!stopping_at_position || overrides_timed_stop)
                    {
                        pending_door = Some(request);
                        next_query = now;
                    } else {
                        snapshot.door_failures = snapshot.door_failures.wrapping_add(1);
                    }
                }
            }
            Either5::Fifth(()) => {
                let now = Instant::now();
                let scheduled_query = next_query;
                let position_stop_due = position_stop.is_some_and(|(_, deadline)| now >= deadline);
                let arrival_due = arrival_check.is_some_and(|deadline| now >= deadline);
                if arrival_due {
                    arrival_check = None;
                }
                if snapshot.door.is_some_and(DoorState::moving)
                    && last_status.is_some_and(|last| now.duration_since(last) >= STATUS_TIMEOUT)
                {
                    defmt::warn!("Security+ 2.0 opener status timed out");
                    last_status = None;
                    idle_status = IdleStatusPoll::new(now.as_millis());
                    GARAGE_READY.store(false, Ordering::Release);
                    travel.observe(snapshot.door, None, snapshot.position, now.as_millis());
                    // Keep the last confirmed light state through gaps in bus replies.
                    snapshot = GarageSnapshot {
                        door_failures: snapshot.door_failures,
                        light: snapshot.light,
                        wall_light: snapshot.wall_light,
                        light_result: snapshot.light_result,
                        openings: snapshot.openings,
                        ..GarageSnapshot::default()
                    };
                    bus_obstructed = None;
                    snapshot.obstructed = beam_obstructed;
                }
                if pending_door
                    .as_ref()
                    .is_some_and(|request| request.expired(now.as_millis()))
                {
                    if matches!(
                        pending_door.take().map(|request| request.command),
                        Some(GarageCommand::Door(_))
                    ) {
                        snapshot.door_failures = snapshot.door_failures.wrapping_add(1);
                    }
                    defmt::warn!("Garage command expired before a fresh opener status");
                }
                if position_stop_due {
                    let (direction, deadline) = position_stop.take().unwrap();
                    if matches!(
                        pending_door.take().map(|request| request.command),
                        Some(GarageCommand::Door(_))
                    ) {
                        snapshot.door_failures = snapshot.door_failures.wrapping_add(1);
                    }
                    pending_door = Some(PendingDoor::new(
                        GarageCommand::Door(DoorRequest::StopAt(direction)),
                        (deadline + DOOR_REQUEST_TIMEOUT).as_millis(),
                    ));
                }
                let waiting_for_door = pending_door.is_some();
                if door_answer.is_some_and(|(_, deadline, _)| now >= deadline) {
                    door_answer = None;
                    resume_after_stop = None;
                    snapshot.door_failures = snapshot.door_failures.wrapping_add(1);
                    defmt::warn!("Garage command was sent but movement was not confirmed");
                }
                let moving = snapshot.door.is_some_and(DoorState::moving);
                if let Some(confirmation) = &light_confirmation
                    && now >= confirmation.deadline
                {
                    snapshot.light_result = confirmation.request.or(snapshot.light_result);
                    light_confirmation = None;
                    defmt::warn!("Light request was not confirmed by opener");
                }
                let confirming_light = light_confirmation.is_some()
                    || accessory_poll_until.is_some_and(|deadline| now < deadline);
                let follow_door = waiting_for_door || moving || door_answer.is_some();
                let active_poll = follow_door || confirming_light;
                let idle_due = now.as_millis() >= idle_status.next_ms;
                next_query = if follow_door {
                    now + MOVING_POLL
                } else if confirming_light {
                    now + Duration::from_secs(1)
                } else {
                    Instant::from_millis(idle_status.next_ms)
                };
                if position_stop_due
                    || arrival_due
                    || (active_poll && now >= scheduled_query)
                    || idle_due
                {
                    if idle_due {
                        idle_status.polled(now.as_millis());
                        if !active_poll {
                            next_query = Instant::from_millis(idle_status.next_ms);
                        }
                    }
                    let sent =
                        send(&mut pwm, &mut rolling, Packet::new(GET_STATUS, 0), || true).await;
                    if sent && let Some(request) = &mut pending_door {
                        request.queried();
                    }
                    defmt::debug!("Garage status request transmitted: {=bool}", sent);
                } else if !active_poll
                    && last_status.is_some()
                    && next_openings.is_some_and(|at| now >= at)
                {
                    let _ = send(&mut pwm, &mut rolling, Packet::new(GET_OPENINGS, 0), || {
                        true
                    })
                    .await;
                    next_openings = Some(now + Duration::from_secs(60));
                }
                if !active_poll
                    && last_status.is_some()
                    && let Some(at) = next_openings
                {
                    next_query = next_query.min(at);
                }
            }
            Either5::Second(value) => {
                beam_obstructed = value;
                snapshot.obstructed = obstructed(bus_obstructed, beam_obstructed);
            }
        }
        let now = Instant::now();
        let recent_status = last_status.is_some_and(|at| now - at < DOOR_REQUEST_TIMEOUT);
        let unconfirmed_direction = door_answer.and_then(|(answer, deadline, _)| {
            (now < deadline).then_some(answer.direction()).flatten()
        });
        let moving_press =
            unconfirmed_direction.is_some() || motor_running_until.is_some_and(|until| now < until);
        if rolling.release.is_none()
            && pending_door.as_ref().is_some_and(|request| {
                !request.expired(now.as_millis())
                    && ((received_status && request.accepts_status(now.as_millis()))
                        || match request.command {
                            GarageCommand::Door(command) => command.can_use_observed_state(
                                snapshot.door,
                                snapshot.position,
                                recent_status,
                                moving_press,
                            ),
                            _ => false,
                        })
            })
        {
            let request = pending_door.take().unwrap();
            let door = snapshot.door;
            let effective_door = unconfirmed_direction.or(door);
            let mut stop_after = None;
            let mut retarget_after_stop = false;
            let timed_stop = matches!(request.command, GarageCommand::Door(DoorRequest::StopAt(_)));
            let packet = match request.command {
                GarageCommand::Door(DoorRequest::Position(target))
                    if (moving_press || door.is_some_and(DoorState::moving))
                        && travel
                            .move_to_position(
                                DoorState::Stopped,
                                snapshot.obstructed,
                                snapshot.position,
                                target,
                            )
                            .is_some() =>
                {
                    retarget_after_stop = true;
                    Some(door_action(3))
                }
                GarageCommand::Door(DoorRequest::Position(target))
                    if door_answer.is_none() && position_stop.is_none() =>
                {
                    door.and_then(|state| {
                        let (action, direction, duration) = travel.move_to_position(
                            state,
                            snapshot.obstructed,
                            snapshot.position,
                            target,
                        )?;
                        stop_after = Some((direction, Duration::from_millis(duration)));
                        Some(door_action(action))
                    })
                }
                GarageCommand::Door(DoorRequest::Stop) if moving_press => Some(door_action(3)),
                GarageCommand::Door(request @ DoorRequest::StopAt(_)) => door
                    .and_then(|state| request.action(state, snapshot.obstructed))
                    .map(door_action),
                GarageCommand::Door(DoorRequest::Close)
                    if effective_door == Some(DoorState::Stopped)
                        && snapshot.position == Some(0) =>
                {
                    None
                }
                GarageCommand::Door(request)
                    if effective_door.is_some_and(|state| request.continues_to_endpoint(state)) =>
                {
                    position_stop = None;
                    None
                }
                GarageCommand::Door(request) => effective_door
                    .and_then(|state| request.action(state, snapshot.obstructed))
                    .map(door_action),
                _ => None,
            };
            if let Some(packet) = packet {
                let answer = if packet.command == DOOR_ACTION {
                    DoorAnswer::after_action(packet.argument)
                } else {
                    None
                };
                if answer.is_some_and(|answer| {
                    door_answer
                        .is_some_and(|(pending, deadline, _)| pending == answer && now < deadline)
                }) {
                    continue;
                }
                let can_start = || {
                    if let Some(latest) = BEAM_STATUS.try_take() {
                        beam_obstructed = latest;
                        snapshot.obstructed = obstructed(bus_obstructed, latest);
                    }
                    !request.expired(Instant::now().as_millis())
                        && (packet.command != DOOR_ACTION
                            || packet.argument != 0
                            || (snapshot.obstructed == Some(false)
                                && last_status
                                    .is_some_and(|at| Instant::now() - at < DOOR_REQUEST_TIMEOUT)))
                };
                if send(&mut pwm, &mut rolling, packet, can_start).await {
                    let sent_at = Instant::now();
                    if let Some(answer) = answer {
                        resume_after_stop = retarget_after_stop.then_some(request.command);
                        position_stop =
                            stop_after.map(|(direction, delay)| (direction, sent_at + delay));
                        if position_stop.is_none()
                            && let Some(direction) = answer.direction()
                        {
                            arrival_check = travel.duration_ms(direction).map(|duration| {
                                sent_at + Duration::from_millis(u64::from(duration) + 2_000)
                            });
                        }
                        door_answer = Some((
                            answer,
                            sent_at + Duration::from_millis(answer.wait_ms()),
                            door,
                        ));
                    }
                    next_query = next_query.min(sent_at + MOVING_POLL);
                } else if timed_stop {
                    // Keep the original deadline when the bus blocks the press.
                    pending_door = Some(PendingDoor::new(request.command, request.deadline_ms));
                } else {
                    if matches!(request.command, GarageCommand::Door(_)) {
                        snapshot.door_failures = snapshot.door_failures.wrapping_add(1);
                    }
                    defmt::warn!("Garage command could not be transmitted");
                }
            } else if timed_stop
                && (door.is_none()
                    || (door_answer.is_some() && !door.is_some_and(DoorState::moving)))
            {
                // The opener may still be taking the initial movement press.
                pending_door = Some(PendingDoor::new(request.command, request.deadline_ms));
            } else if let GarageCommand::Door(command) = request.command
                && !effective_door.is_some_and(|state| command.continues_to_endpoint(state))
            {
                snapshot.door_failures = snapshot.door_failures.wrapping_add(1);
            }
        }
        if let Some(position) = travel.estimate(snapshot.door, now.as_millis()) {
            snapshot.position = Some(position);
        }
        if motion_until.is_some_and(|until| now >= until) {
            motion_until = None;
            snapshot.motion = Some(false);
        }
        #[cfg(zgdo_ota)]
        {
            let idle = snapshot.door.is_some_and(|door| !door.moving())
                && pending_door.is_none()
                && door_answer.is_none()
                && position_stop.is_none()
                && rolling.release.is_none()
                && motor_running_until.is_none_or(|until| until <= now);
            let safe_until = if idle {
                last_status.map_or(0, |at| (at + STATUS_TIMEOUT).as_millis() as u32)
            } else {
                0
            };
            UPDATE_SAFE_UNTIL.store(safe_until, Ordering::Release);
        }
        if published != Some(snapshot) {
            published = Some(snapshot);
            GARAGE_STATUS.signal(snapshot);
        }
    }
}
