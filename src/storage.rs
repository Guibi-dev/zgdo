use core::cell::RefCell;
use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

use cortex_m::peripheral::NVIC;
use embassy_nrf::interrupt::GRTC_3;
use embassy_nrf::rramc::{FLASH_SIZE, PAGE_SIZE};
use embedded_storage::nor_flash::{ErrorType, NorFlash, ReadNorFlash};
use nrf_mpsl::{Flash, FlashError, raw};
use panweave_storage::{
    Key, Kind, Storage, StorageError,
    nor_flash::{NorFlashStore, SharedNorFlash},
};
use static_cell::StaticCell;

pub type SharedRram = SharedNorFlash<'static, MpslRram>;
pub type ZigbeeStorage = NorFlashStore<SharedRram>;
pub type GarageStorage = NorFlashStore<SharedRram>;

static RRAM: StaticCell<RefCell<MpslRram>> = StaticCell::new();

unsafe extern "C" {
    static __zigbee_storage_start: u8;
    static __zigbee_storage_end: u8;
    static __garage_storage_start: u8;
    static __garage_storage_end: u8;
}

pub fn open(
    flash: Flash<'static>,
) -> Result<
    (
        ZigbeeStorage,
        Result<GarageStorage, StorageError>,
        SharedRram,
    ),
    StorageError,
> {
    let flash = SharedNorFlash::new(RRAM.init(RefCell::new(MpslRram(flash))));
    let start = (&raw const __zigbee_storage_start) as u32;
    let end = (&raw const __zigbee_storage_end) as u32;
    let mut store = NorFlashStore::new(flash, start, end - start)?;
    let key = Key::single(Kind::NetworkKeys);
    let mut record = [0; 3];
    // After leaving, Panweave 0.5.1 can persist a valid empty key table
    // alongside the NIB. Restore expects an absent record in that case.
    match store.load(key, &mut record) {
        Ok(Some(3)) if record == [1, 0xff, 0] => store.erase(key)?,
        Ok(_) | Err(StorageError::BufferTooSmall) => {}
        Err(error) => return Err(error),
    }
    let start = (&raw const __garage_storage_start) as u32;
    let end = (&raw const __garage_storage_end) as u32;
    let garage = NorFlashStore::new(flash, start, end - start);
    Ok((store, garage, flash))
}

pub struct MpslRram(Flash<'static>);

impl ErrorType for MpslRram {
    type Error = FlashError;
}

impl ReadNorFlash for MpslRram {
    const READ_SIZE: usize = 1;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        self.0.read(offset, bytes)
    }

    fn capacity(&self) -> usize {
        FLASH_SIZE
    }
}

impl NorFlash for MpslRram {
    const WRITE_SIZE: usize = 16;
    const ERASE_SIZE: usize = PAGE_SIZE;

    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        finish_in_timeslot(self.0.write(offset, bytes))
    }

    fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        if from > to || to as usize > FLASH_SIZE {
            return Err(FlashError::OutOfBounds);
        }
        if !(from as usize).is_multiple_of(PAGE_SIZE) || !(to as usize).is_multiple_of(PAGE_SIZE) {
            return Err(FlashError::Unaligned);
        }
        // RRAM erases are writes of 0xff. Avoid rewriting pages already erased,
        // including the entire partition the first time the store is opened.
        let mut page = [0; PAGE_SIZE];
        for start in (from..to).step_by(PAGE_SIZE) {
            self.0.read(start, &mut page)?;
            if page.iter().any(|&byte| byte != 0xff) {
                finish_in_timeslot(self.0.erase(start, start + PAGE_SIZE as u32))?;
            }
        }
        Ok(())
    }
}

fn finish_in_timeslot(
    operation: impl Future<Output = Result<(), FlashError>>,
) -> Result<(), FlashError> {
    let mut operation = pin!(operation);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        // nrf-mpsl 0.4.0 masks TIMER10 while borrowing its flash state,
        // but GRTC_3 can also deliver the timeslot callback on nRF54L.
        NVIC::mask(GRTC_3);
        cortex_m::asm::dsb();
        cortex_m::asm::isb();
        let progress = operation.as_mut().poll(&mut cx);
        // MPSL enables this IRQ at initialization. Pending timeslots must
        // run between polls so they can advance the operation.
        unsafe { NVIC::unmask(GRTC_3) };
        match progress {
            Poll::Ready(result) => return result,
            Poll::Pending => {
                // Panweave reserves security counters synchronously. Both this
                // caller and the normal MPSL task run on the thread executor, so
                // that task cannot reenter MPSL here. IRQs must remain enabled.
                unsafe { raw::mpsl_low_priority_process() };
            }
        }
    }
}
