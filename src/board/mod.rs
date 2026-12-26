use defmt::*;
use embassy_executor::Spawner;
use embassy_nrf::bind_interrupts;
use embassy_nrf::cracen::Cracen;
use embassy_nrf::gpio::{Input, Level, Output, OutputDrive, Pull};
use embassy_nrf::pwm::{self, SequencePwm};
use embassy_time::Timer;
use nrf_802154::{Radio, RadioPeripherals};
use nrf_mpsl::{Flash, MultiprotocolServiceLayer, Peripherals as MpslPeripherals, SessionMem, raw};
use static_cell::StaticCell;

use crate::garage::{bus::rx, controller};
#[cfg(zgdo_ota)]
use crate::ota;
use crate::{storage, zigbee::radio};

pub(crate) mod status_led;

bind_interrupts!(struct Irqs {
    SWI00 => nrf_mpsl::LowPrioInterruptHandler;
    RADIO_0 => nrf_mpsl::HighPrioInterruptHandler;
    TIMER10 => nrf_mpsl::HighPrioInterruptHandler;
    GRTC_3 => nrf_mpsl::HighPrioInterruptHandler;
    CLOCK_POWER => nrf_mpsl::ClockInterruptHandler;
    GRTC_0 => nrf_802154::LpTimerInterruptHandler;
    EGU10 => nrf_802154::EguInterruptHandler;
    AAR00_CCM00 => nrf_802154::CcmInterruptHandler;
    SERIAL20 => rx::Sampler;
});

static MPSL: StaticCell<MultiprotocolServiceLayer<'static>> = StaticCell::new();
static STORAGE_TIMESLOT: StaticCell<SessionMem<1>> = StaticCell::new();

pub async fn run(spawner: Spawner) {
    let mut config = embassy_nrf::config::Config::default();
    config.clock_speed = embassy_nrf::config::ClockSpeed::CK128;
    let p = embassy_nrf::init(config);
    // MCUboot disables all NVIC lines and leaves PRIMASK set at handoff.
    #[cfg(zgdo_ota)]
    unsafe {
        cortex_m::interrupt::enable();
    }
    info!("ZGDO boot");
    #[cfg(zgdo_ota)]
    let watchdog = ota::start_watchdog(p.WDT0);

    let mpsl_peripherals = MpslPeripherals::new(
        p.GRTC_CH7,
        p.GRTC_CH8,
        p.GRTC_CH9,
        p.GRTC_CH10,
        p.GRTC_CH11,
        p.TIMER10,
        p.TIMER20,
        p.TEMP,
        p.PPI10_CH0,
        p.PPI20_CH1,
        p.PPIB11_CH0,
        p.PPIB21_CH0,
    );
    let lfclk = raw::mpsl_clock_lfclk_cfg_t {
        source: raw::MPSL_CLOCK_LF_SRC_RC as u8,
        rc_ctiv: raw::MPSL_RECOMMENDED_RC_CTIV as u8,
        rc_temp_ctiv: raw::MPSL_RECOMMENDED_RC_TEMP_CTIV as u8,
        accuracy_ppm: raw::MPSL_DEFAULT_CLOCK_ACCURACY_PPM as u16,
        skip_wait_lfclk_started: raw::MPSL_DEFAULT_SKIP_WAIT_LFCLK_STARTED != 0,
    };
    let mpsl = MPSL.init(
        MultiprotocolServiceLayer::with_timeslots(
            mpsl_peripherals,
            Irqs,
            lfclk,
            STORAGE_TIMESLOT.init(SessionMem::new()),
        )
        .expect("MPSL init"),
    );
    spawner.spawn(mpsl_task(mpsl).unwrap());
    let radio = Radio::new(
        p.RADIO,
        RadioPeripherals::new(
            p.GRTC_CH3,
            p.GRTC_CH4,
            p.GRTC_CH5,
            p.PPI20_CH2,
            p.PPI20_CH3,
            p.PPIB11_CH1,
            p.PPIB21_CH1,
            p.PPIB11_CH2,
            p.PPIB21_CH2,
        ),
        Irqs,
        mpsl,
    );

    let button = Input::new(p.P0_09, Pull::Up);
    spawner.spawn(read_button(button).unwrap());
    let led = Output::new(p.P1_23, Level::High, OutputDrive::Standard);
    spawner.spawn(status_led::run(led).unwrap());
    let mut cracen = Cracen::new_blocking(p.CRACEN);
    let mut entropy = [0; 4];
    cracen.blocking_fill_bytes(&mut entropy);
    let (zigbee, garage, _flash) = storage::open(Flash::take(mpsl, p.RRAMC)).expect("open RRAM");

    match garage {
        Ok(garage) => {
            rx::init(
                p.P1_09,
                p.GPIOTE20_CH0,
                p.PPI20_CH4,
                p.PPI20_GROUP0,
                p.SERIAL20,
                Irqs,
            );
            spawner.spawn(rx::run().unwrap());
            let mut pwm_config = pwm::Config::default();
            pwm_config.prescaler = pwm::Prescaler::Div16;
            pwm_config.sequence_load = pwm::SequenceLoad::Waveform;
            let tx = SequencePwm::new_1ch(p.PWM20, p.P1_08, pwm_config).expect("garage bus PWM");
            let beam = Input::new(p.P1_03, Pull::Down);
            spawner.spawn(controller::monitor_beam(beam).unwrap());
            spawner.spawn(controller::run(tx, garage, u32::from_le_bytes(entropy)).unwrap());
        }
        Err(error) => {
            Output::new(p.P1_08, Level::Low, OutputDrive::Standard).persist();
            error!("Garage journal: {:?}", defmt::Debug2Format(&error));
        }
    }

    radio::run(
        radio,
        cracen,
        zigbee,
        #[cfg(zgdo_ota)]
        ota::Ota::new(_flash, watchdog),
    )
    .await;
}

#[embassy_executor::task]
async fn mpsl_task(mpsl: &'static MultiprotocolServiceLayer<'static>) {
    mpsl.run().await;
}

#[embassy_executor::task]
async fn read_button(mut button: Input<'static>) {
    loop {
        button.wait_for_low().await;
        Timer::after_millis(20).await;
        if button.is_low() {
            info!("Button pressed!");
            radio::BUTTON_PRESSED.signal(());
            loop {
                button.wait_for_high().await;
                Timer::after_millis(20).await;
                if button.is_high() {
                    break;
                }
            }
            info!("Button released!");
        }
    }
}
