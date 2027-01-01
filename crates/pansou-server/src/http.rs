use axum::{Router, body::Body};
use http_body::{Body as _, Frame};
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use pansou_core::{Config, number};
use std::{
    future::{Future, poll_fn},
    io::{self, IoSlice},
    net::SocketAddrV4,
    pin::{Pin, pin},
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpSocket, TcpStream},
    sync::Semaphore,
    task::JoinSet,
    time::{Instant, Sleep, sleep, sleep_until},
};
use tokio_util::sync::CancellationToken;
use tower::Service;

#[derive(Clone, Copy, Debug)]
pub(super) struct Limits {
    read: Duration,
    write: Duration,
    idle: Duration,
    connections: usize,
    backlog: u32,
}

impl Limits {
    pub(super) fn from_env(config: &Config) -> Self {
        let read = if config.plugins_enabled {
            (config.window.as_secs() * 3).max(30)
        } else {
            30
        };
        let write = (config.plugin_timeout.as_secs() * 3 / 2).max(60);
        let seconds = |key, default: u64| {
            const MAX_SECONDS: u64 = i64::MAX as u64 / 1_000_000_000;
            let value = number(key, default as usize) as u64;
            Duration::from_secs(if value <= MAX_SECONDS { value } else { default })
        };
        Self {
            read: seconds("HTTP_READ_TIMEOUT", read),
            write: seconds("HTTP_WRITE_TIMEOUT", write),
            idle: seconds("HTTP_IDLE_TIMEOUT", 60),
            connections: number("HTTP_MAX_CONNS", 16384).min(Semaphore::MAX_PERMITS),
            backlog: number("HTTP_LISTEN_BACKLOG", 8192).min(i32::MAX as usize) as u32,
        }
    }

    pub(super) fn report(self) -> serde_json::Value {
        serde_json::json!({
            "max_connections": self.connections,
            "listen_backlog": self.backlog,
            "read_timeout_seconds": self.read.as_secs(),
            "write_timeout_seconds": self.write.as_secs(),
            "idle_timeout_seconds": self.idle.as_secs(),
        })
    }

    pub(super) fn listen(self, address: SocketAddrV4) -> io::Result<TcpListener> {
        let socket = TcpSocket::new_v4()?;
        // Match TcpListener::bind's reuse policy while setting our own backlog.
        #[cfg(not(windows))]
        socket.set_reuseaddr(true)?;
        socket.bind(address.into())?;
        socket.listen(self.backlog)
    }
}

pub(super) async fn serve(
    listener: TcpListener,
    app: Router,
    limits: Limits,
    shutdown: impl Future<Output = ()>,
) {
    let stop = CancellationToken::new();
    let mut connections = JoinSet::new();
    let permits = Arc::new(Semaphore::new(limits.connections));
    tokio::pin!(shutdown);
    'listen: loop {
        let Some((permit, result)) = ({
            // Keep our place in the semaphore queue while collecting completed tasks.
            let mut accept = pin!(async {
                let permit = permits.clone().acquire_owned().await.ok()?;
                Some((permit, listener.accept().await))
            });
            loop {
                tokio::select! {
                    biased;
                    _ = &mut shutdown => break 'listen,
                    Some(result) = connections.join_next(), if !connections.is_empty() => {
                        if let Err(error) = result {
                            tracing::error!(%error, "HTTP connection task failed");
                        }
                    }
                    accepted = &mut accept => break accepted,
                }
            }
        }) else {
            break;
        };
        match result {
            Ok((socket, _)) => {
                let app = app.clone();
                let stop = stop.clone();
                connections.spawn(async move {
                    let _permit = permit;
                    if let Err(error) = serve_connection(socket, app, limits, stop).await {
                        tracing::debug!(%error, "HTTP connection closed");
                    }
                });
            }
            Err(error) => {
                drop(permit);
                tracing::warn!(%error, "HTTP accept failed");
                tokio::select! {
                    _ = &mut shutdown => break,
                    _ = sleep(Duration::from_millis(100)) => (),
                }
            }
        }
    }
    drop(listener);
    stop.cancel();
    while let Some(result) = connections.join_next().await {
        if let Err(error) = result {
            tracing::error!(%error, "HTTP connection task failed during shutdown");
        }
    }
}

struct Deadlines {
    at: Instant,
    idle: bool,
    response_finished: bool,
}

async fn serve_connection(
    socket: TcpStream,
    app: Router,
    limits: Limits,
    stop: CancellationToken,
) -> anyhow::Result<()> {
    socket.set_nodelay(true)?;
    let first_read = Instant::now() + limits.read;
    let deadlines = Arc::new(Mutex::new(Deadlines {
        at: first_read,
        idle: false,
        response_finished: false,
    }));
    let socket = ConnectionIo {
        socket,
        deadlines: deadlines.clone(),
        limits,
    };
    let handler = service_fn(|request: hyper::Request<Incoming>| {
        let (mut app, deadlines) = (app.clone(), deadlines.clone());
        let now = Instant::now();
        let read_at = {
            let mut state = deadlines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // A pipelined request can already be in Hyper's read buffer.
            let read_at = if state.idle {
                now + limits.read
            } else {
                state.at
            };
            state.idle = false;
            state.at = now + limits.write;
            read_at
        };
        async move {
            let response = app
                .call(request.map(|body| {
                    if body.is_end_stream() {
                        Body::new(body)
                    } else {
                        Body::new(RequestBody {
                            body,
                            deadline: Box::pin(sleep_until(read_at)),
                        })
                    }
                }))
                .await?;
            Ok::<_, std::convert::Infallible>(response.map(|body| ResponseBody { body, deadlines }))
        }
    });
    let mut builder = http1::Builder::new();
    builder.header_read_timeout(None);
    let mut connection = pin!(builder.serve_connection(TokioIo::new(socket), handler));
    let mut timer = pin!(sleep_until(first_read));
    let mut stopping = false;
    let stopped = stop.cancelled();
    let mut stopped = pin!(stopped);
    poll_fn(|cx| {
        if !stopping && stopped.as_mut().poll(cx).is_ready() {
            stopping = true;
            connection.as_mut().graceful_shutdown();
        }
        let before = deadlines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .at;
        if before <= Instant::now() {
            return Poll::Ready(Err(io::Error::from(io::ErrorKind::TimedOut).into()));
        }
        if let Poll::Ready(result) = connection.as_mut().poll(cx) {
            return Poll::Ready(result.map_err(Into::into));
        }
        let after = deadlines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .at;
        if timer.deadline() != after {
            timer.as_mut().reset(after);
        }
        if timer.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(io::Error::from(io::ErrorKind::TimedOut).into()));
        }
        Poll::Pending
    })
    .await
}

struct ConnectionIo {
    socket: TcpStream,
    deadlines: Arc<Mutex<Deadlines>>,
    limits: Limits,
}

impl AsyncRead for ConnectionIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buffer.filled().len();
        let result = Pin::new(&mut self.socket).poll_read(cx, buffer);
        if buffer.filled().len() > before {
            let mut state = self
                .deadlines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.idle {
                state.idle = false;
                state.at = Instant::now() + self.limits.read;
            }
        }
        result
    }
}

impl AsyncWrite for ConnectionIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.socket).poll_write(cx, data)
    }

    fn is_write_vectored(&self) -> bool {
        self.socket.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.socket).poll_write_vectored(cx, data)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.socket).poll_flush(cx);
        if let Poll::Ready(Ok(())) = result {
            let mut state = self
                .deadlines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.response_finished {
                state.response_finished = false;
                state.idle = true;
                state.at = Instant::now() + self.limits.idle;
            }
        }
        result
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}

struct RequestBody {
    body: Incoming,
    deadline: Pin<Box<Sleep>>,
}

impl http_body::Body for RequestBody {
    type Data = axum::body::Bytes;
    type Error = axum::BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        if self.deadline.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Some(Err(io::Error::from(io::ErrorKind::TimedOut).into())));
        }
        Pin::new(&mut self.body)
            .poll_frame(cx)
            .map(|result| result.map(|frame| frame.map_err(Into::into)))
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}

struct ResponseBody {
    body: Body,
    deadlines: Arc<Mutex<Deadlines>>,
}

impl http_body::Body for ResponseBody {
    type Data = axum::body::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}

impl Drop for ResponseBody {
    fn drop(&mut self) {
        self.deadlines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .response_finished = true;
    }
}
