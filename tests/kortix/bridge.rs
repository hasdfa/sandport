//! Runs inside the test image. Only the guest's loopback can reach the model socket.
use std::{
    io,
    net::{Shutdown, TcpListener, TcpStream},
    os::unix::net::UnixStream,
    thread,
};

fn forward(mut guest: TcpStream) -> io::Result<()> {
    let mut gateway = UnixStream::connect("/fixture/model.sock")?;
    let mut rx = guest.try_clone()?;
    let mut tx = gateway.try_clone()?;
    thread::spawn(move || {
        let _ = io::copy(&mut rx, &mut tx);
        let _ = tx.shutdown(Shutdown::Write);
    });
    io::copy(&mut gateway, &mut guest)?;
    guest.shutdown(Shutdown::Both)
}

fn main() -> io::Result<()> {
    for stream in TcpListener::bind("127.0.0.1:8009")?.incoming() {
        let guest = stream?;
        thread::spawn(move || forward(guest));
    }
    Ok(())
}
