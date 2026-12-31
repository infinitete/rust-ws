//! Simple WebSocket echo server example.
//!
//! Run with: cargo run --example echo_server
//! Then connect with: cargo run --example client

use rsws::{Config, Connection, HandshakeRequest, HandshakeResponse, Message, Role};
use std::error::Error;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const ADDR: &str = "127.0.0.1:9001";

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    println!("WebSocket Echo Server listening on {}", ADDR);

    let listener = TcpListener::bind(ADDR).await?;

    loop {
        let (stream, addr) = listener.accept().await?;
        println!("New connection from: {}", addr);

        tokio::spawn(async move {
            if let Err(e) = handle_connection(stream).await {
                eprintln!("Connection error from {}: {}", addr, e);
            }
        });
    }
}

async fn handle_connection(stream: TcpStream) -> Result<(), Box<dyn Error + Send + Sync>> {
    // Step 1: Wrap stream and read/validate handshake with bounded size.
    let mut reader = BufReader::new(stream);
    let config = Config::server();
    let request = HandshakeRequest::read(&mut reader, &config).await?;
    println!("  Handshake request for path: {}", request.path);

    // Step 2: Generate and send handshake response
    let response = HandshakeResponse::from_request(&request);
    let mut response_bytes = Vec::new();
    response.write(&mut response_bytes)?;
    reader.write_all(&response_bytes).await?;
    println!("  Handshake complete");

    // Step 3: Create WebSocket connection (preserves any bytes read ahead).
    let mut conn = Connection::new(reader, Role::Server, config);

    // Step 4: Echo loop - handle messages
    while conn.is_open() {
        match conn.recv().await? {
            Some(Message::Text(text)) => {
                println!("  Received text: {}", text);
                conn.send(Message::text(text)).await?;
            }
            Some(Message::Binary(data)) => {
                println!("  Received binary: {} bytes", data.len());
                conn.send(Message::Binary(data)).await?;
            }
            Some(Message::Ping(data)) => {
                println!(
                    "  Received ping ({} bytes) - pong sent automatically",
                    data.len()
                );
                // Pong is sent automatically by Connection::recv()
            }
            Some(Message::Pong(data)) => {
                println!("  Received pong: {} bytes", data.len());
            }
            Some(Message::Close(frame)) => {
                if let Some(cf) = frame {
                    println!("  Received close: {} - {}", cf.code.as_u16(), cf.reason);
                } else {
                    println!("  Received close (no code)");
                }
                break;
            }
            None => {
                println!("  Connection closed");
                break;
            }
            _ => {
                // Handle future message types gracefully
            }
        }
    }

    println!("  Session ended");
    Ok(())
}
