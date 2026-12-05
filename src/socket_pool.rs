use core::cell::RefCell;
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll, Waker};

use heapless::spsc::Queue;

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
    waiters: RefCell<Queue<Waker, 8>>,
}

impl SocketPool {
    pub(crate) fn new() -> Self {
        Self {
            sockets: Default::default(),
            waiters: RefCell::new(Queue::new()),
        }
    }

    pub(crate) async fn open(&self) -> Result<u8, ()> {
        OpenFuture::new(self).await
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

    /// Take a free slot, or return `None` at once when all slots are in use.
    pub(crate) fn try_open(&self) -> Option<u8> {
        let mut sockets = self.sockets.borrow_mut();
        let index = sockets.iter().position(|s| *s == SocketState::Closed)?;
        sockets[index] = SocketState::Open;
        Some(index as u8)
    }

    fn poll_open(&self, waker: &Waker, waiting: bool) -> Poll<Result<u8, ()>> {
        if let Some(index) = self.try_open() {
            Poll::Ready(Ok(index))
        } else {
            if !waiting {
                return match self.waiters.borrow_mut().enqueue(waker.clone()) {
                    Ok(_) => Poll::Pending,
                    Err(_) => Poll::Ready(Err(())),
                };
            }
            Poll::Pending
        }
    }
}

pub(crate) struct OpenFuture<'a> {
    pool: &'a SocketPool,
    waiting: bool,
}

impl<'a> OpenFuture<'a> {
    fn new(pool: &'a SocketPool) -> Self {
        Self {
            pool,
            waiting: false,
        }
    }
}
impl<'a> Future for OpenFuture<'a> {
    type Output = Result<u8, ()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let result = self.pool.poll_open(cx.waker(), self.waiting);
        if result.is_pending() {
            self.waiting = true;
        }
        result
    }
}
