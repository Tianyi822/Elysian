use axum::http::{Request, StatusCode, header};
use http_body_util::{BodyExt, Empty, LengthLimitError, Limited};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use std::io;
use tokio::net::UnixStream;

#[derive(Debug)]
pub(crate) enum RequestError {
    Io(io::Error),
    Protocol,
    Timeout,
    TooLarge,
}

pub(crate) async fn get(
    socket: UnixStream,
    path: &str,
    max: usize,
) -> Result<(StatusCode, Bytes), RequestError> {
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(socket))
        .await
        .map_err(hyper_error)?;
    let exchange = async move {
        let request = Request::get(path)
            .header(header::HOST, "localhost")
            .header(header::CONNECTION, "close")
            .body(Empty::<Bytes>::new())
            .map_err(|_| RequestError::Protocol)?;
        let response = sender.send_request(request).await.map_err(hyper_error)?;
        let status = response.status();
        let data = Limited::new(response.into_body(), max)
            .collect()
            .await
            .map_err(|error| {
                if error.is::<LengthLimitError>() {
                    RequestError::TooLarge
                } else {
                    RequestError::Protocol
                }
            })?
            .to_bytes();
        Ok((status, data))
    };
    tokio::pin!(exchange);
    tokio::pin!(connection);
    tokio::select! {
        biased;
        result = &mut exchange => result,
        result = &mut connection => {
            result.map_err(hyper_error)?;
            exchange.await
        }
    }
}

fn hyper_error(error: hyper::Error) -> RequestError {
    use std::error::Error;
    if let Some(io) = error
        .source()
        .and_then(|source| source.downcast_ref::<io::Error>())
        && let Some(errno) = io.raw_os_error()
    {
        return RequestError::Io(io::Error::from_raw_os_error(errno));
    }
    RequestError::Protocol
}
