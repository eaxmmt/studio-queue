//! How a proxy hears at once that a place may be free. Without it, it finds out at its next look at
//! the queue, up to 100 ms later.
//!
//! Each proxy listens on a port of its own that only this computer can reach. Any packet means
//! "look again", so one from a stranger does no harm.

use std::io;
use std::net::{Ipv4Addr, UdpSocket};

#[derive(Debug)]
pub(crate) struct Bell(UdpSocket);

impl Bell {
    pub(crate) fn new() -> io::Result<Self> {
        UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).map(Self)
    }

    pub(crate) fn port(&self) -> io::Result<u16> {
        Ok(self.0.local_addr()?.port())
    }

    /// Waits until it rings.
    pub(crate) fn wait(&self) -> io::Result<()> {
        self.0.recv(&mut [0]).map(drop)
    }
}

/// Rings the bells at these ports. One that nobody hears any more is fine, because everyone also
/// looks by themselves.
pub(crate) fn ring(ports: &[u16]) {
    if ports.is_empty() {
        return;
    }
    let Ok(socket) = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)) else {
        return;
    };
    for port in ports {
        socket.send_to(&[1], (Ipv4Addr::LOCALHOST, *port)).ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bell_rings_at_its_port() {
        let bell = Bell::new().unwrap();
        ring(&[bell.port().unwrap()]);
        bell.wait().unwrap();
    }
}
