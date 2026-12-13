//! Streams frames to a web browser (MJPEG), so the board's own output can be watched from another
//! computer through an SSH tunnel.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use image::RgbImage;
use image::codecs::jpeg::JpegEncoder;

use crate::display::{Display, DisplayError};

/// JPEG quality (1-100) of streamed frames.
const JPEG_QUALITY: u8 = 80;
/// An unchanged frame is sent again this often, so a quiet show keeps the connection alive.
const RESEND_SECS: u64 = 5;
/// Every viewer costs a frame copy and a CPU core, so only a couple are served.
const MAX_VIEWERS: usize = 2;
/// Longest a viewer may stall before it is dropped, in seconds.
const IO_TIMEOUT_SECS: u64 = 10;
const BOUNDARY: &str = "frame";

struct Latest {
    /// Counts presented frames; 0 means nothing has been shown yet.
    sequence: u64,
    frame: RgbImage,
}

#[derive(Default)]
struct Viewers(AtomicUsize);

struct Shared {
    latest: Mutex<Latest>,
    changed: Condvar,
    viewers: Viewers,
}

/// A `Display` that serves the newest frame to browsers instead of drawing on a screen.
/// Encoding happens on the viewer's thread, so a slow viewer drops frames rather than slowing the
/// fades.
pub struct LiveDisplay {
    size: (u32, u32),
    address: SocketAddr,
    shared: Arc<Shared>,
}

impl LiveDisplay {
    /// Only loopback addresses are accepted: the stream shows family photos without a password.
    pub fn bind(address: SocketAddr, size: (u32, u32)) -> Result<Self> {
        ensure!(
            address.ip().is_loopback(),
            "{address} is not a loopback address; use 127.0.0.1 and reach it through an SSH tunnel"
        );
        let listener =
            TcpListener::bind(address).with_context(|| format!("cannot listen on {address}"))?;
        let address = listener.local_addr()?;
        let shared = Arc::new(Shared {
            latest: Mutex::new(Latest { sequence: 0, frame: RgbImage::new(size.0, size.1) }),
            changed: Condvar::new(),
            viewers: Viewers::default(),
        });
        let accepting = Arc::clone(&shared);
        thread::spawn(move || accept(&listener, &accepting));
        Ok(Self { size, address, shared })
    }

    /// The bound address (useful when port 0 was asked for).
    pub fn address(&self) -> SocketAddr {
        self.address
    }
}

impl Display for LiveDisplay {
    fn size(&self) -> (u32, u32) {
        self.size
    }

    fn present(&mut self, frame: &RgbImage) -> Result<()> {
        if frame.dimensions() != self.size {
            return Err(DisplayError::SizeMismatch {
                expected: self.size,
                got: frame.dimensions(),
            }
            .into());
        }
        let mut latest = self.shared.latest.lock().unwrap_or_else(PoisonError::into_inner);
        latest.frame.copy_from_slice(frame);
        latest.sequence += 1;
        self.shared.changed.notify_all();
        Ok(())
    }
}

/// Encodes `frame` as one part of a `multipart/x-mixed-replace` response, replacing `out`.
pub fn encode_part(frame: &RgbImage, jpeg: &mut Vec<u8>, out: &mut Vec<u8>) -> Result<()> {
    jpeg.clear();
    JpegEncoder::new_with_quality(&mut *jpeg, JPEG_QUALITY).encode_image(frame)?;
    out.clear();
    write!(out, "Content-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n", jpeg.len())?;
    out.extend_from_slice(jpeg);
    // The closing boundary goes out with the image, so browsers paint it at once.
    write!(out, "\r\n--{BOUNDARY}\r\n")?;
    Ok(())
}

fn accept(listener: &TcpListener, shared: &Arc<Shared>) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        if shared.viewers.0.fetch_add(1, Ordering::SeqCst) >= MAX_VIEWERS {
            shared.viewers.0.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let shared = Arc::clone(shared);
        thread::spawn(move || {
            if let Err(err) = serve(stream, &shared) {
                tracing::debug!("viewer left: {err:#}");
            }
            shared.viewers.0.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

/// Rejects requests addressed to another name, which a web page could forge by DNS rebinding.
fn is_local_host(header: &str) -> bool {
    let Some((name, value)) = header.split_once(':') else { return false };
    let value = value.trim();
    let host = value.rsplit_once(':').map_or(value, |(host, _port)| host);
    name.eq_ignore_ascii_case("host") && matches!(host, "localhost" | "127.0.0.1" | "[::1]")
}

fn serve(mut stream: TcpStream, shared: &Shared) -> Result<()> {
    let timeout = Some(Duration::from_secs(IO_TIMEOUT_SECS));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;

    let mut request = BufReader::new(stream.try_clone()?).take(8192);
    let mut line = String::new();
    let mut local = false;
    loop {
        line.clear();
        if request.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
        local |= is_local_host(line.trim_end());
    }
    if !local {
        stream.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n")?;
        return Ok(());
    }
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary={BOUNDARY}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n--{BOUNDARY}\r\n"
    )?;

    let mut sent = 0;
    let mut frame = RgbImage::new(0, 0);
    let (mut jpeg, mut part) = (Vec::new(), Vec::new());
    loop {
        {
            let latest = shared.latest.lock().unwrap_or_else(PoisonError::into_inner);
            let (latest, _) = shared
                .changed
                .wait_timeout_while(latest, Duration::from_secs(RESEND_SECS), |l| {
                    l.sequence == sent
                })
                .unwrap_or_else(PoisonError::into_inner);
            if latest.sequence == 0 {
                continue;
            }
            sent = latest.sequence;
            frame.clone_from(&latest.frame);
        }
        encode_part(&frame, &mut jpeg, &mut part)?;
        stream.write_all(&part)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    fn get(address: SocketAddr, host: &str) -> TcpStream {
        let mut stream = TcpStream::connect(address).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(stream, "GET / HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
        stream
    }

    #[test]
    fn part_wraps_a_jpeg_with_its_length_and_boundary() {
        let (mut jpeg, mut part) = (Vec::new(), Vec::new());
        encode_part(&RgbImage::new(2, 2), &mut jpeg, &mut part).unwrap();
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
        assert_eq!(&jpeg[jpeg.len() - 2..], &[0xFF, 0xD9]);
        let header = format!("Content-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n", jpeg.len());
        assert!(part.starts_with(header.as_bytes()));
        assert!(part.ends_with(b"\xFF\xD9\r\n--frame\r\n"));
    }

    #[test]
    fn viewer_receives_the_frame_shown_before_it_connected() {
        let mut live = LiveDisplay::bind("127.0.0.1:0".parse().unwrap(), (2, 2)).unwrap();
        live.present(&RgbImage::from_pixel(2, 2, Rgb([9, 9, 9]))).unwrap();
        let mut stream = get(live.address(), "localhost:8080");
        let mut received = Vec::new();
        let mut chunk = [0u8; 1024];
        while !received.windows(2).any(|w| w == [0xFF, 0xD9]) {
            let read = stream.read(&mut chunk).unwrap();
            assert!(read > 0, "connection closed early");
            received.extend_from_slice(&chunk[..read]);
        }
        assert!(received.starts_with(b"HTTP/1.1 200 OK"));
    }

    #[test]
    fn foreign_host_names_are_refused() {
        let live = LiveDisplay::bind("127.0.0.1:0".parse().unwrap(), (2, 2)).unwrap();
        let mut reply = String::new();
        get(live.address(), "evil.example").read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 403"));
    }

    #[test]
    fn only_loopback_addresses_are_served() {
        assert!(LiveDisplay::bind("0.0.0.0:0".parse().unwrap(), (2, 2)).is_err());
    }

    #[test]
    fn wrong_frame_size_is_an_error() {
        let mut live = LiveDisplay::bind("127.0.0.1:0".parse().unwrap(), (2, 2)).unwrap();
        assert!(live.present(&RgbImage::new(3, 3)).is_err());
    }
}
