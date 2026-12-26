//! The single upgrade-image subelement emitted by ota/package.py.

pub const MANUFACTURER: u16 = 0xfff1;
pub const IMAGE_TYPE: u16 = 0x5a47;
pub const PRIMARY_END: u32 = 0x0f5000;
pub const SECONDARY_END: u32 = 0x1d9000;
pub const SECONDARY_START: u32 = PRIMARY_END;
pub const TRAILER_SIZE: u32 = 0x4000;
pub const HEADER_SIZE: u32 = 0x800;
pub const MAX_IMAGE_SIZE: u32 = SECONDARY_END - SECONDARY_START - TRAILER_SIZE;
pub const WRITE_SIZE: usize = 16;

const FILE_PREFIX: usize = 62;
const OTA_MAGIC: u32 = 0x0bee_f11e;
const MCUBOOT_MAGIC: u32 = 0x96f3_b83d;
pub const MCUBOOT_TRAILER_MAGIC: [u8; WRITE_SIZE] = [
    0x10, 0x00, 0x2d, 0xe1, 0x5d, 0x29, 0x41, 0x0b, 0x8d, 0x77, 0x67, 0x9c, 0x11, 0x0f, 0x1f, 0x8a,
];

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Format,
    Offset,
    Storage,
}

pub struct Download {
    pub version: u32,
    pub size: u32,
    received: u32,
    prefix: [u8; FILE_PREFIX],
    tail: [u8; WRITE_SIZE],
    used: usize,
}

impl Download {
    pub fn new(version: u32, size: u32) -> Result<Self, Error> {
        if !(HEADER_SIZE + FILE_PREFIX as u32..=MAX_IMAGE_SIZE + FILE_PREFIX as u32).contains(&size)
        {
            return Err(Error::Format);
        }
        Ok(Self {
            version,
            size,
            received: 0,
            prefix: [0; FILE_PREFIX],
            tail: [0xff; WRITE_SIZE],
            used: 0,
        })
    }

    pub fn store(
        &mut self,
        offset: u32,
        mut bytes: &[u8],
        mut write: impl FnMut(u32, &[u8; WRITE_SIZE]) -> bool,
    ) -> Result<(), Error> {
        if offset != self.received
            || bytes.is_empty()
            || bytes.len() > (self.size - offset) as usize
        {
            return Err(Error::Offset);
        }
        if self.received < FILE_PREFIX as u32 {
            let start = self.received as usize;
            let count = (FILE_PREFIX - start).min(bytes.len());
            self.prefix[start..start + count].copy_from_slice(&bytes[..count]);
            self.received += count as u32;
            bytes = &bytes[count..];
            if self.received == FILE_PREFIX as u32 && !self.valid_prefix() {
                return Err(Error::Format);
            }
        }
        while !bytes.is_empty() {
            let count = (WRITE_SIZE - self.used).min(bytes.len());
            self.tail[self.used..self.used + count].copy_from_slice(&bytes[..count]);
            self.used += count;
            self.received += count as u32;
            bytes = &bytes[count..];
            if self.used == WRITE_SIZE || self.received == self.size {
                let start = self.received - FILE_PREFIX as u32 - self.used as u32;
                if !write(start, &self.tail) {
                    return Err(Error::Storage);
                }
                self.tail.fill(0xff);
                self.used = 0;
            }
        }
        Ok(())
    }

    pub fn complete(&self, header: &[u8; 32]) -> bool {
        // Bind the transport version to the MCUboot header to reject downgrades.
        let version = u32::from_be_bytes([header[20], header[21], header[23], header[22]]);
        self.received == self.size
            && word(&header[..4]) == MCUBOOT_MAGIC
            && half(&header[8..10]) == HEADER_SIZE as u16
            && word(&header[12..16]) > 0
            && word(&header[12..16])
                .checked_add(HEADER_SIZE)
                .and_then(|size| size.checked_add(u32::from(half(&header[10..12])) + 4))
                .is_some_and(|size| size <= self.size - FILE_PREFIX as u32)
            && word(&header[16..20]) == 0
            && word(&header[24..28]) == 0
            && version == self.version
    }

    fn valid_prefix(&self) -> bool {
        let h = &self.prefix;
        word(&h[..4]) == OTA_MAGIC
            && half(&h[4..6]) == 0x0100
            && half(&h[6..8]) == 56
            && half(&h[8..10]) == 0
            && half(&h[10..12]) == MANUFACTURER
            && half(&h[12..14]) == IMAGE_TYPE
            && word(&h[14..18]) == self.version
            && word(&h[52..56]) == self.size
            && half(&h[56..58]) == 0
            && word(&h[58..62]) == self.size - FILE_PREFIX as u32
    }
}

fn word(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes.try_into().unwrap())
}

fn half(bytes: &[u8]) -> u16 {
    u16::from_le_bytes(bytes.try_into().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_blocks_write_only_the_versioned_image_and_pad_the_final_word() {
        let version = 0x0102_0304u32;
        let mut image = [0; HEADER_SIZE as usize + 19];
        image[..4].copy_from_slice(&MCUBOOT_MAGIC.to_le_bytes());
        image[8..10].copy_from_slice(&(HEADER_SIZE as u16).to_le_bytes());
        image[12..16].copy_from_slice(&15u32.to_le_bytes());
        image[20..24].copy_from_slice(&[1, 2, 4, 3]);

        let mut file = [0; FILE_PREFIX + HEADER_SIZE as usize + 19];
        let size = file.len() as u32;
        file[..4].copy_from_slice(&OTA_MAGIC.to_le_bytes());
        file[4..6].copy_from_slice(&0x0100u16.to_le_bytes());
        file[6..8].copy_from_slice(&56u16.to_le_bytes());
        file[10..12].copy_from_slice(&MANUFACTURER.to_le_bytes());
        file[12..14].copy_from_slice(&IMAGE_TYPE.to_le_bytes());
        file[14..18].copy_from_slice(&version.to_le_bytes());
        file[52..56].copy_from_slice(&size.to_le_bytes());
        file[58..62].copy_from_slice(&(image.len() as u32).to_le_bytes());
        file[FILE_PREFIX..].copy_from_slice(&image);

        let mut download = Download::new(version, size).unwrap();
        let mut slot = [0; HEADER_SIZE as usize + 32];
        assert_eq!(download.store(1, &[0], |_, _| true), Err(Error::Offset));
        for (i, part) in file.chunks(31).enumerate() {
            download
                .store((i * 31) as u32, part, |start, bytes| {
                    assert_eq!(start % WRITE_SIZE as u32, 0);
                    slot[start as usize..start as usize + WRITE_SIZE].copy_from_slice(bytes);
                    true
                })
                .unwrap();
        }
        assert_eq!(&slot[..image.len()], &image);
        assert_eq!(&slot[image.len()..], &[0xff; 13]);
        assert!(download.complete(slot[..32].try_into().unwrap()));
        slot[20] = 0;
        assert!(!download.complete(slot[..32].try_into().unwrap()));
        assert!(Download::new(version, u32::MAX).is_err());
    }
}
