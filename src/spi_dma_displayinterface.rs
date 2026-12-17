//! DMA SPI display interface for [`mipidsi::interface::Interface`].
//!
//! Batches pixel data through esp-hal SPI DMA with double-buffering for large transfers.
//! Suitable for mipidsi and other display drivers that speak SPI + D/C.

use core::cell::RefCell;
use core::convert::Infallible;
use core::ptr::addr_of_mut;

use esp_hal::{
    dma::{
        aligned::{DmaAlignedMut, InternalMemory},
        DmaDescriptor, DmaTxBuf,
    },
    gpio::Output,
    spi::master::SpiDmaTransfer,
};
use mipidsi::interface::{Interface, InterfaceKind};

const DMA_BUFFER_SIZE: usize = 8912;
type SpiDma<'d> = esp_hal::spi::master::SpiDma<'d, esp_hal::Blocking>;

/// SPI display interface.
///
/// This combines the SPI peripheral and a data/command as well as a chip-select pin.
pub struct SPIInterface<'d> {
    avg_data_len_hint: usize,
    spi: RefCell<Option<SpiDma<'d>>>,
    transfer: RefCell<Option<SpiDmaTransfer<'d, esp_hal::Blocking, DmaTxBuf>>>,
    dc: Output<'d>,
    cs: Option<Output<'d>>,
}

#[allow(unused)]
impl<'d> SPIInterface<'d> {
    pub fn new(avg_data_len_hint: usize, spi: SpiDma<'d>, dc: Output<'d>, cs: Output<'d>) -> Self {
        Self {
            avg_data_len_hint,
            spi: RefCell::new(Some(spi)),
            transfer: RefCell::new(None),
            dc,
            cs: Some(cs),
        }
    }

    fn finish_inflight(&mut self) {
        if let Some(transfer) = self.transfer.take() {
            let (reclaimed_spi, _) = transfer.wait();
            self.spi.replace(Some(reclaimed_spi));
        }
    }

    fn set_cs(&mut self, selected: bool) {
        if let Some(cs) = self.cs.as_mut() {
            if selected {
                cs.set_low();
            } else {
                cs.set_high();
            }
        }
    }

    fn write_slice(&mut self, data: &[u8]) {
        let mut offset = 0;
        while offset < data.len() {
            let mut buffer = dma_buffer1();
            let len = (data.len() - offset).min(DMA_BUFFER_SIZE);
            buffer[..len].copy_from_slice(&data[offset..offset + len]);
            let mut dma_buffer = DmaTxBuf::new(descriptors(), buffer).unwrap();
            dma_buffer.set_length(len);
            let transfer = self
                .spi
                .take()
                .unwrap()
                .write_buffer(len, dma_buffer)
                .unwrap();
            let (reclaimed_spi, _) = transfer.wait();
            self.spi.replace(Some(reclaimed_spi));
            offset += len;
        }
    }

    fn write_pixels<const N: usize>(&mut self, mut pixels: impl Iterator<Item = [u8; N]>) {
        if N == 0 {
            return;
        }

        let mut chunk_limit = self.avg_data_len_hint % DMA_BUFFER_SIZE;
        if chunk_limit < N {
            chunk_limit = DMA_BUFFER_SIZE;
        }

        let mut spi = Some(self.spi.take().unwrap());
        let mut current_buffer = 0;
        let mut transfer: Option<SpiDmaTransfer<'d, esp_hal::Blocking, DmaTxBuf>> = None;
        loop {
            let mut buffer = if current_buffer == 0 {
                dma_buffer1()
            } else {
                dma_buffer2()
            };
            let mut idx = 0;
            while idx + N <= chunk_limit {
                match pixels.next() {
                    Some(pixel) => {
                        buffer[idx..idx + N].copy_from_slice(&pixel);
                        idx += N;
                    }
                    None => break,
                }
            }
            chunk_limit = DMA_BUFFER_SIZE;

            if let Some(inflight) = transfer.take() {
                if idx > 0 {
                    let (reclaimed_spi, _) = inflight.wait();
                    spi = Some(reclaimed_spi);
                } else {
                    // Last transaction is still in flight; the next call waits for it.
                    self.transfer.replace(Some(inflight));
                }
            }

            if idx > 0 {
                let mut dma_buffer = DmaTxBuf::new(descriptors(), buffer).unwrap();
                dma_buffer.set_length(idx);
                transfer = Some(spi.take().unwrap().write_buffer(idx, dma_buffer).unwrap());
                current_buffer = (current_buffer + 1) % 2;
            } else {
                if let Some(idle) = spi.take() {
                    self.spi.replace(Some(idle));
                }
                break;
            }
        }
    }
}

pub fn new_no_cs<'d>(
    avg_data_len_hint: usize,
    spi: SpiDma<'d>,
    dc: Output<'d>,
) -> SPIInterface<'d> {
    SPIInterface {
        avg_data_len_hint,
        spi: RefCell::new(Some(spi)),
        transfer: RefCell::new(None),
        dc,
        cs: None,
    }
}

impl<'d> Interface for SPIInterface<'d> {
    type Word = u8;
    type Error = Infallible;

    const KIND: InterfaceKind = InterfaceKind::Serial4Line;

    fn send_command(&mut self, command: u8, args: &[u8]) -> Result<(), Self::Error> {
        self.finish_inflight();
        self.set_cs(true);
        self.dc.set_low();
        self.write_slice(&[command]);
        if !args.is_empty() {
            self.dc.set_high();
            self.write_slice(args);
        }
        self.set_cs(false);
        Ok(())
    }

    fn send_pixels<const N: usize>(
        &mut self,
        pixels: impl IntoIterator<Item = [Self::Word; N]>,
    ) -> Result<(), Self::Error> {
        self.finish_inflight();
        self.set_cs(true);
        self.dc.set_high();
        self.write_pixels(pixels.into_iter());
        self.set_cs(false);
        Ok(())
    }

    fn send_repeated_pixel<const N: usize>(
        &mut self,
        pixel: [Self::Word; N],
        count: u32,
    ) -> Result<(), Self::Error> {
        self.send_pixels(core::iter::repeat_n(pixel, count as usize))
    }
}

fn descriptors() -> DmaAlignedMut<'static, [DmaDescriptor]> {
    static mut DESCRIPTORS: InternalMemory<[DmaDescriptor; 8 * 3]> =
        InternalMemory::new([DmaDescriptor::EMPTY; 8 * 3]);
    unsafe { (&mut *addr_of_mut!(DESCRIPTORS)).get_mut().unsize() }
}

fn dma_buffer1() -> DmaAlignedMut<'static, [u8]> {
    static mut BUFFER: InternalMemory<[u8; DMA_BUFFER_SIZE]> =
        InternalMemory::new([0u8; DMA_BUFFER_SIZE]);
    unsafe { (&mut *addr_of_mut!(BUFFER)).get_mut().unsize() }
}

fn dma_buffer2() -> DmaAlignedMut<'static, [u8]> {
    static mut BUFFER: InternalMemory<[u8; DMA_BUFFER_SIZE]> =
        InternalMemory::new([0u8; DMA_BUFFER_SIZE]);
    unsafe { (&mut *addr_of_mut!(BUFFER)).get_mut().unsize() }
}
