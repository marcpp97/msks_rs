//! Taps and addresses without `ip`: the tun ioctls and a few rtnetlink
//! requests (`ip tuntap add`, `ip addr add`, `ip link set up`, `ip link del`,
//! and the default-route interface from `/proc/net/route`). Blocking calls;
//! the async wrappers in `tools` run them on the blocking pool.

use std::ffi::CString;
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

const TUNSETIFF: libc::c_ulong = 0x4004_54ca;
const TUNSETPERSIST: libc::c_ulong = 0x4004_54cb;
const IFF_TAP: libc::c_short = 0x0002;
const IFF_NO_PI: libc::c_short = 0x1000;

const RTM_NEWLINK: u16 = 16;
const RTM_DELLINK: u16 = 17;
const RTM_NEWADDR: u16 = 20;
const NLM_F_REQUEST: u16 = 1;
const NLM_F_ACK: u16 = 4;
const NLM_F_EXCL: u16 = 0x200;
const NLM_F_CREATE: u16 = 0x400;
const NLMSG_ERROR: u16 = 2;
const IFLA_IFNAME: u16 = 3;
const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;

fn ifindex(name: &str) -> io::Result<u32> {
    let c = CString::new(name).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: c is a valid NUL-terminated string.
    let i = unsafe { libc::if_nametoindex(c.as_ptr()) };
    if i == 0 {
        Err(io::Error::from_raw_os_error(libc::ENODEV))
    } else {
        Ok(i)
    }
}

/// `ip tuntap add dev NAME mode tap`: a persistent tap (needs CAP_NET_ADMIN).
pub fn tap_create(name: &str) -> io::Result<()> {
    if name.is_empty() || name.len() >= libc::IFNAMSIZ {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let path = CString::new("/dev/net/tun").unwrap();
    // SAFETY: plain open of a device node.
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a fresh descriptor we own.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: ifreq is plain data; zeroed is valid.
    let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
    for (d, s) in req.ifr_name.iter_mut().zip(name.bytes()) {
        *d = s as libc::c_char;
    }
    req.ifr_ifru.ifru_flags = IFF_TAP | IFF_NO_PI;
    // SAFETY: req outlives the call and matches the ioctl's argument type.
    if unsafe { libc::ioctl(fd.as_raw_fd(), TUNSETIFF as _, &mut req) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: TUNSETPERSIST takes an int by value.
    if unsafe { libc::ioctl(fd.as_raw_fd(), TUNSETPERSIST as _, 1 as libc::c_int) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn attr(buf: &mut Vec<u8>, kind: u16, data: &[u8]) {
    let len = 4 + data.len();
    buf.extend_from_slice(&(len as u16).to_ne_bytes());
    buf.extend_from_slice(&kind.to_ne_bytes());
    buf.extend_from_slice(data);
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

/// Send one request and wait for its acknowledgement.
fn request(kind: u16, flags: u16, body: &[u8]) -> io::Result<()> {
    // SAFETY: plain socket creation.
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::NETLINK_ROUTE,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a fresh descriptor we own.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut msg = Vec::with_capacity(16 + body.len());
    msg.extend_from_slice(&((16 + body.len()) as u32).to_ne_bytes());
    msg.extend_from_slice(&kind.to_ne_bytes());
    msg.extend_from_slice(&(NLM_F_REQUEST | NLM_F_ACK | flags).to_ne_bytes());
    msg.extend_from_slice(&1u32.to_ne_bytes()); // seq
    msg.extend_from_slice(&0u32.to_ne_bytes()); // pid: the kernel
    msg.extend_from_slice(body);
    // SAFETY: sockaddr_nl is plain data; zeroed means "the kernel".
    let mut to: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    to.nl_family = libc::AF_NETLINK as u16;
    // SAFETY: msg and to are valid for the call.
    let n = unsafe {
        libc::sendto(
            fd.as_raw_fd(),
            msg.as_ptr().cast(),
            msg.len(),
            0,
            (&to as *const libc::sockaddr_nl).cast(),
            std::mem::size_of::<libc::sockaddr_nl>() as u32,
        )
    };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buf = [0u8; 4096];
    // SAFETY: buf is valid for its length.
    let n = unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let n = n as usize;
    if n < 20 {
        return Err(io::Error::from_raw_os_error(libc::EBADMSG));
    }
    let ty = u16::from_ne_bytes([buf[4], buf[5]]);
    if ty != NLMSG_ERROR {
        return Err(io::Error::from_raw_os_error(libc::EBADMSG));
    }
    let err = i32::from_ne_bytes(buf[16..20].try_into().unwrap());
    if err == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(-err))
    }
}

/// `ip addr add CIDR dev NAME` (IPv4 only, like the tap addresses msks hands out).
pub fn addr_add(name: &str, cidr: &str) -> io::Result<()> {
    let (ip, len) = cidr
        .split_once('/')
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "address needs a /prefix"))?;
    let ip: Ipv4Addr = ip
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad IPv4 address"))?;
    let len: u8 = len
        .parse()
        .ok()
        .filter(|l| *l <= 32)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad prefix length"))?;
    let idx = ifindex(name)?;
    let mut body = vec![libc::AF_INET as u8, len, 0, 0]; // family, prefixlen, flags, scope (global)
    body.extend_from_slice(&idx.to_ne_bytes());
    attr(&mut body, IFA_LOCAL, &ip.octets());
    attr(&mut body, IFA_ADDRESS, &ip.octets());
    request(RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, &body)
}

fn ifinfo(index: u32, flags: u32, change: u32) -> Vec<u8> {
    let mut b = vec![libc::AF_UNSPEC as u8, 0, 0, 0];
    b.extend_from_slice(&index.to_ne_bytes());
    b.extend_from_slice(&flags.to_ne_bytes());
    b.extend_from_slice(&change.to_ne_bytes());
    b
}

/// `ip link set dev NAME up`.
pub fn link_up(name: &str) -> io::Result<()> {
    let idx = ifindex(name)?;
    let up = libc::IFF_UP as u32;
    request(RTM_NEWLINK, 0, &ifinfo(idx, up, up))
}

/// `ip link del dev NAME`; a device that is already gone is success.
pub fn link_del(name: &str) -> io::Result<()> {
    let mut body = ifinfo(0, 0, 0);
    let mut n = name.as_bytes().to_vec();
    n.push(0);
    attr(&mut body, IFLA_IFNAME, &n);
    match request(RTM_DELLINK, 0, &body) {
        Err(e) if e.raw_os_error() == Some(libc::ENODEV) => Ok(()),
        r => r,
    }
}

/// The interface of the IPv4 default route (lowest metric), from the text of
/// `/proc/net/route`.
pub fn default_uplink_from(route: &str) -> Option<String> {
    route
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let flags = u32::from_str_radix(f.get(3)?, 16).ok()?;
            let metric: u32 = f.get(6)?.parse().ok()?;
            (f.get(1)? == &"00000000" && f.get(7)? == &"00000000" && flags & 1 != 0)
                .then(|| (metric, f[0].to_string()))
        })
        .min()
        .map(|(_, i)| i)
}

/// The default-route interface of this host.
pub fn default_uplink() -> Option<String> {
    default_uplink_from(&std::fs::read_to_string("/proc/net/route").ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn uplink_is_the_lowest_metric_default() {
        let t = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n\
                 wlan0\t00000000\t0100A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
                 eth0\t00000000\t0100A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
                 eth0\t0000A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n";
        assert_eq!(default_uplink_from(t).as_deref(), Some("eth0"));
        assert_eq!(default_uplink_from("Iface\n"), None);
    }

    #[test]
    fn bad_addresses_are_rejected_before_the_kernel() {
        assert!(addr_add("lo", "10.0.0.1").is_err());
        assert!(addr_add("lo", "10.0.0.1/33").is_err());
        assert!(addr_add("lo", "nope/24").is_err());
        assert!(tap_create("").is_err());
        assert!(tap_create("a-name-way-too-long").is_err());
    }

    /// Runs the real netlink calls inside a throwaway user+net namespace
    /// (`unshare -Urn`), with `ip` as the reference. Skips where that fails.
    #[test]
    fn netlink_matches_ip_in_a_private_namespace() {
        if std::env::var("MSKS_LINK_INNER").is_ok() {
            return;
        }
        let ok = Command::new("unshare")
            .args(["-Urn", "ip", "link", "add", "probe0", "type", "dummy"])
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            eprintln!("no user namespaces or no ip; skipped");
            return;
        }
        let exe = std::env::current_exe().unwrap();
        let st = Command::new("unshare")
            .args(["-Urn"])
            .arg(exe)
            .args(["--exact", "link::tests::inner", "--ignored", "--nocapture"])
            .env("MSKS_LINK_INNER", "1")
            .status()
            .unwrap();
        assert!(st.success(), "inner namespace test failed");
    }

    #[test]
    #[ignore]
    fn inner() {
        if std::env::var("MSKS_LINK_INNER").is_err() {
            return;
        }
        let ip = |args: &[&str]| -> String {
            let o = Command::new("ip").args(args).output().unwrap();
            assert!(o.status.success(), "ip {args:?}");
            String::from_utf8_lossy(&o.stdout).into_owned()
        };
        ip(&["link", "add", "t0", "type", "dummy"]);
        assert!(!ip(&["-o", "link", "show", "t0"]).contains("UP"));
        addr_add("t0", "10.77.0.1/30").unwrap();
        assert!(ip(&["-o", "-4", "addr", "show", "dev", "t0"]).contains("10.77.0.1/30"));
        assert!(addr_add("t0", "10.77.0.1/30").is_err()); // EEXIST, like ip
        link_up("t0").unwrap();
        assert!(ip(&["-o", "link", "show", "t0"]).contains("UP"));
        link_del("t0").unwrap();
        assert!(!ip(&["-o", "link", "show"]).contains("t0"));
        link_del("t0").unwrap(); // already gone
        assert!(link_up("t0").is_err());
    }
}
