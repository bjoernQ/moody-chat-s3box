//! Persists the distilled long-term memory in flash.
//!
//! The memory is a single record `MAGIC | len | crc32 | utf8 text` at the start
//! of the `nvs` data partition. ESP-IDF's NVS library is not used by this
//! firmware, so the partition is free to use as raw storage.

use alloc::string::String;
use alloc::vec::Vec;
use esp_bootloader_esp_idf::partitions::{
    self, DataPartitionSubType, PartitionType, PARTITION_TABLE_MAX_LEN,
};
use esp_hal::flash::{Config, Error, Flash};
use esp_hal::peripherals::FLASH;
use esp_hal::Blocking;

use crate::println;

const MAGIC: u32 = u32::from_le_bytes(*b"MEM1");
const HEADER_LEN: usize = 12;
/// Upper bound for the stored text; the distillation prompt asks for much less.
pub const MAX_MEMORY_LEN: usize = 3000;

pub struct MemoryStore {
    flash: Flash<'static, Blocking>,
    offset: u32,
}

impl MemoryStore {
    /// Locates the `nvs` partition. Returns `None` if the partition table has none.
    pub fn new(flash: FLASH<'static>) -> Option<Self> {
        // Default config parks the other core around flash operations.
        let mut flash = match Flash::new(flash, Config::default()) {
            Ok(flash) => flash,
            Err(e) => {
                println!("flash init failed: {:?}", e);
                return None;
            }
        };
        let mut table_buffer = [0u8; PARTITION_TABLE_MAX_LEN];
        let table = partitions::read_partition_table(&mut flash, &mut table_buffer).ok()?;
        let nvs = table
            .find_partition(PartitionType::Data(DataPartitionSubType::Nvs))
            .ok()??;
        if (nvs.len() as usize) < HEADER_LEN + MAX_MEMORY_LEN {
            return None;
        }
        let offset = nvs.offset();
        println!("Memory stored at flash offset {:#x}", offset);
        Some(Self { flash, offset })
    }

    /// Returns the stored memory, or an empty string if there is none.
    pub fn load(&mut self) -> String {
        let mut header = [0u8; HEADER_LEN];
        if read_bytes(&mut self.flash, self.offset, &mut header).is_err() {
            return String::new();
        }
        let field = |i: usize| u32::from_le_bytes(header[i * 4..i * 4 + 4].try_into().unwrap());
        let (magic, len, crc) = (field(0), field(1) as usize, field(2));
        if magic != MAGIC || len > MAX_MEMORY_LEN {
            return String::new();
        }

        let mut data = alloc::vec![0u8; len];
        if read_bytes(&mut self.flash, self.offset + HEADER_LEN as u32, &mut data).is_err()
            || crc32(&data) != crc
        {
            println!("stored memory is corrupt, starting fresh");
            return String::new();
        }
        String::from_utf8(data).unwrap_or_default()
    }

    pub fn store(&mut self, text: &str) -> Result<(), Error> {
        let mut end = text.len().min(MAX_MEMORY_LEN);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let data = &text.as_bytes()[..end];

        let mut record = Vec::with_capacity(HEADER_LEN + data.len());
        record.extend_from_slice(&MAGIC.to_le_bytes());
        record.extend_from_slice(&(data.len() as u32).to_le_bytes());
        record.extend_from_slice(&crc32(data).to_le_bytes());
        record.extend_from_slice(data);

        // One sector covers the record. Read-modify-write keeps the rest of the sector.
        const SECTOR: u32 = <Flash<'static, Blocking>>::SECTOR_SIZE;
        let mut sector = [0u32; (SECTOR / 4) as usize];
        let sector_base = self.offset & !(SECTOR - 1);
        self.flash.read(sector_base, &mut sector)?;
        let start = (self.offset - sector_base) as usize;
        // SAFETY: `sector` is a contiguous `[u32]` and every bit pattern is a valid `u8`.
        let bytes = unsafe {
            core::slice::from_raw_parts_mut(sector.as_mut_ptr().cast::<u8>(), SECTOR as usize)
        };
        bytes[start..start + record.len()].copy_from_slice(&record);

        // SAFETY: this range is the `nvs` data partition, not the mapped application image.
        unsafe {
            self.flash.erase(sector_base, sector_base + SECTOR)?;
            self.flash.write(sector_base, &sector)?;
        }
        Ok(())
    }
}

fn read_bytes(
    flash: &mut Flash<'static, Blocking>,
    offset: u32,
    mut dst: &mut [u8],
) -> Result<(), Error> {
    let mut buf = [0u32; 16];
    let mut address = offset;
    while !dst.is_empty() {
        let lead = (address % 4) as usize;
        let len = dst.len().min(buf.len() * 4 - lead);
        let words = (lead + len).div_ceil(4);
        flash.read(address - lead as u32, &mut buf[..words])?;
        // SAFETY: the initialized prefix of `buf` is a valid byte slice.
        let bytes = unsafe { core::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), words * 4) };
        dst[..len].copy_from_slice(&bytes[lead..lead + len]);
        dst = &mut dst[len..];
        address += len as u32;
    }
    Ok(())
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in data {
        crc ^= *byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}
