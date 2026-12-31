//! The server's address, kept for as long as the program runs. An iPhone puts an app to sleep soon
//! after its music pauses, and may close the address it listens on. The app then wakes to a server
//! nobody can reach, so after a sleep this looks whether it still answers, and takes it again.

use std::io;
use std::net::SocketAddr;
use std::time::{Duration, SystemTime};

use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};

/// How often to look whether the app slept.
const LOOK: Duration = Duration::from_millis(500);
/// A look that took this long by the clock means that it did.
const SLEPT: Duration = Duration::from_secs(3);

pub struct Lasting {
    address: SocketAddr,
    /// None while the address has to be taken again.
    listener: Option<TcpListener>,
}

impl Lasting {
    pub fn new(listener: std::net::TcpListener) -> io::Result<Lasting> {
        let address = listener.local_addr()?;
        Ok(Lasting { address, listener: Some(TcpListener::from_std(listener)?) })
    }

    async fn check(&mut self) {
        let answers = timeout(LOOK, TcpStream::connect(self.address)).await;
        if !matches!(answers, Ok(Ok(_))) {
            self.listener = None;
        }
    }
}

impl axum::serve::Listener for Lasting {
    type Io = TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (TcpStream, SocketAddr) {
        loop {
            let Some(listener) = &self.listener else {
                match TcpListener::bind(self.address).await {
                    Ok(listener) => self.listener = Some(listener),
                    Err(e) => {
                        eprintln!("can't listen on {} again: {e}", self.address);
                        sleep(LOOK).await;
                    }
                }
                continue;
            };
            let before = SystemTime::now();
            match timeout(LOOK, listener.accept()).await {
                Ok(Ok(connection)) => return connection,
                Ok(Err(e)) => {
                    eprintln!("can't accept a connection: {e}");
                    sleep(LOOK).await;
                    self.check().await;
                }
                // The clock was set back, or the app slept.
                Err(_) if before.elapsed().map_or(true, |took| took > SLEPT) => self.check().await,
                Err(_) => {}
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.address)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use axum::serve::Listener;
    use std::os::fd::AsRawFd;

    fn lasting() -> Lasting {
        let listener = crate::listen(0).unwrap();
        listener.set_nonblocking(true).unwrap();
        Lasting::new(listener).unwrap()
    }

    #[tokio::test]
    async fn an_address_the_system_closed_is_taken_again() {
        let mut lasting = lasting();
        let address = lasting.address;
        // What iOS does to a sleeping app: the listener is still there, but it is dead.
        let dead = std::fs::File::open("/dev/null").unwrap();
        let fd = lasting.listener.as_ref().unwrap().as_raw_fd();
        // SAFETY: both files are open and belong to this test.
        assert_eq!(unsafe { libc::dup2(dead.as_raw_fd(), fd) }, fd);
        assert!(TcpStream::connect(address).await.is_err());

        lasting.check().await;
        assert!(lasting.listener.is_none());
        let accepting = tokio::spawn(async move { lasting.accept().await });
        let connected = async {
            while TcpStream::connect(address).await.is_err() {
                sleep(Duration::from_millis(10)).await;
            }
        };
        timeout(Duration::from_secs(5), connected).await.unwrap();
        timeout(Duration::from_secs(5), accepting).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn an_address_that_still_answers_is_kept() {
        let mut lasting = lasting();
        lasting.check().await;
        assert!(lasting.listener.is_some());
    }
}
