use std::future::Future;

use hyper::{server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use yawc::{Frame, Options, UpgradeFut, WebSocket, WebSocketError};

pub fn generate_large_text() -> String {
    let paragraph = "Lorem ipsum dolor sit amet, consectetur adipiscing elit. Sed do eiusmod \
        tempor incididunt ut labore et dolore magna aliqua. Ut enim ad minim veniam, quis \
        nostrud exercitation ullamco laboris nisi ut aliquip ex ea commodo consequat. Duis \
        aute irure dolor in reprehenderit in voluptate velit esse cillum dolore eu fugiat \
        nulla pariatur. Excepteur sint occaecat cupidatat non proident, sunt in culpa qui \
        officia deserunt mollit anim id est laborum. ";

    paragraph.repeat(200)
}

pub fn fragments(text: &str, size: usize) -> impl ExactSizeIterator<Item = Frame> + '_ {
    let chunks = text.as_bytes().chunks(size);
    let count = chunks.len();
    chunks.enumerate().map(move |(i, chunk)| {
        let frame = if i == 0 {
            Frame::text(chunk.to_vec())
        } else {
            Frame::continuation(chunk.to_vec())
        };
        frame.with_fin(i + 1 == count)
    })
}

pub async fn serve<F>(listener: TcpListener, handle_client: fn(UpgradeFut) -> F) -> yawc::Result<()>
where
    F: Future<Output = yawc::Result<()>> + Send + 'static,
{
    loop {
        let (stream, _) = listener.accept().await?;
        tokio::spawn(async move {
            let service = service_fn(move |mut req| async move {
                let options = Options::default().with_high_compression();
                let (response, fut) = WebSocket::upgrade_with_options(&mut req, options)?;
                tokio::spawn(async move {
                    if let Err(e) = handle_client(fut).await {
                        log::error!("Error in websocket connection: {e}");
                    }
                });
                Ok::<_, WebSocketError>(response)
            });
            let conn = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .with_upgrades();
            if let Err(e) = conn.await {
                log::error!("Error serving connection: {e:?}");
            }
        });
    }
}
