//! Sample the conditioned UART input with SPIM EasyDMA.

use core::ptr::NonNull;
use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering, compiler_fence};

use embassy_nrf::Peri;
use embassy_nrf::gpio::Pull;
use embassy_nrf::gpiote::{InputChannel, InputChannelPolarity};
use embassy_nrf::interrupt::typelevel::{self, Binding, Handler, Interrupt};
use embassy_nrf::pac;
use embassy_nrf::peripherals::{GPIOTE20_CH0, P1_09, PPI20_CH4, PPI20_GROUP0, SERIAL20};
use embassy_nrf::ppi::{Ppi, PpiGroup, Task};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_time::Instant;
use static_cell::StaticCell;

use crate::garage::bus::codec::FRAME_LEN;
use crate::garage::bus::samples::{BLOCK_BYTES, SampleStream};

pub static FRAMES: Channel<CriticalSectionRawMutex, [u8; FRAME_LEN], 4> = Channel::new();
const DMA_BUFFERS: usize = 4;
static CAPTURE: StaticCell<[[u8; BLOCK_BYTES]; DMA_BUFFERS]> = StaticCell::new();
static BASE: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());
static STARTS: AtomicU32 = AtomicU32::new(0);
static LAST_START_MS: AtomicU32 = AtomicU32::new(0);
static BLOCKS: Channel<CriticalSectionRawMutex, (u32, [u8; BLOCK_BYTES]), 2> = Channel::new();
const START_ROUTE: u32 = 1 << 4;

pub fn bus_active() -> bool {
    let event = pac::GPIOTE20.events_in(0);
    let edge = event.read() != 0;
    if edge {
        event.write_value(0);
    }
    pac::P1.in_().read().0 & (1 << 9) != 0 || edge
}

pub fn init(
    pin: Peri<'static, P1_09>,
    edge: Peri<'static, GPIOTE20_CH0>,
    route: Peri<'static, PPI20_CH4>,
    group: Peri<'static, PPI20_GROUP0>,
    _serial: Peri<'static, SERIAL20>,
    _irq: impl Binding<typelevel::SERIAL20, Sampler>,
) {
    let input = InputChannel::new(edge, pin, Pull::Up, InputChannelPolarity::LoToHi);
    let spim = pac::SPIM20;
    // 16 MHz / 104 samples the 104 us UART bit 16 times. SCK and MOSI have no pin.
    spim.prescaler().write(|w| w.set_divisor(104));
    spim.psel().miso().write(|w| {
        w.set_port(1);
        w.set_pin(9);
        w.set_connect(pac::shared::vals::Connect::Connected);
    });
    spim.enable()
        .write(|w| w.set_enable(pac::spim::vals::Enable::Enabled));
    spim.shorts().write(|w| w.set_end_start(true));
    spim.intenset().write(|w| w.set_started(true));
    // Sampling runs in hardware. Completion must not compete with MPSL's radio IRQs.
    typelevel::SERIAL20::set_priority(embassy_nrf::interrupt::Priority::P5);
    typelevel::SERIAL20::unpend();
    unsafe { typelevel::SERIAL20::enable() };

    let mut group = PpiGroup::new(group);
    let start = unsafe { Task::new_unchecked(NonNull::new(spim.tasks_start().as_ptr()).unwrap()) };
    // The first edge starts DMA. END starts subsequent blocks without waiting for the CPU.
    let route = Ppi::new_one_to_two(route, input.event_in(), start, group.task_disable_all());
    group.add_channel(&route);
    route.persist();
    group.persist();
    input.persist();
}

#[embassy_executor::task]
pub async fn run() {
    let base = CAPTURE
        .init([[0; BLOCK_BYTES]; DMA_BUFFERS])
        .as_mut_ptr()
        .cast::<u8>();
    BASE.store(base, Ordering::Release);
    let spim = pac::SPIM20;
    spim.dma().rx().ptr().write_value(base as u32);
    spim.dma()
        .rx()
        .maxcnt()
        .write(|w| w.set_maxcnt(BLOCK_BYTES as u16));
    compiler_fence(Ordering::SeqCst);
    pac::DPPIC20.chenset().write(|w| w.0 = START_ROUTE);

    let mut stream = SampleStream::new();
    let mut last = None;
    loop {
        let (sequence, block) = BLOCKS.receive().await;
        let contiguous = last.is_some_and(|previous: u32| previous.wrapping_add(1) == sequence);
        if last.is_some() && !contiguous {
            defmt::warn!("Garage RX missed a DMA block");
        }
        last = Some(sequence);
        let mut count = 0u8;
        stream.push(&block, contiguous, |frame| {
            count += 1;
            if FRAMES.try_send(frame).is_err() {
                defmt::warn!("Garage RX frame queue full");
            }
        });
        if let Some(first) = block.iter().position(|&byte| byte != 0) {
            let last = block.iter().rposition(|&byte| byte != 0).unwrap_or(first);
            let active = block[first..=last]
                .iter()
                .filter(|&&byte| byte != 0)
                .count();
            defmt::debug!(
                "Garage DMA block {=u32}: activity {=usize}..={=usize}, {=usize} active bytes, {=u8} frames",
                sequence,
                first,
                last,
                active,
                count,
            );
        }
    }
}

pub struct Sampler;

impl Handler<typelevel::SERIAL20> for Sampler {
    unsafe fn on_interrupt() {
        let spim = pac::SPIM20;
        if spim.events_started().read() == 0 {
            return;
        }
        spim.events_started().write_value(0);
        let completed = spim.events_end().read() != 0;
        spim.events_end().write_value(0);
        let sequence = STARTS.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now().as_millis() as u32;
        let elapsed = now.wrapping_sub(LAST_START_MS.swap(now, Ordering::Relaxed));
        let base = BASE.load(Ordering::Acquire);
        let next = sequence.wrapping_add(1) as usize % DMA_BUFFERS;
        // STARTED has latched the current pointer, so this write primes the next block.
        spim.dma()
            .rx()
            .ptr()
            .write_value(base.wrapping_add(next * BLOCK_BYTES) as u32);
        if !completed || sequence == 0 || elapsed >= 80 {
            // After an interrupt stall the previous pointer may have been reused by DMA.
            return;
        }
        let previous = sequence.wrapping_sub(1) as usize % DMA_BUFFERS;
        compiler_fence(Ordering::SeqCst);
        // DMA has finished this slot and the current and queued slots are distinct.
        let block = unsafe {
            base.add(previous * BLOCK_BYTES)
                .cast::<[u8; BLOCK_BYTES]>()
                .read()
        };
        let _ = BLOCKS.try_send((sequence, block));
    }
}
