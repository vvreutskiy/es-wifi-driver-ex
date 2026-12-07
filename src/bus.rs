use embassy_time::{Duration, Instant, Timer, block_for, with_timeout};
use embedded_hal::digital::{InputPin, OutputPin};
use embedded_hal_async::{digital::Wait, spi::*};

const NAK: u8 = 0x15;

/// How many bytes `read` drops when a reply is longer than the buffer. A module that sends more
/// is not a module that sends a long reply (about 100 scan lines): `read` returns `Timeout`.
const MAX_DROPPED: usize = 8192;

/// Access to the module hardware. [`Pins`] implements it for the SPI bus and the pins.
///
/// A test can implement it with a mock module.
#[allow(async_fn_in_trait)]
pub trait Bus {
    /// Error type of the bus.
    type Error: core::fmt::Debug;

    /// Reset the module and wake it up. Returns an error when a pin fails.
    async fn reset(&mut self) -> Result<(), Self::Error>;

    /// Read the 4 byte prompt that the module sends after a reset. Returns the length.
    /// Stuffing words are skipped. Returns an error after the ready timeout (`Pins`: `Timeout`).
    async fn read_prompt(&mut self, prompt: &mut [u8]) -> Result<usize, Self::Error>;

    /// Returns `true` when the error means that the module does not answer (a timeout): the
    /// driver then resets it. The default is `false`.
    fn is_timeout(_error: &Self::Error) -> bool {
        false
    }

    /// Wait until the module is ready, then send the parts as one transfer.
    /// An odd number of bytes is padded with `\n`.
    async fn write(&mut self, parts: &[&[u8]]) -> Result<(), Self::Error>;

    /// Wait until the module is ready, then read a reply. Returns the length.
    /// Stuffing words (two 0x15 bytes) before the reply are skipped. After the reply starts,
    /// 0x15 bytes are data. 0x15 bytes after the final `> ` are padding or stuffing: they are
    /// removed.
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
    /// The reset or wakeup pin failed. The pin error is dropped: the two pins have different error types.
    Reset,
    /// The ready pin did not go high in time, or a reply had more than 8 KB that did not fit. The module may be dead: the driver resets it.
    Timeout,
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
    ready_timeout: Duration,
}

/// How long to wait for the ready pin. The slowest command is the join, with its retries.
const READY_TIMEOUT: Duration = Duration::from_secs(60);

type BusErr<SPI, CS, READY> = PinError<
    <SPI as ErrorType>::Error,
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
    /// Create the bus from the SPI peripheral and the pins. Waiting for the ready pin ends with
    /// [`PinError::Timeout`] after 60 s. Change it with [`Pins::with_ready_timeout`].
    pub fn new(spi: SPI, cs: CS, reset: RESET, wakeup: WAKEUP, ready: READY) -> Self {
        Self {
            spi,
            cs,
            reset,
            wakeup,
            ready,
            ready_timeout: READY_TIMEOUT,
        }
    }

    /// Change how long to wait for the ready pin. Keep it above the join time and the write timeout.
    pub fn with_ready_timeout(mut self, timeout: Duration) -> Self {
        self.ready_timeout = timeout;
        self
    }

    async fn wait_ready(&mut self) -> Result<(), BusErr<SPI, CS, READY>> {
        // Level-sensitive wait: an edge can be missed between the level check and the wait.
        match with_timeout(self.ready_timeout, self.ready.wait_for_high()).await {
            Ok(level) => level.map_err(PinError::Ready),
            Err(_) => Err(PinError::Timeout),
        }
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

    fn is_timeout(error: &Self::Error) -> bool {
        matches!(error, PinError::Timeout)
    }

    async fn reset(&mut self) -> Result<(), Self::Error> {
        self.reset.set_low().map_err(|_| PinError::Reset)?;
        Timer::after(Duration::from_millis(50)).await;
        self.reset.set_high().map_err(|_| PinError::Reset)?;
        Timer::after(Duration::from_millis(50)).await;

        self.wakeup.set_low().map_err(|_| PinError::Reset)?;
        Timer::after(Duration::from_millis(50)).await;
        self.wakeup.set_high().map_err(|_| PinError::Reset)?;
        Timer::after(Duration::from_millis(50)).await;
        Ok(())
    }

    async fn read_prompt(&mut self, prompt: &mut [u8]) -> Result<usize, Self::Error> {
        let mut pos = 0;

        self.wait_ready().await?;
        let _cs = CsGuard::new(&mut self.cs).map_err(PinError::Cs)?;
        let start = Instant::now();
        loop {
            if self.ready.is_low().map_err(PinError::Ready)? || pos >= prompt.len() {
                break;
            }

            let mut chunk = [0x0A, 0x0A];
            Self::transfer(&mut self.spi, &mut chunk).await?;

            // Stuffing after a reset: the module holds READY high with no data yet.
            if chunk == [NAK, NAK] {
                if start.elapsed() > self.ready_timeout {
                    return Err(PinError::Timeout);
                }
                yield_now().await;
                continue;
            }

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
        {
            let _cs = CsGuard::new(&mut self.cs).map_err(PinError::Cs)?;
            for bytes in parts {
                // 16-bit words, swapped. An odd last byte is padded with `\n`.
                for chunk in bytes.chunks(2) {
                    let mut xfer = [if chunk.len() == 2 { chunk[1] } else { 0x0A }, chunk[0]];
                    Self::transfer(&mut self.spi, &mut xfer).await?;
                }
            }
        }
        // The module needs some time to pull the ready pin low after a command. Wait for it, or
        // the next wait for a high level returns at once and the read starts too early. The
        // reply then comes in the reads of the next commands. When the pin was low already,
        // this costs up to the wait time.
        let _ = with_timeout(Duration::from_millis(5), self.ready.wait_for_low()).await;
        Ok(())
    }

    async fn read(&mut self, response: &mut [u8]) -> Result<usize, Self::Error> {
        let mut pos = 0;

        self.wait_ready().await?;
        let _cs = CsGuard::new(&mut self.cs).map_err(PinError::Cs)?;

        let start = Instant::now();
        let mut dropped = 0;
        let mut started = false;
        while self.ready.is_high().map_err(PinError::Ready)? {
            let mut xfer: [u8; 2] = [0x0A, 0x0A];
            Self::transfer(&mut self.spi, &mut xfer).await?;

            // Before the reply, a word of two NAK bytes is stuffing: the module holds the ready
            // pin high, but it has no data yet. Do not keep it, or the real reply is lost. After
            // the first data word, such a word is data.
            if !started && xfer == [NAK, NAK] {
                if start.elapsed() > self.ready_timeout {
                    return Err(PinError::Timeout);
                }
                yield_now().await;
                continue;
            }
            started = true;

            // Bytes past the end of the buffer are dropped: left in the module, they corrupt the
            // next reply. A module that sends data without end is cut off at MAX_DROPPED.
            for b in [xfer[1], xfer[0]] {
                if pos < response.len() {
                    response[pos] = b;
                    pos += 1;
                } else {
                    dropped += 1;
                }
            }
            if dropped > MAX_DROPPED {
                return Err(PinError::Timeout);
            }
        }
        // Trim only after the final `> `: a reply cut at the buffer end can end in a data 0x15.
        let mut end = pos;
        while end > 0 && response[end - 1] == NAK {
            end -= 1;
        }
        if response[..end].ends_with(b"> ") {
            pos = end;
        }
        Ok(pos)
    }
}

/// Give way once. The SPI transfer is ready at once on the board, so a stuffing loop never gives
/// way: an outer `with_timeout` never fired, and a hung module held the bus until the ready timeout.
async fn yield_now() {
    let mut yielded = false;
    core::future::poll_fn(|cx| {
        if yielded {
            core::task::Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            core::task::Poll::Pending
        }
    })
    .await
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

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use core::convert::Infallible;
    use embassy_futures::block_on;
    use embedded_hal::digital::ErrorType as PinErrorType;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    type Queue = Rc<RefCell<VecDeque<[u8; 2]>>>;

    #[derive(Default)]
    struct Spi {
        sent: Vec<[u8; 2]>,
        /// Words that the module sends. Without a queue, the words stay as they are.
        incoming: Option<Queue>,
        /// The module sends stuffing words forever.
        stuff: bool,
    }

    impl ErrorType for Spi {
        type Error = Infallible;
    }

    impl SpiBus<u8> for Spi {
        async fn read(&mut self, _words: &mut [u8]) -> Result<(), Infallible> {
            Ok(())
        }
        async fn write(&mut self, _words: &[u8]) -> Result<(), Infallible> {
            Ok(())
        }
        async fn transfer(&mut self, _read: &mut [u8], _write: &[u8]) -> Result<(), Infallible> {
            Ok(())
        }
        async fn transfer_in_place(&mut self, words: &mut [u8]) -> Result<(), Infallible> {
            if self.stuff {
                words.copy_from_slice(&[NAK, NAK]);
            } else if let Some(word) = self
                .incoming
                .as_ref()
                .and_then(|q| q.borrow_mut().pop_front())
            {
                words.copy_from_slice(&word);
            } else {
                self.sent.push([words[0], words[1]]);
            }
            Ok(())
        }
        async fn flush(&mut self) -> Result<(), Infallible> {
            Ok(())
        }
    }

    struct Out;

    impl PinErrorType for Out {
        type Error = Infallible;
    }

    impl OutputPin for Out {
        fn set_low(&mut self) -> Result<(), Infallible> {
            Ok(())
        }
        fn set_high(&mut self) -> Result<(), Infallible> {
            Ok(())
        }
    }

    /// A ready pin that is always high, or never high.
    struct Ready(bool);

    impl PinErrorType for Ready {
        type Error = Infallible;
    }

    impl InputPin for Ready {
        fn is_high(&mut self) -> Result<bool, Infallible> {
            Ok(self.0)
        }
        fn is_low(&mut self) -> Result<bool, Infallible> {
            Ok(!self.0)
        }
    }

    impl Wait for Ready {
        async fn wait_for_high(&mut self) -> Result<(), Infallible> {
            if self.0 {
                Ok(())
            } else {
                core::future::pending().await
            }
        }
        async fn wait_for_low(&mut self) -> Result<(), Infallible> {
            Ok(())
        }
        async fn wait_for_rising_edge(&mut self) -> Result<(), Infallible> {
            Ok(())
        }
        async fn wait_for_falling_edge(&mut self) -> Result<(), Infallible> {
            Ok(())
        }
        async fn wait_for_any_edge(&mut self) -> Result<(), Infallible> {
            Ok(())
        }
    }

    /// A ready pin that is high while the module has words to send.
    struct Scripted(Queue);

    impl PinErrorType for Scripted {
        type Error = Infallible;
    }

    impl InputPin for Scripted {
        fn is_high(&mut self) -> Result<bool, Infallible> {
            Ok(!self.0.borrow().is_empty())
        }
        fn is_low(&mut self) -> Result<bool, Infallible> {
            Ok(self.0.borrow().is_empty())
        }
    }

    impl Wait for Scripted {
        async fn wait_for_high(&mut self) -> Result<(), Infallible> {
            if self.0.borrow().is_empty() {
                core::future::pending().await
            }
            Ok(())
        }
        async fn wait_for_low(&mut self) -> Result<(), Infallible> {
            Ok(())
        }
        async fn wait_for_rising_edge(&mut self) -> Result<(), Infallible> {
            Ok(())
        }
        async fn wait_for_falling_edge(&mut self) -> Result<(), Infallible> {
            Ok(())
        }
        async fn wait_for_any_edge(&mut self) -> Result<(), Infallible> {
            Ok(())
        }
    }

    /// The words of a reply: the second byte of a word comes first, a last odd byte gets NAK.
    fn words(bytes: &[u8]) -> Vec<[u8; 2]> {
        bytes
            .chunks(2)
            .map(|c| [if c.len() == 2 { c[1] } else { NAK }, c[0]])
            .collect()
    }

    /// A module that sends the given words and then drops the ready pin.
    fn module(words: Vec<[u8; 2]>) -> Pins<Spi, Out, Out, Out, Scripted> {
        let queue: Queue = Rc::new(RefCell::new(words.into()));
        let spi = Spi {
            incoming: Some(queue.clone()),
            ..Spi::default()
        };
        Pins::new(spi, Out, Out, Out, Scripted(queue)).with_ready_timeout(Duration::from_millis(50))
    }

    /// A ready pin that is always high. It records the waits.
    struct Logged(Rc<RefCell<Vec<&'static str>>>);

    impl PinErrorType for Logged {
        type Error = Infallible;
    }

    impl InputPin for Logged {
        fn is_high(&mut self) -> Result<bool, Infallible> {
            Ok(true)
        }
        fn is_low(&mut self) -> Result<bool, Infallible> {
            Ok(false)
        }
    }

    impl Wait for Logged {
        async fn wait_for_high(&mut self) -> Result<(), Infallible> {
            self.0.borrow_mut().push("high");
            Ok(())
        }
        async fn wait_for_low(&mut self) -> Result<(), Infallible> {
            self.0.borrow_mut().push("low");
            Ok(())
        }
        async fn wait_for_rising_edge(&mut self) -> Result<(), Infallible> {
            Ok(())
        }
        async fn wait_for_falling_edge(&mut self) -> Result<(), Infallible> {
            Ok(())
        }
        async fn wait_for_any_edge(&mut self) -> Result<(), Infallible> {
            Ok(())
        }
    }

    #[test]
    fn a_command_waits_for_the_ready_pin_to_fall_before_the_read_waits_for_it_to_rise() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let mut bus = Pins::new(Spi::default(), Out, Out, Out, Logged(log.clone()));
        let mut response = [0u8; 4];

        block_on(bus.write(&[&[b'C', b'S', 13]])).unwrap();
        // The mock module sends data without end, so the read ends with an error.
        let _ = block_on(bus.read(&mut response));

        // Without the wait for low, the read would start before the module has taken the
        // command: the reply then comes in the reads of the next commands.
        assert_eq!(*log.borrow(), ["high", "low", "high"]);
    }

    /// A good reply: CR LF, OK, CR LF, and the prompt.
    const OK_REPLY: [u8; 8] = [13, 10, b'O', b'K', 13, 10, b'>', b' '];

    #[test]
    fn read_returns_a_reply() {
        let mut bus = module(words(&OK_REPLY));
        let mut response = [0u8; 32];

        let len = block_on(bus.read(&mut response)).unwrap();

        assert_eq!(response[..len], OK_REPLY);
    }

    #[test]
    fn read_drops_the_bytes_that_do_not_fit() {
        let mut long = vec![b'a'; 40];
        long.extend(OK_REPLY);
        let mut bus = module(words(&long));
        let mut response = [0u8; 16];

        let len = block_on(bus.read(&mut response)).unwrap();

        assert_eq!(response[..len], [b'a'; 16]);
        // The module has sent all of its reply: the next read starts clean.
        assert!(bus.spi.incoming.as_ref().unwrap().borrow().is_empty());
    }

    #[test]
    fn read_fills_an_odd_buffer() {
        let mut bus = module(words(&[b'a'; 16]));
        let mut response = [0u8; 15];

        let len = block_on(bus.read(&mut response)).unwrap();

        assert_eq!(response[..len], [b'a'; 15]);
    }

    #[test]
    fn read_fails_when_the_module_sends_data_without_end() {
        let mut bus = Pins::new(Spi::default(), Out, Out, Out, Ready(true));
        let mut response = [0u8; 8];

        let result = block_on(bus.read(&mut response));

        assert!(matches!(result, Err(PinError::Timeout)));
    }

    #[test]
    fn read_skips_stuffing_before_the_reply() {
        // The module holds the ready pin high and sends NAK words before the reply.
        let mut all = vec![[NAK, NAK]; 20];
        all.extend(words(&OK_REPLY));
        let mut bus = module(all);
        // The buffer is smaller than the stuffing, like the 32 byte buffer of a close reply.
        let mut response = [0u8; 16];

        let len = block_on(bus.read(&mut response)).unwrap();

        assert_eq!(response[..len], OK_REPLY);
    }

    #[test]
    fn read_drops_the_padding_of_an_odd_reply() {
        let reply = b"\r\nabc\r\nOK\r\n> ";
        assert_eq!(reply.len(), 13);
        let mut bus = module(words(reply));
        let mut response = [0u8; 16];

        let len = block_on(bus.read(&mut response)).unwrap();

        assert_eq!(response[..len], reply[..]);
    }

    #[test]
    fn read_keeps_a_data_word_of_two_nak_bytes() {
        // The two NAK bytes are at offset 2: they make a whole word.
        let reply = b"\r\n\x15\x15ab\r\nOK\r\n> ";
        assert_eq!(reply.len(), 14);
        let mut bus = module(words(reply));
        let mut response = [0u8; 32];

        let len = block_on(bus.read(&mut response)).unwrap();

        assert_eq!(response[..len], reply[..]);
    }

    #[test]
    fn read_drops_a_stuffing_word_after_the_prompt() {
        // 32 bytes: both NAK bytes are stored. 9 bytes: one is stored, one is dropped.
        for size in [32, 9] {
            let mut all = words(&OK_REPLY);
            all.push([NAK, NAK]);
            let mut bus = module(all);
            let mut response = vec![0u8; size];

            let len = block_on(bus.read(&mut response)).unwrap();

            assert_eq!(response[..len], OK_REPLY);
        }
    }

    #[test]
    fn read_drops_an_odd_pad_and_a_stuffing_word_after_the_prompt() {
        let reply = b"\r\nabc\r\nOK\r\n> ";
        assert_eq!(reply.len(), 13);
        let mut all = words(reply);
        all.push([NAK, NAK]);
        let mut bus = module(all);
        let mut response = [0u8; 32];

        let len = block_on(bus.read(&mut response)).unwrap();

        assert_eq!(response[..len], reply[..]);
    }

    #[test]
    fn read_keeps_a_last_nak_byte_when_the_reply_is_cut() {
        let mut bus = module(words(b"a\x15bc"));
        let mut response = [0u8; 2];

        let len = block_on(bus.read(&mut response)).unwrap();

        assert_eq!(response[..len], [b'a', NAK]);
    }

    #[test]
    fn read_fits_an_odd_reply_in_a_buffer_of_its_length_or_one_more() {
        let reply = b"\r\nabc\r\nOK\r\n> ";
        assert_eq!(reply.len(), 13);
        for size in [reply.len(), reply.len() + 1] {
            let mut bus = module(words(reply));
            let mut response = vec![0u8; size];

            let len = block_on(bus.read(&mut response)).unwrap();

            assert_eq!(response[..len], reply[..]);
        }
    }

    #[test]
    fn read_times_out_when_nak_words_follow_data_without_end() {
        let mut all = words(b"ab");
        all.extend(vec![[NAK, NAK]; 5000]);
        let mut bus = module(all);
        let mut response = [0u8; 8];

        let result = block_on(bus.read(&mut response));

        assert!(matches!(result, Err(PinError::Timeout)));
    }

    #[test]
    fn read_times_out_when_the_module_sends_stuffing_for_ever() {
        let spi = Spi {
            stuff: true,
            ..Spi::default()
        };
        let mut bus = Pins::new(spi, Out, Out, Out, Ready(true))
            .with_ready_timeout(Duration::from_millis(50));
        let mut response = [0u8; 8];

        let result = block_on(bus.read(&mut response));

        assert!(matches!(result, Err(PinError::Timeout)));
    }

    #[test]
    fn read_gives_way_so_that_an_outer_timeout_fires_during_stuffing() {
        let spi = Spi {
            stuff: true,
            ..Spi::default()
        };
        let mut bus = Pins::new(spi, Out, Out, Out, Ready(true))
            .with_ready_timeout(Duration::from_secs(2));
        let mut response = [0u8; 8];

        let result = block_on(with_timeout(
            Duration::from_millis(50),
            bus.read(&mut response),
        ));

        assert!(result.is_err());
    }

    #[test]
    fn read_prompt_times_out_when_the_module_sends_stuffing_for_ever() {
        let spi = Spi {
            stuff: true,
            ..Spi::default()
        };
        let mut bus = Pins::new(spi, Out, Out, Out, Ready(true))
            .with_ready_timeout(Duration::from_millis(50));
        let mut prompt = [0u8; 4];

        let result = block_on(bus.read_prompt(&mut prompt));

        assert!(matches!(result, Err(PinError::Timeout)));
    }

    #[test]
    fn read_prompt_gives_way_so_that_an_outer_timeout_fires_during_stuffing() {
        let spi = Spi {
            stuff: true,
            ..Spi::default()
        };
        let mut bus = Pins::new(spi, Out, Out, Out, Ready(true))
            .with_ready_timeout(Duration::from_secs(2));
        let mut prompt = [0u8; 4];

        let result = block_on(with_timeout(
            Duration::from_millis(50),
            bus.read_prompt(&mut prompt),
        ));

        assert!(result.is_err());
    }

    /// The command `CS` and a carriage return.
    const CS_CMD: [u8; 3] = [b'C', b'S', 13];

    fn pins(ready: bool) -> Pins<Spi, Out, Out, Out, Ready> {
        Pins::new(Spi::default(), Out, Out, Out, Ready(ready))
            .with_ready_timeout(Duration::from_millis(50))
    }

    #[test]
    fn write_times_out_when_the_module_is_never_ready() {
        let mut bus = pins(false);

        let result = block_on(bus.write(&[&CS_CMD[..]]));

        assert!(matches!(result, Err(PinError::Timeout)));
        assert!(bus.spi.sent.is_empty());
    }

    #[test]
    fn read_times_out_when_the_module_is_never_ready() {
        let mut bus = pins(false);
        let mut response = [0u8; 8];

        let result = block_on(bus.read(&mut response));

        assert!(matches!(result, Err(PinError::Timeout)));
    }

    #[test]
    fn write_swaps_the_bytes_of_each_word_and_pads_an_odd_part() {
        let mut bus = pins(true);

        block_on(bus.write(&[&CS_CMD[..], b"ab"])).unwrap();

        // Each 16-bit word goes out with the second byte first. The odd last byte of
        // the first part gets a newline as the second byte of its word.
        assert_eq!(bus.spi.sent, [*b"SC", [10, 13], *b"ba"]);
    }
}
