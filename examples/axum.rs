use axum::{response::IntoResponse, routing::get, Router};
use futures::SinkExt;
use yawc::OpCode;

#[tokio::main]
async fn main() {
    let app = Router::new().route("/", get(ws_handler));

    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    axum::serve(listener, app).await.unwrap();
}

async fn handle_client(fut: yawc::UpgradeFut) -> yawc::Result<()> {
    let mut ws = fut.await?;

    println!("Client accepted");

    loop {
        let frame = ws.next_frame().await?;
        match frame.opcode() {
            OpCode::Text | OpCode::Binary => {
                ws.send(frame).await?;
            }
            _ => {}
        }
    }
}

async fn ws_handler(
    headers: axum::http::HeaderMap,
    ws: yawc::IncomingUpgrade,
) -> impl IntoResponse {
    if headers.contains_key("XAUTH") {
        println!("Client is authenticated");
    }

    let options = yawc::Options::default().with_compression_level(yawc::CompressionLevel::best());
    let (response, fut) = ws.upgrade(options).unwrap();
    tokio::task::spawn(async move {
        if let Err(e) = handle_client(fut).await {
            eprintln!("Error in websocket connection: {}", e);
        }
    });

    response
}
