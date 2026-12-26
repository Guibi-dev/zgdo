#![no_std]
#![no_main]

use defmt_rtt as _;
use embassy_executor::Spawner;
use panic_probe as _;

mod board;
mod garage;
mod storage;
mod zigbee;

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    board::run(spawner).await;
}
