use super::{Attempt, Body, Error, Limits};
use pansou_core::Budget;
use reqwest::{
    Client, ClientBuilder, IntoUrl, Method, Request, RequestBuilder, StatusCode, header,
};
use std::{sync::Arc, time::Duration};
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::{Instant, timeout_at};

#[derive(Clone)]
pub struct CheckClient {
    client: Client,
    limits: Arc<Limits>,
}

pub struct CheckResponse<'a> {
    response: reqwest::Response,
    attempt: Attempt<'a>,
    deadline: Instant,
    check_slot: Option<OwnedSemaphorePermit>,
}

impl CheckResponse<'_> {
    pub fn status(&self) -> StatusCode {
        self.response.status()
    }

    pub async fn read(self) -> Result<Body, Error> {
        let mut body = timeout_at(self.deadline, self.attempt.read(self.response))
            .await
            .map_err(|_| Error::Timeout)??;
        body._check_slot = self.check_slot;
        Ok(body)
    }
}

impl CheckClient {
    pub fn new(builder: ClientBuilder, limits: Arc<Limits>) -> Result<Self, Error> {
        let client = builder
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()?;
        Ok(Self { client, limits })
    }

    pub fn get(&self, url: impl IntoUrl) -> RequestBuilder {
        self.client.get(url)
    }

    pub fn post(&self, url: impl IntoUrl) -> RequestBuilder {
        self.client.post(url)
    }

    pub async fn send(&self, request: RequestBuilder) -> Result<CheckResponse<'_>, Error> {
        let request = request.build()?;
        let budget = request.timeout().copied().unwrap_or(Duration::from_secs(8));
        if budget.is_zero() {
            return Err(Error::Timeout);
        }
        let deadline = Instant::now() + budget;
        timeout_at(deadline, self.follow(request, deadline))
            .await
            .map_err(|_| Error::Timeout)?
    }

    async fn follow(
        &self,
        mut request: Request,
        deadline: Instant,
    ) -> Result<CheckResponse<'_>, Error> {
        let check_slot = match &self.limits.check_slots {
            Some(slots) => Some(slots.clone().acquire_owned().await?),
            None => None,
        };
        for _ in 0..=10 {
            let host = self.limits.host(request.url()).await?;
            let attempt = self.limits.attempt(&host, Budget::CHECK_BYTES).await?;
            #[expect(
                clippy::disallowed_methods,
                reason = "each check hop holds network permits and reserves bytes before streaming"
            )]
            let response = self
                .client
                .execute(request.try_clone().ok_or(Error::Address)?)
                .await?;
            let status = response.status();
            if status == StatusCode::TOO_MANY_REQUESTS {
                host.observe_limit(response.headers());
                return Err(Error::RateLimited);
            }
            if !matches!(status.as_u16(), 301..=303 | 307 | 308) {
                return Ok(CheckResponse {
                    response,
                    attempt,
                    deadline,
                    check_slot,
                });
            }
            let target = response
                .headers()
                .get(header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .and_then(|location| request.url().join(location).ok())
                .filter(|url| {
                    matches!(url.scheme(), "http" | "https")
                        && url.username().is_empty()
                        && url.password().is_none()
                })
                .ok_or(Error::Address)?;
            if matches!(status.as_u16(), 301..=303) {
                *request.method_mut() = Method::GET;
                *request.body_mut() = None;
                for name in [
                    header::CONTENT_LENGTH,
                    header::CONTENT_TYPE,
                    header::TRANSFER_ENCODING,
                ] {
                    request.headers_mut().remove(name);
                }
            }
            if request.url().origin() != target.origin() {
                if request.body().is_some() {
                    return Err(Error::Address);
                }
                request.headers_mut().retain(|name, _| {
                    matches!(
                        *name,
                        header::USER_AGENT | header::ACCEPT | header::ACCEPT_LANGUAGE
                    )
                });
            }
            *request.url_mut() = target;
            // The response, host slot and global permit drop before the next hop.
        }
        Err(Error::Address)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[tokio::test]
    async fn check_timeout_does_not_use_search_capacity() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut budget = Budget::from_env(1, false);
        budget.response_bytes = 2 * Budget::CHECK_BYTES;
        budget.parser_bytes = 2 * Budget::CHECK_BYTES;
        let limits = Arc::new(Limits::new(2, &budget));
        let slots = limits
            .check_slots
            .as_ref()
            .ok_or("missing check capacity")?;
        let held = slots.acquire().await?;
        let client = CheckClient::new(Client::builder().no_proxy(), limits.clone())?;
        let url = "http://127.0.0.1:1/";
        let request = client.get(url).timeout(Duration::from_millis(10));
        assert!(matches!(client.send(request).await, Err(Error::Timeout)));
        assert_eq!(limits.started_attempts(), 0);
        assert_eq!(limits.available_attempts(), 2);
        assert_eq!(limits.reserved_bytes(), (0, 0));
        drop(held);
        assert_eq!(slots.available_permits(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn bounds_chunked_and_decoded_bodies_and_cancels_in_flight_reads()
    -> Result<(), Box<dyn std::error::Error>> {
        let limits = Arc::new(Limits::new(1, &Budget::from_env(1, false)));
        let client = CheckClient::new(Client::builder().no_proxy(), limits.clone())?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let data = vec![b'a'; Budget::CHECK_BYTES + 1];
            for kind in ["chunked", "gzip", "stall"] {
                let (mut socket, _) = listener.accept().await?;
                let mut request = vec![];
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(socket.read_u8().await?);
                }
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n")
                    .await?;
                match kind {
                    "chunked" => {
                        socket
                            .write_all(b"Transfer-Encoding: chunked\r\n\r\n")
                            .await?;
                        for chunk in data.chunks(65536) {
                            socket
                                .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                                .await?;
                            socket.write_all(chunk).await?;
                            socket.write_all(b"\r\n").await?;
                        }
                    }
                    "gzip" => {
                        let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
                        gzip.write_all(&data)?;
                        let compressed = gzip.finish()?;
                        socket
                            .write_all(
                                format!(
                                    "Content-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
                                    compressed.len()
                                )
                                .as_bytes(),
                            )
                            .await?;
                        socket.write_all(&compressed).await?;
                    }
                    _ => {
                        socket.write_all(b"Content-Length: 5\r\n\r\na").await?;
                        socket.read_to_end(&mut request).await?;
                    }
                }
            }
            Ok::<_, std::io::Error>(())
        });
        for _ in 0..2 {
            let response = client.send(client.get(&url)).await?;
            assert!(matches!(response.read().await, Err(Error::TooLarge)));
            assert_eq!(limits.reserved_bytes(), (0, 0));
            assert_eq!(limits.available_attempts(), 1);
        }
        {
            let response = client.send(client.get(&url)).await?;
            let mut reading = Box::pin(response.read());
            assert!(futures_util::poll!(&mut reading).is_pending());
            assert_eq!(limits.available_attempts(), 0);
            assert_eq!(
                limits.reserved_bytes(),
                (Budget::CHECK_BYTES, Budget::CHECK_BYTES)
            );
        }
        assert_eq!(limits.available_attempts(), 1);
        assert_eq!(limits.reserved_bytes(), (0, 0));
        tokio::time::timeout(Duration::from_secs(2), server).await???;
        Ok(())
    }
}
