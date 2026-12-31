//! Simple WebSocket client example.
//!
//! Run the echo server first: cargo run --example echo_server
//! Then run: cargo run --example client

use rsws::{CloseCode, Config, Connection, HandshakeResponse, Message, Role, generate_key};
use std::error::Error;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

const SERVER_ADDR: &str = "127.0.0.1:9001";

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    println!("Connecting to ws://{}", SERVER_ADDR);

    let stream = TcpStream::connect(SERVER_ADDR).await?;
    let mut reader = BufReader::new(stream);
    let config = Config::client();

    // Generate a cryptographically random 16-byte key (base64 encoded)
    let key = generate_key();

    // Send HTTP upgrade request
    let request = format!(
        "GET / HTTP/1.1\r\n\
         Host: {}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: {}\r\n\
         Sec-WebSocket-Version: 13\r\n\
         \r\n",
        SERVER_ADDR, key
    );
    reader.write_all(request.as_bytes()).await?;

    // Read HTTP response with bounded handshake size.
    let response = HandshakeResponse::read(&mut reader, config.limits.max_handshake_size).await?;
    response.verify(&key)?;
    println!("Handshake complete");

    // Create WebSocket connection (preserves any bytes read ahead)
    let mut conn = Connection::new(reader, Role::Client, config);

    // Send a text message
    let message = "Hello, WebSocket!";
    println!("Sending: {}", message);
    conn.send(Message::text(message)).await?;

    // Receive the echo response
    if let Some(msg) = conn.recv().await? {
        match msg {
            Message::Text(text) => println!("Received: {}", text),
            Message::Binary(data) => println!("Received binary: {} bytes", data.len()),
            _ => println!("Received: {:?}", msg),
        }
    }

    // Close gracefully
    println!("Closing connection...");
    conn.close(CloseCode::Normal, "goodbye").await?;

    // Wait for server's close response
    while let Some(msg) = conn.recv().await? {
        if matches!(msg, Message::Close(_)) {
            println!("Received close confirmation");
            break;
        }
    }

    println!("Done");
    Ok(())
}
