//! TLS WebSocket client example using rustls.
//!
//! Run with: cargo run --example wss_client --features tls-rustls
//!
//! Connects to a public WebSocket echo server over TLS.

#[cfg(not(feature = "tls-rustls"))]
fn main() {
    eprintln!("This example requires the 'tls-rustls' feature.");
    eprintln!("Run with: cargo run --example wss_client --features tls-rustls");
}

#[cfg(feature = "tls-rustls")]
mod inner {
    use rsws::tls::{TlsConnector, client_config_with_native_roots};
    use rsws::{CloseCode, Config, Connection, HandshakeResponse, Message, Role, generate_key};
    use std::error::Error;
    use tokio::io::{AsyncWriteExt, BufReader};
    use tokio::net::TcpStream;

    const WSS_HOST: &str = "echo.websocket.org";
    const WSS_PORT: u16 = 443;

    pub async fn run() -> Result<(), Box<dyn Error>> {
        println!("Connecting to wss://{}:{}", WSS_HOST, WSS_PORT);

        let tcp_stream = TcpStream::connect((WSS_HOST, WSS_PORT)).await?;

        let tls_config = client_config_with_native_roots()?;
        let connector = TlsConnector::new(tls_config);
        let tls_stream = connector.connect(WSS_HOST, tcp_stream).await?;
        let mut reader = BufReader::new(tls_stream);
        let config = Config::client();

        println!("TLS connection established");

        let key = generate_key();
        let request = format!(
            "GET / HTTP/1.1\r\n\
             Host: {}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {}\r\n\
             Sec-WebSocket-Version: 13\r\n\
             \r\n",
            WSS_HOST, key
        );
        reader.write_all(request.as_bytes()).await?;

        let response =
            HandshakeResponse::read(&mut reader, config.limits.max_handshake_size).await?;
        response.verify(&key)?;
        println!("WebSocket handshake complete");

        let mut conn = Connection::new(reader, Role::Client, config);

        let message = "Hello from wss client!";
        println!("Sending: {}", message);
        conn.send(Message::text(message)).await?;

        if let Some(msg) = conn.recv().await? {
            match msg {
                Message::Text(text) => println!("Received: {}", text),
                Message::Binary(data) => println!("Received binary: {} bytes", data.len()),
                _ => println!("Received: {:?}", msg),
            }
        }

        println!("Closing connection...");
        conn.close(CloseCode::Normal, "goodbye").await?;

        while let Some(msg) = conn.recv().await? {
            if matches!(msg, Message::Close(_)) {
                println!("Received close confirmation");
                break;
            }
        }

        println!("Done");
        Ok(())
    }
}

#[cfg(feature = "tls-rustls")]
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    inner::run().await
}
