//! Active Windows IPv4 network interface enumeration via `GetAdaptersAddresses`.
//!
//! Supplies `(ip, netmask)` pairs for every operational non-loopback, non-tunnel
//! IPv4 adapter so UDP discovery broadcasts reach the real LAN subnet even when
//! WSL, Hyper-V, Docker, or VPN virtual adapters exist.

use std::net::Ipv4Addr;
use std::ptr;

use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    ConvertLengthToIpv4Mask, GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
    GAA_FLAG_SKIP_FRIENDLY_NAME, GAA_FLAG_SKIP_MULTICAST, IF_TYPE_SOFTWARE_LOOPBACK,
    IF_TYPE_TUNNEL, IP_ADAPTER_ADDRESSES_LH,
};
use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

/// Enumerates `(ipv4_address, subnet_mask)` for all operational non-loopback
/// IPv4 interfaces on Windows.
pub fn enumerate_lan_ipv4_interfaces() -> Vec<(Ipv4Addr, Ipv4Addr)> {
    let flags = GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER
        | GAA_FLAG_SKIP_FRIENDLY_NAME;

    let mut buf_len: u32 = 16 * 1024;
    let mut buf: Vec<u8> = vec![0u8; buf_len as usize];

    for _ in 0..3 {
        let ret = unsafe {
            GetAdaptersAddresses(
                u32::from(AF_INET),
                flags,
                ptr::null(),
                buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>(),
                &mut buf_len,
            )
        };
        if ret == ERROR_BUFFER_OVERFLOW {
            buf.resize(buf_len as usize, 0);
            continue;
        }
        if ret != ERROR_SUCCESS {
            return Vec::new();
        }
        break;
    }

    let mut out = Vec::new();
    let mut adapter_ptr = buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();

    unsafe {
        while !adapter_ptr.is_null() {
            let adapter = &*adapter_ptr;
            let usable_type =
                adapter.IfType != IF_TYPE_SOFTWARE_LOOPBACK && adapter.IfType != IF_TYPE_TUNNEL;

            if adapter.OperStatus == IfOperStatusUp && usable_type {
                let mut unicast_ptr = adapter.FirstUnicastAddress;
                while !unicast_ptr.is_null() {
                    let unicast = &*unicast_ptr;
                    let sock_ptr = unicast.Address.lpSockaddr;
                    if !sock_ptr.is_null()
                        && (*sock_ptr).sa_family == AF_INET
                        && unicast.OnLinkPrefixLength > 0
                        && unicast.OnLinkPrefixLength <= 32
                    {
                        let sin = &*(sock_ptr.cast::<SOCKADDR_IN>());
                        let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.S_un.S_addr));

                        let mut mask_be: u32 = 0;
                        if ConvertLengthToIpv4Mask(
                            u32::from(unicast.OnLinkPrefixLength),
                            &mut mask_be,
                        ) == NO_ERROR
                        {
                            let mask = Ipv4Addr::from(u32::from_be(mask_be));
                            if !out.contains(&(ip, mask)) {
                                out.push((ip, mask));
                            }
                        }
                    }
                    unicast_ptr = unicast.Next;
                }
            }

            adapter_ptr = adapter.Next;
        }
    }

    out
}
