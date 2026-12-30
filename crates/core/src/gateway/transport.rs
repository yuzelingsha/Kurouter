//! Bound sockets before HTTP body admission and retain the admission slot
//! until hyper has consumed the actual response bytes, even on a slow client.
use super::*;
use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
    sync::OwnedSemaphorePermit,
    time::Sleep,
};

// A connection which is awaiting upstream work is not idle, even if
// neither side has sent bytes since the previous keep-alive deadline.
#[derive(Clone, Default)]
pub(super) struct Activity(Arc<std::sync::atomic::AtomicUsize>);
impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, Incoming>>
    for Activity
{
    fn connect_info(stream: axum::serve::IncomingStream<'_, Incoming>) -> Self {
        stream.io().activity.clone()
    }
}
pub(super) struct Active(Activity);
impl Activity {
    pub fn enter(&self) -> Active {
        self.0.fetch_add(1, Relaxed);
        Active(self.clone())
    }
}
impl Drop for Active {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, Relaxed);
    }
}

pub(super) struct Incoming {
    listener: TcpListener,
    tailscale: Option<TcpListener>,
    pub(super) slots: Arc<Semaphore>,
}
impl Incoming {
    pub fn new(listener: TcpListener) -> Self {
        Self {
            listener,
            tailscale: None,
            slots: Arc::new(Semaphore::new(512)),
        }
    }

    pub(super) fn bind_tailscale(&mut self, address: SocketAddrV4) -> io::Result<()> {
        let socket = tokio::net::TcpSocket::new_v4()?;
        socket.set_reuseaddr(true)?;
        // The user service may start before the Tailscale interface is up.
        #[cfg(target_os = "linux")]
        socket2::SockRef::from(&socket).set_freebind_v4(true)?;
        socket.bind(address.into())?;
        self.tailscale = Some(socket.listen(4096)?);
        Ok(())
    }
}
impl axum::serve::Listener for Incoming {
    type Io = Socket;
    type Addr = SocketAddr;
    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let slot = self
            .slots
            .clone()
            .acquire_owned()
            .await
            .expect("live listener");
        // Reserve a single shared slot before accepting from either socket.
        let (stream, addr) = match &mut self.tailscale {
            Some(tailscale) => tokio::select! {
                local = axum::serve::Listener::accept(&mut self.listener) => local,
                direct = axum::serve::Listener::accept(tailscale) => direct,
            },
            None => axum::serve::Listener::accept(&mut self.listener).await,
        };
        let _ = stream.set_nodelay(true);
        (
            Socket {
                stream,
                _slot: slot,
                stalled: None,
                activity: Activity::default(),
                idle: Box::pin(tokio::time::sleep(Duration::from_secs(30))),
            },
            addr,
        )
    }
    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

pub(super) struct Socket {
    stream: TcpStream,
    activity: Activity,
    _slot: OwnedSemaphorePermit,
    stalled: Option<Pin<Box<Sleep>>>,
    idle: Pin<Box<Sleep>>,
}
impl Socket {
    fn written(
        &mut self,
        cx: &mut Context<'_>,
        result: Poll<io::Result<usize>>,
    ) -> Poll<io::Result<usize>> {
        match result {
            Poll::Pending => {
                let timer = self
                    .stalled
                    .get_or_insert_with(|| Box::pin(tokio::time::sleep(Duration::from_secs(30))));
                if timer.as_mut().poll(cx).is_ready() {
                    Poll::Ready(Err(io::ErrorKind::TimedOut.into()))
                } else {
                    Poll::Pending
                }
            }
            Poll::Ready(result) => {
                self.stalled = None;
                self.activity();
                Poll::Ready(result)
            }
        }
    }
    fn activity(&mut self) {
        self.idle
            .as_mut()
            .reset(Instant::now() + Duration::from_secs(30));
    }
}
impl AsyncRead for Socket {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        dst: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.idle.as_mut().poll(cx).is_ready() {
            if self.activity.0.load(Relaxed) == 0 {
                return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
            }
            self.activity();
            let _ = self.idle.as_mut().poll(cx);
        }
        Pin::new(&mut self.stream).poll_read(cx, dst)
    }
}
impl AsyncWrite for Socket {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        src: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write(cx, src);
        self.written(cx, result)
    }
    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        src: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write_vectored(cx, src);
        self.written(cx, result)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

// All clients of one service share immutable Codex metadata. Match the
// current visible model set after authorization on every request. Never
// keep a second copy of the instructions alive after the last write.
#[derive(Default)]
pub(super) struct Catalog {
    active: Mutex<(Vec<String>, std::sync::Weak<Vec<u8>>)>,
}
impl Catalog {
    pub fn response(
        &self,
        names: Vec<String>,
        value: &impl serde::Serialize,
        permit: OwnedSemaphorePermit,
    ) -> Response {
        let mut active = self.active.lock().unwrap();
        if active.0 == names
            && let Some(bytes) = active.1.upgrade()
        {
            drop(active);
            return buffered(bytes, permit);
        }
        let Ok(bytes) = serde_json::to_vec(value) else {
            return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        let bytes = Arc::new(bytes);
        *active = (names, Arc::downgrade(&bytes));
        drop(active);
        buffered(bytes, permit)
    }
}

struct Outgoing<T> {
    bytes: Arc<Vec<u8>>,
    _hold: T,
}
impl<T> AsRef<[u8]> for Outgoing<T> {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

pub(super) fn json(value: &impl serde::Serialize, hold: impl Send + 'static) -> Response {
    let Ok(bytes) = serde_json::to_vec(value) else {
        return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    buffered(Arc::new(bytes), hold)
}

fn buffered(bytes: Arc<Vec<u8>>, hold: impl Send + 'static) -> Response {
    let mut response = Bytes::from_owner(Outgoing { bytes, _hold: hold }).into_response();
    response
        .headers_mut()
        .insert("content-type", "application/json".parse().unwrap());
    response
}
