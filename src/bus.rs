use embassy_time::{Duration, Timer, block_for};
use embedded_hal::digital::{InputPin, OutputPin};
use embedded_hal_async::{digital::Wait, spi::*};

const NAK: u8 = 0x15;

/// Access to the module hardware. [`Pins`] implements it for the SPI bus and the pins.
///
/// A test can implement it with a mock module.
#[allow(async_fn_in_trait)]
pub trait Bus {
    /// Error type of the bus.
    type Error: core::fmt::Debug;

    /// Reset the module and wake it up.
    async fn reset(&mut self);

    /// Read the 4 byte prompt that the module sends after a reset. Returns the length.
    async fn read_prompt(&mut self, prompt: &mut [u8]) -> Result<usize, Self::Error>;

    /// Wait until the module is ready, then send the parts as one transfer.
    /// An odd number of bytes is padded with `\n`.
    async fn write(&mut self, parts: &[&[u8]]) -> Result<(), Self::Error>;

    /// Wait until the module is ready, then read a reply. Returns the length.
    async fn read(&mut self, response: &mut [u8]) -> Result<usize, Self::Error>;
}

/// Error of the [`Pins`] bus.
#[derive(Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum PinError<SPI, CS, READY> {
    /// Chip select error
    Cs(CS),
    /// SPI error
    Spi(SPI),
    /// Ready pin error
    Ready(READY),
}

/// The SPI bus and the pins of the module. It implements [`Bus`].
pub struct Pins<SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8>,
    CS: OutputPin,
    RESET: OutputPin,
    WAKEUP: OutputPin,
    READY: InputPin + Wait,
{
    spi: SPI,
    cs: CS,
    reset: RESET,
    wakeup: WAKEUP,
    ready: READY,
}

type BusErr<SPI, CS, READY> = PinError<
    <SPI as embedded_hal_async::spi::ErrorType>::Error,
    <CS as embedded_hal::digital::ErrorType>::Error,
    <READY as embedded_hal::digital::ErrorType>::Error,
>;

impl<SPI, CS, RESET, WAKEUP, READY> Pins<SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8>,
    CS: OutputPin,
    RESET: OutputPin,
    WAKEUP: OutputPin,
    READY: InputPin + Wait,
{
    /// Create the bus from the SPI peripheral and the pins.
    pub fn new(spi: SPI, cs: CS, reset: RESET, wakeup: WAKEUP, ready: READY) -> Self {
        Self {
            spi,
            cs,
            reset,
            wakeup,
            ready,
        }
    }

    async fn wait_ready(&mut self) -> Result<(), BusErr<SPI, CS, READY>> {
        // Level-sensitive wait: an edge can be missed between the level check and the wait.
        self.ready.wait_for_high().await.map_err(PinError::Ready)
    }

    async fn transfer(spi: &mut SPI, xfer: &mut [u8; 2]) -> Result<(), BusErr<SPI, CS, READY>> {
        spi.transfer_in_place(xfer).await.map_err(PinError::Spi)
    }
}

impl<SPI, CS, RESET, WAKEUP, READY> Bus for Pins<SPI, CS, RESET, WAKEUP, READY>
where
    SPI: SpiBus<u8>,
    CS: OutputPin,
    RESET: OutputPin,
    WAKEUP: OutputPin,
    READY: InputPin + Wait,
{
    type Error = BusErr<SPI, CS, READY>;

    async fn reset(&mut self) {
        self.reset.set_low().ok().unwrap();
        Timer::after(Duration::from_millis(50)).await;
        self.reset.set_high().ok().unwrap();
        Timer::after(Duration::from_millis(50)).await;

        self.wakeup.set_low().ok().unwrap();
        Timer::after(Duration::from_millis(50)).await;
        self.wakeup.set_high().ok().unwrap();
        Timer::after(Duration::from_millis(50)).await;
    }

    async fn read_prompt(&mut self, prompt: &mut [u8]) -> Result<usize, Self::Error> {
        let mut pos = 0;

        self.wait_ready().await?;
        let _cs = CsGuard::new(&mut self.cs).map_err(PinError::Cs)?;
        loop {
            if self.ready.is_low().map_err(PinError::Ready)? || pos >= prompt.len() {
                break;
            }

            let mut chunk = [0x0A, 0x0A];
            Self::transfer(&mut self.spi, &mut chunk).await?;

            // reverse order going from 16 -> 2*8 bits
            if chunk[1] != NAK {
                prompt[pos] = chunk[1];
                pos += 1;
            }
            if chunk[0] != NAK {
                prompt[pos] = chunk[0];
                pos += 1;
            }
        }
        Ok(pos)
    }

    async fn write(&mut self, parts: &[&[u8]]) -> Result<(), Self::Error> {
        self.wait_ready().await?;
        let _cs = CsGuard::new(&mut self.cs).map_err(PinError::Cs)?;
        for bytes in parts {
            // 16-bit words, swapped. An odd last byte is padded with `\n`.
            for chunk in bytes.chunks(2) {
                let mut xfer = [if chunk.len() == 2 { chunk[1] } else { 0x0A }, chunk[0]];
                Self::transfer(&mut self.spi, &mut xfer).await?;
            }
        }
        Ok(())
    }

    async fn read(&mut self, response: &mut [u8]) -> Result<usize, Self::Error> {
        let mut pos = 0;

        self.wait_ready().await?;
        let _cs = CsGuard::new(&mut self.cs).map_err(PinError::Cs)?;

        while self.ready.is_high().map_err(PinError::Ready)? && response.len() - pos > 0 {
            let mut xfer: [u8; 2] = [0x0A, 0x0A];
            Self::transfer(&mut self.spi, &mut xfer).await?;

            if xfer[0] == NAK {
                block_for(Duration::from_micros(1));
            }

            if !self.ready.is_high().map_err(PinError::Ready)? && xfer[0] == NAK {
                if xfer[1] != NAK {
                    response[pos] = xfer[1];
                    pos += 1;
                }
                break;
            }
            response[pos] = xfer[1];
            pos += 1;

            response[pos] = xfer[0];
            pos += 1;
        }
        Ok(pos)
    }
}

struct CsGuard<'a, CS: OutputPin + 'a> {
    cs: &'a mut CS,
}

impl<'a, CS: OutputPin + 'a> CsGuard<'a, CS> {
    fn new(cs: &'a mut CS) -> Result<Self, CS::Error> {
        cs.set_low()?;
        block_for(Duration::from_micros(1000));
        Ok(Self { cs })
    }
}

impl<'a, CS: OutputPin + 'a> Drop for CsGuard<'a, CS> {
    fn drop(&mut self) {
        let _ = self.cs.set_high();
        block_for(Duration::from_micros(15));
    }
}
