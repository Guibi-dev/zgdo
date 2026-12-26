use embassy_futures::select::{Either, select};
use embassy_nrf::gpio::Output;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::Timer;

#[derive(Clone, Copy, PartialEq, Eq, defmt::Format)]
pub enum Mode {
    Off,
    Connecting,
    Pairing,
    Identify,
}

pub static MODE: Signal<CriticalSectionRawMutex, Mode> = Signal::new();

#[embassy_executor::task]
pub async fn run(mut led: Output<'static>) {
    let mut mode = MODE.wait().await;
    loop {
        let interval = match mode {
            Mode::Off | Mode::Connecting => {
                if mode == Mode::Connecting {
                    led.set_low();
                } else {
                    led.set_high();
                }
                mode = MODE.wait().await;
                continue;
            }
            Mode::Pairing => 500,
            Mode::Identify => 125,
        };

        led.set_low();
        loop {
            match select(MODE.wait(), Timer::after_millis(interval)).await {
                Either::First(next) => {
                    mode = next;
                    break;
                }
                Either::Second(()) => led.toggle(),
            }
        }
    }
}
