//! Address classification. Pure: the policy is applied in `guard`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IpClass {
    Public,
    /// Cloud credential endpoints and their neighbours.
    Metadata,
    /// Reachable only with `allow_private`.
    Private(&'static str),
    /// Never a legitimate destination, whatever the policy says.
    Reserved(&'static str),
}

pub(crate) fn classify(ip: IpAddr) -> IpClass {
    match ip {
        IpAddr::V4(ip) => classify_v4(ip),
        IpAddr::V6(ip) => classify_v6(ip),
    }
}

/// Whether an address belongs to the public internet.
pub fn is_public(ip: IpAddr) -> bool {
    classify(ip) == IpClass::Public
}

fn classify_v4(ip: Ipv4Addr) -> IpClass {
    use IpClass::{Metadata, Private, Public, Reserved};
    match ip.octets() {
        // AWS, GCP, Azure, Oracle, DigitalOcean, … and the ECS / EKS credential endpoints.
        [169, 254, 169 | 170, _]
        // Scaleway, Tencent, Alibaba, Azure WireServer, Oracle (legacy).
        | [169, 254, 42, 42]
        | [169, 254, 0, 23]
        | [100, 100, 100, 200]
        | [168, 63, 129, 16]
        | [192, 0, 0, 192] => Metadata,
        [127, ..] => Private("loopback"),
        [10, ..] | [172, 16..=31, ..] | [192, 168, ..] => Private("private"),
        [169, 254, ..] => Private("link-local"),
        [100, 64..=127, ..] => Private("carrier-grade NAT"),
        // Linux routes 0.0.0.0 to the local host.
        [0, ..] => Reserved("unspecified"),
        [192, 0, 0, _] | [192, 88, 99, _] => Reserved("reserved"),
        [192, 0, 2, _] | [198, 51, 100, _] | [203, 0, 113, _] => Reserved("documentation"),
        [198, 18..=19, ..] => Reserved("benchmark"),
        [224..=239, ..] => Reserved("multicast"),
        [255, 255, 255, 255] => Reserved("broadcast"),
        [240..=255, ..] => Reserved("reserved"),
        _ => Public,
    }
}

fn classify_v6(ip: Ipv6Addr) -> IpClass {
    use IpClass::{Metadata, Private, Public, Reserved};
    let s = ip.segments();
    let embedded = |hi: u16, lo: u16| {
        let ([a, b], [c, d]) = (hi.to_be_bytes(), lo.to_be_bytes());
        classify_v4(Ipv4Addr::new(a, b, c, d))
    };
    match s {
        // IPv4-mapped, NAT64 and 6to4 all deliver to the embedded IPv4 address.
        [0, 0, 0, 0, 0, 0xffff, hi, lo]
        | [0x64, 0xff9b, 0, 0, 0, 0, hi, lo]
        | [0x2002, hi, lo, ..] => embedded(hi, lo),
        // AWS (IMDS, DNS, EKS), GCP, Scaleway.
        [0xfd00, 0xec2, ..]
        | [0xfd20, 0xce, 0, 0, 0, 0, 0, 0x254]
        | [0xfd00, 0x42, 0, 0, 0, 0, 0, 0x42] => Metadata,
        [0, 0, 0, 0, 0, 0, 0, 1] => Private("loopback"),
        [0, 0, 0, 0, 0, 0, 0, 0] => Reserved("unspecified"),
        [0xfc00..=0xfdff, ..] => Private("unique-local"),
        [0xfe80..=0xfebf, ..] => Private("link-local"),
        [0xfec0..=0xfeff, ..] => Private("site-local"),
        [0xff00..=0xffff, ..] => Reserved("multicast"),
        [0x2001, 0xdb8, ..] | [0x3fff, 0..=0xfff, ..] => Reserved("documentation"),
        // IETF protocol assignments, among them Teredo, ORCHID and benchmarking.
        [0x2001, 0..=0x1ff, ..] => Reserved("reserved"),
        // ISATAP: the interface id carries the IPv4 tunnel endpoint.
        [0x2000..=0x3fff, _, _, _, 0 | 0x200, 0x5efe, hi, lo] => embedded(hi, lo),
        [0x2000..=0x3fff, ..] => Public,
        // Outside 2000::/3 nothing is globally routed.
        _ => Reserved("reserved"),
    }
}
