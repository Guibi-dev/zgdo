use embassy_nrf::Peri;
use embassy_nrf::peripherals::WDT0;
use embassy_nrf::wdt::{Config, Watchdog, WatchdogHandle};
use embedded_storage::nor_flash::{NorFlash, ReadNorFlash};
use panweave::aps::Destination;
use panweave::codec::Writer;
use panweave::runtime::ZclFrame;
use panweave::types::{Duration, Endpoint, ProfileId, ShortAddress, time::Instant};
use panweave::zcl::clusters::ota;
use panweave::zcl::{Direction, Role, ZclStatus};

use super::image::{
    Download, IMAGE_TYPE, MANUFACTURER, MCUBOOT_TRAILER_MAGIC, PRIMARY_END, SECONDARY_END,
    SECONDARY_START, TRAILER_SIZE, WRITE_SIZE,
};
use crate::garage::controller::{self, GarageCommand};
use crate::storage::SharedRram;
use crate::zigbee::config::{GarageNode, LIGHT};

const RESPONSE_TIMEOUT: Duration = Duration::from_secs(4);
const QUERY_PERIOD: Duration = Duration::from_secs(60 * 60);
const WATCHDOG_FEED: Duration = Duration::from_secs(3);
const TRIAL_TIMEOUT: Duration = Duration::from_secs(90);

pub fn config() -> ota::ClientConfig {
    ota::ClientConfig {
        manufacturer_code: MANUFACTURER,
        image_type: IMAGE_TYPE,
        file_version: env!("ZGDO_OTA_VERSION")
            .parse()
            .expect("checked by build.rs"),
        hardware_version: None,
        max_data_size: 48,
        activation_policy: ota::activation_policy::SERVER,
    }
}

pub fn start_watchdog(peripheral: Peri<'static, WDT0>) -> WatchdogHandle {
    let mut config = Config::default();
    config.timeout_ticks = 30 * 32_768;
    let Ok((mut watchdog, [handle])) = Watchdog::try_new(peripheral, config) else {
        // Wait for the already-running watchdog to reset the system.
        loop {
            cortex_m::asm::wfi();
        }
    };
    watchdog.disable_interrupt();
    handle
}

pub struct Ota {
    flash: SharedRram,
    watchdog: WatchdogHandle,
    feed_at: Instant,
    trial_until: Option<Instant>,
    client: ota::Client,
    server: Endpoint,
    download: Option<Download>,
    outbound: Option<(ota::ClientAction<'static>, Instant, u8)>,
    query_at: Instant,
    activate_at: Option<Instant>,
    activation_until: Option<Instant>,
}

impl Ota {
    pub fn new(mut flash: SharedRram, watchdog: WatchdogHandle) -> Self {
        let now = Instant::from_millis(embassy_time::Instant::now().as_millis());
        let mut trailer = [0; 3 * WRITE_SIZE];
        let trial = flash
            .read(PRIMARY_END - 3 * WRITE_SIZE as u32, &mut trailer)
            .is_ok()
            && trailer[0] == 1
            && trailer[WRITE_SIZE] == 0xff
            && trailer[2 * WRITE_SIZE..] == MCUBOOT_TRAILER_MAGIC;
        defmt::info!(
            "ZGDO OTA version {=u32}, trial={=bool}",
            config().file_version,
            trial
        );
        Self {
            flash,
            watchdog,
            feed_at: now + WATCHDOG_FEED,
            trial_until: trial.then_some(now + TRIAL_TIMEOUT),
            client: ota::Client::new(config()),
            server: Endpoint(1),
            download: None,
            outbound: None,
            query_at: now,
            activate_at: None,
            activation_until: None,
        }
    }

    pub fn deadline(&self) -> Instant {
        [
            self.trial_until,
            self.outbound.map(|(_, at, _)| at),
            self.activate_at,
        ]
        .into_iter()
        .flatten()
        .fold(self.feed_at, Instant::min)
    }

    pub fn poll(&mut self, node: &mut GarageNode, now: Instant) {
        let feed_due = now.has_reached(self.feed_at);
        if feed_due {
            self.watchdog.pet();
            self.feed_at = now + WATCHDOG_FEED;
        }
        if let Some(deadline) = self.trial_until {
            let joined = node.stack.is_operating();
            let idle = controller::may_activate_update();
            if joined
                && idle
                && self
                    .flash
                    .write(PRIMARY_END - 2 * WRITE_SIZE as u32, &trailer_flag(1))
                    .is_ok()
            {
                self.trial_until = None;
                defmt::info!("OTA trial confirmed");
            } else if now.has_reached(deadline) {
                defmt::warn!(
                    "OTA trial did not become ready; rebooting to restore the prior image"
                );
                cortex_m::peripheral::SCB::sys_reset();
            } else if joined && !idle && feed_due {
                controller::queue_command(GarageCommand::RefreshStatus);
            }
            return;
        }

        if let Some(at) = self.activate_at
            && now.has_reached(at)
        {
            if self
                .activation_until
                .is_some_and(|until| now.has_reached(until))
            {
                defmt::warn!("OTA activation expired waiting for an idle garage door");
                self.reset(now);
            } else if controller::may_activate_update() {
                if self
                    .flash
                    .write(SECONDARY_END - 4 * WRITE_SIZE as u32, &trailer_flag(2))
                    .is_ok()
                    && self
                        .flash
                        .write(SECONDARY_END - WRITE_SIZE as u32, &MCUBOOT_TRAILER_MAGIC)
                        .is_ok()
                {
                    defmt::info!("OTA reboot for trial");
                    cortex_m::peripheral::SCB::sys_reset();
                }
                defmt::warn!("Could not stage the OTA boot request");
                self.reset(now);
            } else {
                controller::queue_command(GarageCommand::RefreshStatus);
                self.activate_at = Some(now + RESPONSE_TIMEOUT);
            }
        }

        if self.client.phase == ota::Phase::Normal
            && self.outbound.is_none()
            && node.stack.is_operating()
            && now.has_reached(self.query_at)
        {
            let action = self.client.start_query();
            self.queue(action, now);
        }

        if let Some((action, at, attempts)) = self.outbound
            && now.has_reached(at)
        {
            if attempts == 3 {
                self.reset(now);
            } else {
                let _ = self.send(node, action);
                self.outbound = Some((action, now + RESPONSE_TIMEOUT, attempts + 1));
            }
        }
    }

    pub fn receive(&mut self, node: &mut GarageNode, frame: ZclFrame, now: Instant) {
        let origin = frame.origin;
        if self.trial_until.is_some()
            || origin.cluster != ota::ID
            || origin.endpoint != LIGHT
            || origin.src != ShortAddress::COORDINATOR
            || origin.header.control.direction != Direction::ToClient
        {
            return;
        }

        match origin.header.command {
            ota::CMD_IMAGE_NOTIFY if self.client.phase == ota::Phase::Normal => {
                if ota::ImageNotify::parse(&frame.payload).is_ok() {
                    self.server = origin.src_endpoint;
                    let action = self.client.start_query();
                    self.queue(action, now);
                }
            }
            _ if origin.src_endpoint != self.server => return,
            ota::CMD_QUERY_NEXT_IMAGE_RESPONSE if self.client.phase == ota::Phase::Querying => {
                let Ok(response) = ota::QueryNextImageResponse::parse(&frame.payload) else {
                    return;
                };
                self.outbound = None;
                self.query_at = now + QUERY_PERIOD;
                let action = self.client.on_query_response(&response, now);
                if let ota::Phase::Downloading { image, size, .. } = self.client.phase {
                    let acceptable = image.file_version > config().file_version
                        && image.file_version != u32::MAX;
                    self.download = Download::new(image.file_version, size)
                        .ok()
                        .filter(|_| acceptable);
                    if self.download.is_none()
                        || self
                            .flash
                            .erase(SECONDARY_END - TRAILER_SIZE, SECONDARY_END)
                            .is_err()
                    {
                        self.abort(node, now);
                        return;
                    }
                }
                self.queue(action, now);
            }
            ota::CMD_IMAGE_BLOCK_RESPONSE if self.download.is_some() => {
                let Ok(response) = ota::ImageBlockResponse::parse(&frame.payload) else {
                    return;
                };
                let action = self.client.on_block_response(&response, now);
                match action {
                    ota::ClientAction::Store { offset, data } => {
                        let download = self.download.as_mut().unwrap();
                        if download
                            .store(offset, data, |offset, data| {
                                self.flash.write(SECONDARY_START + offset, data).is_ok()
                            })
                            .is_err()
                        {
                            self.abort(node, now);
                            return;
                        }
                        let next = self.client.next(now);
                        if let ota::ClientAction::Verify { .. } = next {
                            let mut header = [0; 32];
                            if self.flash.read(SECONDARY_START, &mut header).is_err()
                                || !download.complete(&header)
                            {
                                self.abort(node, now);
                                return;
                            }
                            defmt::info!("OTA download complete; hash will be checked by MCUboot");
                            let end = self.client.finish(ZclStatus::Success);
                            self.queue(end, now);
                        } else {
                            self.queue(next, now);
                        }
                    }
                    ota::ClientAction::RequestBlock {
                        request,
                        not_before,
                    } => {
                        if !matches!(self.outbound, Some((ota::ClientAction::RequestBlock { request: previous, not_before: from }, ..)) if previous == request && from == not_before)
                        {
                            self.queue(
                                ota::ClientAction::RequestBlock {
                                    request,
                                    not_before,
                                },
                                now,
                            );
                        }
                    }
                    ota::ClientAction::None if self.client.phase == ota::Phase::Normal => {
                        self.reset(now)
                    }
                    _ => {}
                }
            }
            ota::CMD_UPGRADE_END_RESPONSE if self.download.is_some() => {
                if let Ok(response) = ota::UpgradeEndResponse::parse(&frame.payload)
                    && let ota::ClientAction::Upgrade { at, .. } =
                        self.client.on_upgrade_end_response(&response, now)
                {
                    self.outbound = None;
                    if let Some(at) = at {
                        let at = at.max(now + Duration::from_secs(1));
                        self.activate_at = Some(at);
                        self.activation_until = Some(at + Duration::from_secs(5 * 60));
                    } else {
                        let end = ota::UpgradeEndRequest {
                            status: ZclStatus::Success,
                            image: response.image,
                        };
                        self.queue(ota::ClientAction::UpgradeEnd(end), now + QUERY_PERIOD);
                    }
                }
            }
            _ => {}
        }
        if let Some(cluster) = node.stack.zcl.cluster_mut(LIGHT, ota::ID, Role::Client) {
            self.client.publish(cluster);
        }
    }

    fn queue(&mut self, action: ota::ClientAction<'static>, now: Instant) {
        let when = match action {
            ota::ClientAction::RequestBlock { not_before, .. } => not_before.max(now),
            _ => now,
        };
        self.outbound = match action {
            ota::ClientAction::Query(_)
            | ota::ClientAction::RequestBlock { .. }
            | ota::ClientAction::UpgradeEnd(_) => Some((action, when, 0)),
            _ => None,
        };
    }

    fn send(&self, node: &mut GarageNode, action: ota::ClientAction<'static>) -> bool {
        let mut bytes = [0; 24];
        let mut writer = Writer::new(&mut bytes);
        let (command, result) = match action {
            ota::ClientAction::Query(query) => {
                (ota::CMD_QUERY_NEXT_IMAGE_REQUEST, query.encode(&mut writer))
            }
            ota::ClientAction::RequestBlock { request, .. } => {
                (ota::CMD_IMAGE_BLOCK_REQUEST, request.encode(&mut writer))
            }
            ota::ClientAction::UpgradeEnd(end) => {
                (ota::CMD_UPGRADE_END_REQUEST, end.encode(&mut writer))
            }
            _ => return false,
        };
        let len = writer.position();
        result.is_ok()
            && node
                .stack
                .zcl
                .send_command(
                    Destination::Short {
                        address: ShortAddress::COORDINATOR,
                        endpoint: self.server,
                    },
                    ProfileId::HOME_AUTOMATION,
                    ota::ID,
                    LIGHT,
                    command,
                    Direction::ToServer,
                    None,
                    &bytes[..len],
                )
                .is_ok()
    }

    fn abort(&mut self, node: &mut GarageNode, now: Instant) {
        defmt::warn!("OTA download rejected");
        let action = self.client.abort();
        self.send(node, action);
        self.reset(now);
    }

    fn reset(&mut self, now: Instant) {
        self.client = ota::Client::new(config());
        self.download = None;
        self.outbound = None;
        self.query_at = now + QUERY_PERIOD;
        self.activate_at = None;
        self.activation_until = None;
    }
}

fn trailer_flag(value: u8) -> [u8; WRITE_SIZE] {
    let mut word = [0xff; WRITE_SIZE];
    word[0] = value;
    word
}
