use core::cell::RefCell;

#[derive(PartialEq, Default)]
enum SocketState {
    HalfClosed,
    #[default]
    Closed,
    Open,
    Connected,
}

pub(crate) struct SocketPool {
    sockets: RefCell<[SocketState; 4]>,
}

impl SocketPool {
    pub(crate) fn new() -> Self {
        Self { sockets: Default::default() }
    }

    pub(crate) fn set_connected(&self, socket: u8) {
        let mut sockets = self.sockets.borrow_mut();
        let index = socket as usize;
        sockets[index] = SocketState::Connected;
    }

    pub(crate) fn is_connected(&self, socket: u8) -> bool {
        let sockets = self.sockets.borrow();
        let index = socket as usize;
        SocketState::Connected == sockets[index]
    }

    pub(crate) fn close(&self, socket: u8) {
        let mut sockets = self.sockets.borrow_mut();
        let index = socket as usize;
        match sockets[index] {
            SocketState::HalfClosed => {
                sockets[index] = SocketState::Closed;
            }
            SocketState::Open | SocketState::Connected => {
                sockets[index] = SocketState::HalfClosed;
            }
            SocketState::Closed => {
                // nothing
            }
        }
    }

    /// Bit n is set when slot n is not closed.
    pub(crate) fn in_use(&self) -> u8 {
        let sockets = self.sockets.borrow();
        (0..4).fold(0, |m, i| m | u8::from(sockets[i] != SocketState::Closed) << i)
    }

    /// Take a free slot, or return `None` at once when all slots are in use.
    pub(crate) fn try_open(&self) -> Option<u8> {
        let mut sockets = self.sockets.borrow_mut();
        let index = sockets.iter().position(|s| *s == SocketState::Closed)?;
        sockets[index] = SocketState::Open;
        Some(index as u8)
    }
}
