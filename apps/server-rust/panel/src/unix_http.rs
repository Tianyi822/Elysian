use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header},
};
use http_body_util::{BodyExt, LengthLimitError, Limited};
use hyper::body::{Bytes, Incoming};
use hyper_util::rt::TokioIo;
use std::io;
use tokio::net::UnixStream;
use tokio_util::task::AbortOnDropHandle;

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
    request(socket, Method::GET, path, max).await
}

pub(crate) async fn request(
    socket: UnixStream,
    method: Method,
    path: &str,
    max: usize,
) -> Result<(StatusCode, Bytes), RequestError> {
    request_body(socket, method, path, max, None).await
}

pub(crate) async fn request_body(
    socket: UnixStream,
    method: Method,
    path: &str,
    max: usize,
    json: Option<Bytes>,
) -> Result<(StatusCode, Bytes), RequestError> {
    request_content(
        socket,
        method,
        path,
        max,
        json.map(|bytes| ("application/json", bytes)),
    )
    .await
}

pub(crate) async fn request_content(
    socket: UnixStream,
    method: Method,
    path: &str,
    max: usize,
    content: Option<(&str, Bytes)>,
) -> Result<(StatusCode, Bytes), RequestError> {
    let request = engine_request(method, path, content)?;
    exchange_request(socket, request, max).await
}

pub(crate) async fn request_tar(
    socket: UnixStream,
    path: &str,
    reader: impl tokio::io::AsyncRead + Send + 'static,
    max: usize,
) -> Result<(StatusCode, Bytes), RequestError> {
    let mut request = engine_request(Method::PUT, path, None)?;
    request.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/x-tar"),
    );
    *request.body_mut() = Body::from_stream(tokio_util::io::ReaderStream::new(reader));
    exchange_request(socket, request, max).await
}

async fn exchange_request(
    socket: UnixStream,
    request: Request<Body>,
    max: usize,
) -> Result<(StatusCode, Bytes), RequestError> {
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(socket))
        .await
        .map_err(hyper_error)?;
    let exchange = async move {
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

pub(crate) struct StreamResponse {
    pub(crate) status: StatusCode,
    body: Incoming,
    _connection: AbortOnDropHandle<()>,
}

impl StreamResponse {
    pub(crate) async fn next_chunk(&mut self) -> Result<Option<Bytes>, RequestError> {
        while let Some(frame) = self.body.frame().await {
            if let Ok(data) = frame.map_err(hyper_error)?.into_data() {
                return Ok(Some(data));
            }
        }
        Ok(None)
    }
}

pub(crate) async fn open_stream(
    socket: UnixStream,
    method: Method,
    path: &str,
) -> Result<StreamResponse, RequestError> {
    open_stream_json(socket, method, path, None).await
}

pub(crate) async fn open_stream_json(
    socket: UnixStream,
    method: Method,
    path: &str,
    json: Option<Bytes>,
) -> Result<StreamResponse, RequestError> {
    let request = engine_request(method, path, json.map(|bytes| ("application/json", bytes)))?;
    stream_request(socket, request).await
}

pub(crate) async fn stream_tar(
    socket: UnixStream,
    path: &str,
    source: tokio::fs::File,
    length: u64,
) -> Result<StreamResponse, RequestError> {
    let mut request = engine_request(Method::POST, path, None)?;
    request.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/x-tar"),
    );
    request
        .headers_mut()
        .insert(header::CONTENT_LENGTH, length.into());
    *request.body_mut() = Body::from_stream(tokio_util::io::ReaderStream::new(source));
    stream_request(socket, request).await
}

async fn stream_request(
    socket: UnixStream,
    request: Request<Body>,
) -> Result<StreamResponse, RequestError> {
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(socket))
        .await
        .map_err(hyper_error)?;
    let connection = AbortOnDropHandle::new(tokio::spawn(async {
        let _ = connection.await;
    }));
    let response = sender.send_request(request).await.map_err(hyper_error)?;
    Ok(StreamResponse {
        status: response.status(),
        body: response.into_body(),
        _connection: connection,
    })
}

fn engine_request(
    method: Method,
    path: &str,
    content: Option<(&str, Bytes)>,
) -> Result<Request<Body>, RequestError> {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "localhost")
        .header(header::CONNECTION, "close");
    let body = if let Some((kind, bytes)) = content {
        request = request.header(header::CONTENT_TYPE, kind);
        bytes
    } else {
        Bytes::new()
    };
    request
        .body(Body::from(body))
        .map_err(|_| RequestError::Protocol)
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
