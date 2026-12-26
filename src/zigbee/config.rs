use embassy_nrf::cracen::Cracen;
use embassy_nrf::mode::Blocking;
use embassy_nrf::pac;
use panweave::bdb::{Config as BdbConfig, Failure};
use panweave::mac::{radio::RadioCapabilities, service::MacServiceConfig};
use panweave::runtime::StackCluster;
use panweave::security::cipher::SoftwareAes;
use panweave::types::{CryptoRng, DeviceId, Duration, Endpoint, ExtendedAddress, ProfileId, Rng};
use panweave::zcl::clusters::{door_lock, io, window_covering};
use panweave::zcl::{DataType, Role, Value};
use panweave::{Node, Router, endpoints};

use crate::storage::ZigbeeStorage;

pub const COVER: Endpoint = Endpoint(1);
pub const LIGHT: Endpoint = Endpoint(2);
pub type GarageNode = Node<SoftwareAes, HardwareRng, ZigbeeStorage>;

pub struct HardwareRng(Cracen<'static, Blocking>);

impl Rng for HardwareRng {
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        self.0.blocking_fill_bytes(dest);
    }
}

impl CryptoRng for HardwareRng {}

pub fn build(cracen: Cracen<'static, Blocking>, storage: ZigbeeStorage) -> GarageNode {
    let ficr = pac::FICR.info();
    let device_id = u64::from(ficr.deviceid(0).read()) | (u64::from(ficr.deviceid(1).read()) << 32);
    // Derive a stable, locally administered unicast address for the prototype.
    let ieee = ExtendedAddress((device_id & !(3 << 56)) | (2 << 56));
    let mut node = Router::new(ieee)
        .identity(b"Guibi-dev", b"ZGDO")
        .bdb(BdbConfig {
            // Allow time for the coordinator descriptor and the subsequent
            // Trust Center link-key exchange before leaving the network.
            security_timeout: Duration::from_secs(30),
            ..Default::default()
        })
        .scan_duration(5)
        .mac(MacServiceConfig {
            radio: RadioCapabilities {
                auto_ack: true,
                ack_wait: true,
                address_filter: true,
                pending_bit: true,
                timestamps: true,
                promiscuous: true,
                ..Default::default()
            },
            ..Default::default()
        })
        .build(HardwareRng(cracen), storage);

    node.add_endpoint_with(COVER, ProfileId::HOME_AUTOMATION, |endpoint| {
        let mut descriptor = endpoints::device_into(endpoint, DeviceId(0x0202), &[], &[], false)?;
        let mut lock = StackCluster::new(door_lock::DEF, Role::Server);
        // The full Door Lock factory exceeds the attribute table on this board.
        lock.add_reported_attribute(
            door_lock::LOCK_STATE,
            &Value::Enum8(door_lock::lock_state::UNDEFINED),
            door_lock::STATE_REPORTING,
        )
        .ok()?;
        lock.add_reported_attribute(
            door_lock::DOOR_STATE,
            &Value::Enum8(door_lock::door_state::UNDEFINED),
            door_lock::STATE_REPORTING,
        )
        .ok()?;
        lock.add_attribute(
            door_lock::LOCK_TYPE,
            &Value::Enum8(door_lock::lock_type::OTHER),
        )
        .ok()?;
        lock.add_attribute(door_lock::ACTUATOR_ENABLED, &Value::Bool(Some(false)))
            .ok()?;
        lock.set_state(door_lock::State::default()).ok()?;
        endpoint.add_instance(lock).ok()?;
        descriptor.input_clusters.push(door_lock::ID).ok()?;
        let kind = io::Kind::BinaryInput;
        let mut obstruction = input_sensor(kind, io::PresentValue::Binary(false), b"Obstruction")?;
        set_obstruction(&mut obstruction, None);
        endpoint.add_instance(obstruction).ok()?;
        descriptor.input_clusters.push(kind.id()).ok()?;
        Some(descriptor)
    })
    .expect("Garage door endpoint");

    node.add_endpoint_with(LIGHT, ProfileId::HOME_AUTOMATION, |endpoint| {
        let mut descriptor = endpoints::device_into(endpoint, DeviceId(0x0100), &[], &[], false)?;
        #[cfg(zgdo_ota)]
        {
            use panweave::zcl::clusters::ota;
            endpoint
                .add_instance(ota::client(&crate::ota::config(), ExtendedAddress(u64::MAX)).ok()?)
                .ok()?;
            descriptor.output_clusters.push(ota::ID).ok()?;
        }
        let motion = io::Kind::BinaryInput;
        endpoint
            .add_instance(input_sensor(
                motion,
                io::PresentValue::Binary(false),
                b"Motion",
            )?)
            .ok()?;
        descriptor.input_clusters.push(motion.id()).ok()?;
        let openings = io::Kind::AnalogInput;
        endpoint
            .add_instance(input_sensor(
                openings,
                io::PresentValue::Analog(f32::NAN),
                b"Openings",
            )?)
            .ok()?;
        descriptor.input_clusters.push(openings.id()).ok()?;
        Some(descriptor)
    })
    .expect("Garage light endpoint");
    node
}

fn input_sensor(kind: io::Kind, initial: io::PresentValue, name: &[u8]) -> Option<StackCluster> {
    let mut cluster = io::server(kind, initial, io::UNITS_OTHER, 0).ok()?;
    cluster.set(
        io::DESCRIPTION.id,
        &Value::String {
            ty: DataType::CharString,
            bytes: Some(name),
        },
    );
    Some(cluster)
}

pub fn set_obstruction(sensor: &mut StackCluster, obstruction: Option<bool>) {
    if !sensor.bool(io::OUT_OF_SERVICE.id) {
        sensor.set(io::PRESENT_VALUE, &Value::Bool(obstruction));
    }
    let reliability = if obstruction.is_some() {
        io::reliability::NO_FAULT_DETECTED
    } else {
        io::reliability::UNRELIABLE_OTHER
    };
    sensor.set(io::RELIABILITY.id, &Value::Enum8(reliability));
    io::refresh_status(sensor);
}

pub fn set_ready(node: &mut GarageNode, ready: bool) {
    let zcl = &mut node.stack.zcl;
    let cover = zcl
        .cluster_mut(COVER, window_covering::ID, Role::Server)
        .expect("Window Covering server");
    cover.set(
        window_covering::MODE.id,
        &Value::Bits {
            width: 1,
            bits: if ready {
                0
            } else {
                u64::from(window_covering::mode::MAINTENANCE)
            },
        },
    );
    zcl.cluster_mut(COVER, door_lock::ID, Role::Server)
        .expect("Door Lock server")
        .set_bool(door_lock::ACTUATOR_ENABLED.id, ready);
}

pub fn retry_join(node: &mut GarageNode) {
    let result = match node.steer() {
        Err(Failure::AlreadyOnNetwork) => node.rejoin(false),
        result => result,
    };
    if let Err(e) = result {
        defmt::debug!("Start Zigbee connection: {:?}", defmt::Debug2Format(&e));
    }
}
