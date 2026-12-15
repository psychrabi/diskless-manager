//! Browser-to-VNC relay shared by the WinPE and client consoles.
//!
//! The browser speaks RFB over a WebSocket; this module forwards those bytes
//! to the console's TCP port. Consoles accept only the boot server address, so
//! the outbound connection binds that address even on multihomed hosts.

use axum::extract::ws::{Message, WebSocket};
use futures::{SinkExt, StreamExt};
use std::net::{Ipv4Addr, SocketAddr};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpSocket, TcpStream},
};

/// The VNC port every managed console listens on.
pub const CONSOLE_PORT: u16 = 5900;

pub async fn connect_console(source: Ipv4Addr, target: SocketAddr) -> std::io::Result<TcpStream> {
    // UltraVNC accepts only the boot server address, including on multihomed hosts.
    let socket = TcpSocket::new_v4()?;
    socket.bind((source, 0).into())?;
    socket.connect(target).await
}

#[cfg(test)]
#[tokio::test]
async fn console_connection_uses_configured_source_address() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = Ipv4Addr::new(127, 0, 0, 2);
    let client = connect_console(source, listener.local_addr().unwrap())
        .await
        .unwrap();
    let (_, peer) = listener.accept().await.unwrap();
    assert_eq!(peer.ip(), source);
    drop(client);
}

pub async fn relay_console(socket: WebSocket, tcp: TcpStream) {
    let (mut sender, mut receiver) = socket.split();
    let (mut read, mut write) = tcp.into_split();
    let to_client = async {
        while let Some(Ok(message)) = receiver.next().await {
            match message {
                Message::Binary(bytes) if write.write_all(&bytes).await.is_ok() => {}
                Message::Ping(_) | Message::Pong(_) => {}
                _ => break,
            }
        }
    };
    let to_browser = async {
        let mut buffer = vec![0; 16 * 1024];
        while let Ok(count) = read.read(&mut buffer).await {
            if count == 0
                || sender
                    .send(Message::Binary(buffer[..count].to_vec().into()))
                    .await
                    .is_err()
            {
                break;
            }
        }
    };
    tokio::select! {
        _ = to_client => {}
        _ = to_browser => {}
    }
}
