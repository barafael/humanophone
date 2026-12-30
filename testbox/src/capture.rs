//! The wire, written down: every packet on the box's loopback, read with a
//! packet socket (the namespace's root may), timestamped by the kernel.
//!
//! On `lo` each packet shows twice: as it leaves and as it arrives. Only
//! the arrival is kept, which is after netem: the time the receiver has it.

use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

#[derive(Debug, Clone)]
pub struct Packet {
    /// Nanoseconds since the Unix epoch.
    pub ts: u64,
    /// From the Ethernet header on (`lo` has one, all zeros).
    pub data: Vec<u8>,
}

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("cannot open a packet socket")]
    Socket(#[source] std::io::Error),
    #[error("cannot bind the packet socket to lo")]
    Bind(#[source] std::io::Error),
    #[error("the capture stopped reading")]
    Read(#[source] std::io::Error),
    #[error("the capture's thread panicked")]
    Panicked,
}

#[derive(Debug, thiserror::Error)]
pub enum PcapError {
    #[error("cannot read the capture")]
    Io(#[from] std::io::Error),
    #[error("not a pcap file of ours (little-endian, nanoseconds)")]
    NotOurs,
    #[error("the capture ends inside packet {0}")]
    Truncated(usize),
}

pub struct Capture {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<Result<Vec<Packet>, CaptureError>>,
}

impl Capture {
    pub fn start() -> Result<Self, CaptureError> {
        let fd = open()?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::spawn(move || read(fd, &flag));
        Ok(Self { stop, thread })
    }

    pub fn stop(self) -> Result<Vec<Packet>, CaptureError> {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.join().map_err(|_| CaptureError::Panicked)?
    }
}

fn open() -> Result<OwnedFd, CaptureError> {
    let proto = (libc::ETH_P_ALL as u16).to_be();
    // SAFETY: plain syscalls on a socket we own; every pointer is to a local
    // of the size we pass.
    unsafe {
        let fd = libc::socket(libc::AF_PACKET, libc::SOCK_RAW, proto as i32);
        if fd < 0 {
            return Err(CaptureError::Socket(std::io::Error::last_os_error()));
        }
        let fd = OwnedFd::from_raw_fd(fd);
        let mut sll: libc::sockaddr_ll = std::mem::zeroed();
        sll.sll_family = libc::AF_PACKET as u16;
        sll.sll_protocol = proto;
        sll.sll_ifindex = libc::if_nametoindex(c"lo".as_ptr()) as i32;
        let len = size_of::<libc::sockaddr_ll>() as u32;
        if libc::bind(
            fd.as_raw_fd(),
            &sll as *const _ as *const libc::sockaddr,
            len,
        ) < 0
        {
            return Err(CaptureError::Bind(std::io::Error::last_os_error()));
        }
        let tv = libc::timeval {
            tv_sec: 0,
            tv_usec: 100_000,
        };
        let opt = |name, val: *const libc::c_void, len| {
            libc::setsockopt(fd.as_raw_fd(), libc::SOL_SOCKET, name, val, len)
        };
        opt(
            libc::SO_RCVTIMEO,
            &tv as *const _ as _,
            size_of::<libc::timeval>() as u32,
        );
        let buf: libc::c_int = 32 << 20;
        opt(
            libc::SO_RCVBUF,
            &buf as *const _ as _,
            size_of::<libc::c_int>() as u32,
        );
        Ok(fd)
    }
}

fn read(fd: OwnedFd, stop: &AtomicBool) -> Result<Vec<Packet>, CaptureError> {
    let mut packets = Vec::new();
    let mut buf = vec![0u8; 1 << 17];
    loop {
        // SAFETY: as in `open`; recvfrom writes at most buf.len() bytes.
        let (n, from) = unsafe {
            let mut from: libc::sockaddr_ll = std::mem::zeroed();
            let mut len = size_of::<libc::sockaddr_ll>() as u32;
            let n = libc::recvfrom(
                fd.as_raw_fd(),
                buf.as_mut_ptr() as *mut _,
                buf.len(),
                0,
                &mut from as *mut _ as *mut libc::sockaddr,
                &mut len,
            );
            (n, from)
        };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::WouldBlock
                || e.kind() == std::io::ErrorKind::Interrupted
            {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                continue;
            }
            return Err(CaptureError::Read(e));
        }
        if from.sll_pkttype == libc::PACKET_OUTGOING {
            continue;
        }
        packets.push(Packet {
            ts: stamp(&fd),
            data: buf[..n as usize].to_vec(),
        });
    }
    Ok(packets)
}

/// The kernel's arrival time of the packet just read.
fn stamp(fd: &OwnedFd) -> u64 {
    const SIOCGSTAMPNS: libc::c_ulong = 0x8907;
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the ioctl writes one timespec.
    let ok = unsafe { libc::ioctl(fd.as_raw_fd(), SIOCGSTAMPNS as _, &mut ts) } == 0;
    if !ok {
        // SAFETY: as above.
        unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts) };
    }
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

/// A pcap (nanosecond) file, for Wireshark or `cargo testbox decode`.
pub fn write_pcap(path: &Path, packets: &[Packet]) -> std::io::Result<()> {
    let mut out = std::io::BufWriter::new(std::fs::File::create(path)?);
    out.write_all(&0xa1b2_3c4du32.to_le_bytes())?;
    out.write_all(&2u16.to_le_bytes())?;
    out.write_all(&4u16.to_le_bytes())?;
    out.write_all(&[0; 8])?;
    out.write_all(&262_144u32.to_le_bytes())?;
    out.write_all(&1u32.to_le_bytes())?; // Ethernet
    for p in packets {
        out.write_all(&((p.ts / 1_000_000_000) as u32).to_le_bytes())?;
        out.write_all(&((p.ts % 1_000_000_000) as u32).to_le_bytes())?;
        out.write_all(&(p.data.len() as u32).to_le_bytes())?;
        out.write_all(&(p.data.len() as u32).to_le_bytes())?;
        out.write_all(&p.data)?;
    }
    Ok(())
}

pub fn read_pcap(path: &Path) -> Result<Vec<Packet>, PcapError> {
    let b = std::fs::read(path)?;
    if b.get(0..4) != Some(&0xa1b2_3c4du32.to_le_bytes()[..]) || b.len() < 24 {
        return Err(PcapError::NotOurs);
    }
    let mut packets = Vec::new();
    let mut i = 24;
    while i + 16 <= b.len() {
        let u = |o: usize| {
            u32::from_le_bytes([b[i + o], b[i + o + 1], b[i + o + 2], b[i + o + 3]]) as u64
        };
        let (sec, nsec, len) = (u(0), u(4), u(8) as usize);
        let data = b
            .get(i + 16..i + 16 + len)
            .ok_or(PcapError::Truncated(packets.len()))?
            .to_vec();
        packets.push(Packet {
            ts: sec * 1_000_000_000 + nsec,
            data,
        });
        i += 16 + len;
    }
    Ok(packets)
}
